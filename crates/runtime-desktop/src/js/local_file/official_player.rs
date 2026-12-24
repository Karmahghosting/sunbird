//! Windows x64 only. The optional helper is pinned at SDK build time. Never
//! accept an executable, address, cookie or custom headers from a plugin.

use std::{
   fs::{File, OpenOptions},
   io::{Read, Write},
   os::windows::fs::OpenOptionsExt,
   path::Path,
   process::{Command, Stdio},
   sync::atomic::{AtomicBool, Ordering},
   time::{Duration, Instant},
};

use phoenix_runtime::{
   js::{background::{LocalFileScope, Settlement, in_background_guarded}, granted},
   permissions::Permission,
};
use rquickjs::{Ctx, Function, Object, Promise};
use sha2::{Digest, Sha256};

use super::{OPEN_REPARSE_POINT, SHARE_READ, live_scope, locked_local_directory, regular_local_handle};

const PIN: Option<&str> = option_env!("SUNBIRD_OFFICIAL_PLAYER_SHA256");
const FILES: [&str; 3] = ["SunbirdPlayer.exe", "Microsoft.Web.WebView2.Core.dll", "WebView2Loader.dll"];
const MAX_FILE: u64 = 4 * 1024 * 1024;
static BUSY: AtomicBool = AtomicBool::new(false);

struct Permit;

impl Permit {
   fn acquire() -> Option<Self> {
      BUSY.compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed).ok().map(|_| Self)
   }
}

impl Drop for Permit {
   fn drop(&mut self) {
      BUSY.store(false, Ordering::Release);
   }
}

// Keep the request private to the pipe. Process lists must not reveal media IDs.
fn request(kind: &str, id: &str, start: f64) -> Option<String> {
   if !(0.0..=604_800.0).contains(&start) || start.fract() != 0.0 {
      return None;
   }
   match kind {
      "youtube" if id.len() == 11 && id.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')) => {}
      "tidal-track" | "tidal-album" if start == 0.0 && (1..=16).contains(&id.len())
         && !id.starts_with('0') && id.bytes().all(|c| c.is_ascii_digit()) => {}
      _ => return None,
   }
   Some(format!("{kind} {id} {start:.0}\n"))
}

fn digest_hex(digest: Sha256) -> String {
   use std::fmt::Write as _;
   let mut hex = String::with_capacity(64);
   for byte in digest.finalize() {
      let _ = write!(&mut hex, "{byte:02x}");
   }
   hex
}

fn checked_files(root: &Path, pin: &str) -> Option<Vec<File>> {
   let mut handles = Vec::new();
   let mut digest = Sha256::new();
   for name in FILES {
      let path = root.join(name);
      let mut file = OpenOptions::new().read(true).share_mode(SHARE_READ)
         .custom_flags(OPEN_REPARSE_POINT).open(&path).ok()?;
      if !regular_local_handle(&file, &path) {
         return None;
      }
      let length = file.metadata().ok()?.len();
      if length == 0 || length > MAX_FILE {
         return None;
      }
      let mut data = Vec::new();
      Read::by_ref(&mut file).take(MAX_FILE + 1).read_to_end(&mut data).ok()?;
      if u64::try_from(data.len()).ok()? != length {
         return None;
      }
      digest.update(Sha256::digest(data));
      handles.push(file);
   }
   // Reject side-loaded DLLs and application configuration overrides.
   let entries = root.read_dir().ok()?.take(FILES.len() + 1).collect::<Result<Vec<_>, _>>().ok()?;
   if entries.len() != FILES.len() || !digest_hex(digest).eq_ignore_ascii_case(pin) {
      return None;
   }
   Some(handles)
}

