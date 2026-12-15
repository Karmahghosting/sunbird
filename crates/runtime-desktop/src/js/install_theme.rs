//! Installs a compatible desktop stylesheet without changing the active look.

use std::{
   path::Path,
   sync::atomic::{AtomicBool, Ordering},
};

use phoenix_runtime::js::{
   background::{LocalFileScope, ScopedFileBytes, Settlement, in_background},
   granted,
};
use phoenix_themes::import::{MAX_THEME_BYTES, prepare};
use rquickjs::{Ctx, Function, Object, Promise, TypedArray};

use super::{
   local_file::{SaveResult, install_theme_file, live_scope, valid_file_name},
   themes::parse_account,
};
use crate::{gpui_theme, looks, mana_theme};

static INSTALLING: AtomicBool = AtomicBool::new(false);

// Keep serialization independent of an unloaded plugin dropping its promise.
struct InstallPermit;

impl InstallPermit {
   fn acquire() -> Option<Self> {
      INSTALLING
         .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
         .ok()
         .map(|_| Self)
   }
}

impl Drop for InstallPermit {
   fn drop(&mut self) {
      INSTALLING.store(false, Ordering::Release);
   }
}

pub(super) fn bind<'js>(ctx: &Ctx<'js>, themes: &Object<'js>, plugin: &str) -> rquickjs::Result<()> {
   let owner = plugin.to_owned();
   let grant = granted(ctx, plugin);
   themes.set(
      "installLocalCssForForeground",
      Function::new(
         ctx.clone(),
         move |ctx: Ctx<'js>, account: String, filename: String, data: TypedArray<'js, u8>| {
            let (Some(account), Some(filename)) = (parse_account(&account), installed_name(&filename)) else {
               return settled(&ctx, "invalid");
            };
            let Some(scope) = grant.as_ref()
               .and_then(|grant| LocalFileScope::capture(&ctx, &owner, grant))
               .filter(|scope| scope.account() == account) else {
               return settled(&ctx, "cancelled");
            };
            if !gpui_theme::is_supported() {
               return settled(&ctx, "failed");
            }
            let Some(permit) = InstallPermit::acquire() else {
               return settled(&ctx, "failed");
            };
            // SAFETY: JS does not run between borrowing these bytes and copying them.
            let Some(bytes) = (unsafe { data.as_bytes() })
               .filter(|bytes| (1..=MAX_THEME_BYTES).contains(&bytes.len())) else {
               return settled(&ctx, "invalid");
            };
            let file = ScopedFileBytes { bytes: bytes.to_vec() };
            let dir = looks::themes_dir();
            in_background(&ctx, &owner, move || {
               let _permit = permit;
               let status = install_css(&dir, &filename, &file.bytes, || live_scope(&scope), mana_theme::active_file);
               Settlement::LocalThemeInstall { scope, status }
            })
         },
      )?,
   )
}

fn settled<'js>(ctx: &Ctx<'js>, status: &'static str) -> rquickjs::Result<Promise<'js>> {
   let (promise, resolve, _) = ctx.promise()?;
   resolve.call::<_, ()>((status,))?;
   Ok(promise)
}

fn installed_name(filename: &str) -> Option<String> {
   if !valid_file_name(filename, 128) || filename.eq_ignore_ascii_case("quickcss.css") {
      return None;
   }
   let lower = filename.to_ascii_lowercase();
   if !lower.ends_with(".css") {
      return None;
   }
   let name = if lower.ends_with(".theme.css") {
      filename.to_owned()
   } else {
      format!("{}.theme.css", &filename[..filename.len() - ".css".len()])
   };
   phoenix_themes::valid_theme_file(&name).then_some(name)
}

fn install_css(
   dir: &Path,
   filename: &str,
   bytes: &[u8],
   live: impl Fn() -> bool,
   selected: impl Fn() -> Option<String>,
) -> &'static str {
   if !live() {
      return "cancelled";
   }
   // The existing import parser checks support using local tokens and rules.
   if bytes.contains(&0) || prepare(filename, bytes).is_err() {
      return "invalid";
   }
   match install_theme_file(&dir.join(filename), bytes, live, selected) {
      SaveResult::Saved => "installed",
      SaveResult::Exists => "exists",
      SaveResult::Cancelled => "cancelled",
      SaveResult::InvalidLocation | SaveResult::Unavailable | SaveResult::Failed => "failed",
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use std::{
      cell::Cell,
      fs,
      path::PathBuf,
      sync::atomic::AtomicU64,
   };

   const FIRST: &[u8] = b"/** @name Blue */\n:root { --bg-primary: #0102ab; }\n";
   const SECOND: &[u8] = b"/** @name Red */\n:root { --bg-primary: #ab0201; }\n";
   const NAME: &str = "Garden.theme.css";

   struct Fixture(PathBuf);

   impl Fixture {
      fn new() -> Self {
         static NEXT: AtomicU64 = AtomicU64::new(0);
         loop {
            let path = std::env::temp_dir().join(format!(
               "sunbird-css-install-test-{}-{}",
               std::process::id(),
               NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            match fs::create_dir(&path) {
               Ok(()) => return Self(path),
               Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => (),
               Err(err) => panic!("create test directory: {err}"),
            }
         }
      }

      fn themes(&self) -> PathBuf {
         self.0.join("themes")
      }
   }

   impl Drop for Fixture {
      fn drop(&mut self) {
         let _ = fs::remove_dir_all(&self.0);
      }
   }

   #[test]
   fn preserves_canonical_theme_names_and_adds_extension_to_plain_css() {
      assert_eq!(installed_name("Floraison claire.THEME.CSS").as_deref(), Some("Floraison claire.THEME.CSS"));
      assert_eq!(installed_name("Garden.css").as_deref(), Some(NAME));
      for bad in [
         "", ".css", ".theme.css", "QuickCss.CSS", "x.theme.json",
         " a.css", "a.css ", "a..b.css", "test/b.css", "test\\b.css", "c:x.css",
         "x.theme\u{202e}.css", "COn.txt.css", "lpt².css",
      ] {
         assert!(installed_name(bad).is_none(), "{bad:?}");
      }
      assert!(installed_name(&format!("{}.css", "x".repeat(125))).is_none());
   }

   #[test]
   fn installs_under_themes_and_preserves_existing_bytes_and_config() {
      let fixture = Fixture::new();
      let config = fixture.0.join("themes.json");
      let persisted = b"{\"active\":\"Older.theme.css\",\"quick_css\":\"local overlay\"}";
      fs::write(&config, persisted).unwrap();
      assert_eq!(install_css(&fixture.themes(), NAME, FIRST, || true, || Some("Older.theme.css".into())), "installed");
      assert_eq!(fs::read(fixture.themes().join(NAME)).unwrap(), FIRST);
      assert_eq!(install_css(&fixture.themes(), NAME, SECOND, || true, || None), "exists");
      assert_eq!(fs::read(fixture.themes().join(NAME)).unwrap(), FIRST);
      assert_eq!(fs::read(config).unwrap(), persisted);
      assert_eq!(phoenix_themes::list_themes(&fixture.themes())[0].file, NAME);
      assert_eq!(fs::read_dir(fixture.themes()).unwrap().count(), 1);
   }

   #[test]
   fn rejects_unusable_css_and_never_resurrects_a_missing_active_file() {
      let fixture = Fixture::new();
      for payload in [
         &b""[..], &b"\xff"[..], &b"\0:root { --bg-primary: #0102ab; }"[..],
         &b"@import url('https://invalid.example/theme.css');"[..],
         &vec![b' '; MAX_THEME_BYTES + 1][..],
      ] {
         assert_eq!(install_css(&fixture.themes(), NAME, payload, || true, || None), "invalid");
      }
      assert!(!fixture.themes().exists());
      assert_eq!(install_css(&fixture.themes(), NAME, FIRST, || true, || Some("garden.THEME.css".into())), "failed");
      assert_eq!(fs::read_dir(fixture.themes()).unwrap().count(), 0);
   }

   #[test]
   fn rolls_back_unpublished_files_after_scope_loss() {
      let fixture = Fixture::new();
      let current = Cell::new(true);
      assert_eq!(install_css(&fixture.themes(), NAME, FIRST, || current.get(), || {
         current.set(false);
         None
      }), "cancelled");
      assert_eq!(fs::read_dir(fixture.themes()).unwrap().count(), 0);
   }

   #[test]
   fn never_overwrites_a_concurrent_destination() {
      let fixture = Fixture::new();
      let dest = fixture.themes().join(NAME);
      assert_eq!(install_css(&fixture.themes(), NAME, FIRST, || true, || {
         fs::write(&dest, SECOND).unwrap();
         None
      }), "exists");
      assert_eq!(fs::read(dest).unwrap(), SECOND);
      assert_eq!(fs::read_dir(fixture.themes()).unwrap().count(), 1);
   }

   #[test]
   fn rejects_non_regular_destinations_and_redirected_theme_directories() {
      let fixture = Fixture::new();
      fs::create_dir_all(fixture.themes().join(NAME)).unwrap();
      assert_eq!(install_css(&fixture.themes(), NAME, FIRST, || true, || None), "failed");
      assert!(fixture.themes().join(NAME).is_dir());

      let outside = Fixture::new();
      fs::remove_dir(fixture.themes().join(NAME)).unwrap();
      fs::remove_dir(fixture.themes()).unwrap();
      // A Windows junction needs no symlink privilege.
      let status = std::process::Command::new("cmd.exe")
         .args(["/d", "/c", "mklink", "/J"])
         .arg(fixture.themes())
         .arg(&outside.0)
         .output()
         .unwrap();
      assert!(status.status.success(), "create junction: {:?}", status.stderr);
      assert_eq!(install_css(&fixture.themes(), NAME, FIRST, || true, || None), "failed");
      assert!(!outside.0.join(NAME).exists());
      fs::remove_dir(fixture.themes()).unwrap();
   }

   #[test]
   fn js_returns_a_promise_and_fails_closed_without_a_foreground_scope() {
      let runtime = rquickjs::Runtime::new().unwrap();
      let context = rquickjs::Context::full(&runtime).unwrap();
      context.with(|ctx| {
         let themes = crate::js::themes::object(&ctx, "test").unwrap();
         ctx.globals().set("themes", themes).unwrap();
         let result: Promise<'_> = ctx.eval(
            "themes.installLocalCssForForeground('100000000000000001', 'A.css', new Uint8Array([0x61]))",
         ).unwrap();
         assert_eq!(result.finish::<String>().unwrap(), "cancelled");
         let result: Promise<'_> = ctx.eval(
            "themes.installLocalCssForForeground('100000000000000001', '../A.css', new Uint8Array([0x61]))",
         ).unwrap();
         assert_eq!(result.finish::<String>().unwrap(), "invalid");
      });
   }
}