fn play(scope: &LocalFileScope, message: &str, pin: &str) -> Option<bool> {
   let root = phoenix_runtime::state()?.plugins_dir().parent()?.join("official-player");
   let (root, _directories) = locked_local_directory(&root, SHARE_READ).ok()?;
   let _files = checked_files(&root, pin)?;
   if !live_scope(scope) { return None; }
   // No Discord environment, cookies, account ID, arbitrary arguments, shell,
   // inherited WebView2 flags or executable search through a writable PATH.
   let mut cmd = Command::new(root.join(FILES[0]));
   cmd.env_clear().current_dir(&root)
      .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
   for key in ["SystemRoot", "WINDIR", "LOCALAPPDATA", "APPDATA", "USERPROFILE", "TEMP", "TMP"] {
      cmd.env(key, std::env::var_os(key)?);
   }
   let mut child = cmd.spawn().ok()?;
   let started = Instant::now();
   if let Some(mut pipe) = child.stdin.take()
      && pipe.write_all(message.as_bytes()).is_ok()
   {
      while started.elapsed() < Duration::from_secs(4 * 3600) && live_scope(scope) {
         match child.try_wait() {
            Ok(Some(status)) => return Some(status.success()),
            Ok(None) => std::thread::sleep(Duration::from_millis(750)),
            Err(_) => break,
         }
      }
      drop(pipe); // EOF requests a clean shutdown, including profile disposal.
      for _ in 0..20 {
         if child.try_wait().ok().flatten().is_some() { return None; }
         std::thread::sleep(Duration::from_millis(100));
      }
   }
   let _ = child.kill();
   let _ = child.wait();
   None
}

fn declined<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Promise<'js>> {
   let (promise, resolve, _) = ctx.promise()?;
   resolve.call::<_, ()>((false,))?;
   Ok(promise)
}

pub(super) fn bind<'js>(ctx: &Ctx<'js>, ui: &Object<'js>, plugin: &str) -> rquickjs::Result<()> {
   let Some(pin) = PIN.filter(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit())) else {
      return Ok(());
   };
   let Some(grant) = granted(ctx, plugin).filter(|grant| grant.allows(Permission::Http)) else {
      return Ok(());
   };
   let owner = plugin.to_owned();
   ui.set("openOfficialPlayer", Function::new(ctx.clone(), move |ctx: Ctx<'js>, account: String, kind: String, id: String, start: f64| {
      let Some(message) = request(&kind, &id, start) else { return declined(&ctx) };
      let Some(scope) = LocalFileScope::capture(&ctx, &owner, &grant)
         .filter(|scope| scope.account().to_string() == account) else { return declined(&ctx) };
      let Some(permit) = Permit::acquire() else { return declined(&ctx) };
      in_background_guarded(&ctx, &owner, permit, move || {
         Settlement::Bool(Ok(play(&scope, &message, pin).unwrap_or(false)))
      })
   })?)
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn only_typed_player_identifiers_reach_the_private_pipe() {
      assert_eq!(request("youtube", "ABCd_-01234", 13.0).as_deref(), Some("youtube ABCd_-01234 13\n"));
      assert_eq!(request("tidal-track", "123", 0.0).as_deref(), Some("tidal-track 123 0\n"));
      for (kind, id, start) in [
         ("tidal-track", "1", 1.0), ("tidal-album", "000", 0.0), ("tidal-track", "1\n2", 0.0),
         ("youtube", "../path/xxx", 0.0), ("youtube", "123456789ab", 0.25), ("youtube", "123456789ab", f64::NAN),
         ("youtube", "123456789ab", 604_801.0), ("browser", "123456789ab", 0.0),
      ] {
         assert!(request(kind, id, start).is_none());
      }
   }

   #[test]
   fn invalid_pin_or_extra_files_do_not_launch_a_helper() {
      let dir = std::env::temp_dir().join(format!("sunbird-player-test-{}", std::process::id()));
      std::fs::create_dir(&dir).unwrap();
      let mut digest = Sha256::new();
      for name in FILES {
         std::fs::write(dir.join(name), name).unwrap();
         digest.update(Sha256::digest(name.as_bytes()));
      }
      let pin = digest_hex(digest);
      let (root, locks) = locked_local_directory(&dir, SHARE_READ).unwrap();
      assert!(checked_files(&root, &"0".repeat(64)).is_none());
      assert!(checked_files(&root, &pin).is_some());
      let config = dir.join("SunbirdPlayer.exe.config");
      std::fs::write(&config, b"").unwrap();
      assert!(checked_files(&root, &pin).is_none());
      drop(locks);
      std::fs::remove_file(config).unwrap();
      for name in FILES { std::fs::remove_file(dir.join(name)).unwrap(); }
      std::fs::remove_dir(dir).unwrap();
   }
}
