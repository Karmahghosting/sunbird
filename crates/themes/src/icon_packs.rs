//! Icon pack manifests and folders, shared by the mobile and desktop
//! runtimes: a pack is a folder of pictures with a `manifest.json`, and
//! `icons.json` names the one showing.

use std::{
   collections::{
      BTreeMap,
      BTreeSet,
   },
   path::{
      Component,
      Path,
      PathBuf,
   },
};

/// Longest accepted icon value.
pub const MAX_DATA: usize = 128 * 1024;
const CONFIG: &str = "icons.json";
const MANIFEST: &str = "manifest.json";

/// A pack's manifest, as its author wrote it.
#[derive(serde::Deserialize)]
pub struct Manifest {
   #[serde(default)]
   pub name:        String,
   #[serde(default)]
   pub description: String,
   #[serde(default)]
   pub author:      String,
   #[serde(default)]
   pub version:     String,
   #[serde(default)]
   pub icons:       BTreeMap<String, String>,
}

#[derive(Default, serde::Deserialize, serde::Serialize)]
struct Config {
   active: Option<String>,
}

/// One installed pack, as the settings pages list it.
#[derive(Clone)]
pub struct Pack {
   pub folder:      String,
   pub name:        String,
   pub description: String,
   pub author:      String,
   pub version:     String,
   pub icons:       usize,
   /// One icon of the pack, as the card's picture, drawn by the caller's
   /// resolver.
   pub preview:     Option<String>,
}

/// Every pack found, with each one's folder and manifest.
pub struct Found {
   pub packs:     Vec<Pack>,
   pub manifests: BTreeMap<String, (PathBuf, Manifest)>,
}

/// Whether `bytes` look like a JSON icon-pack manifest (an object with an
/// `icons` object), leaving JSON themes on the theme import path.
#[must_use]
pub fn is_manifest(bytes: &[u8]) -> bool {
   serde_json::from_slice::<serde_json::Value>(bytes)
      .is_ok_and(|value| value.get("icons").is_some_and(serde_json::Value::is_object))
}

/// Reads every pack in `home`'s icon-packs folder, `preview` turning a
/// manifest value into the card's picture.
pub fn find(home: &Path, preview: impl Fn(&Path, &str) -> Option<String>) -> Found {
   let found = std::fs::read_dir(home.join("icon-packs"))
      .into_iter()
      .flatten()
      .flatten()
      .map(|entry| entry.path())
      .filter(|path| path.is_dir())
      .collect::<Vec<PathBuf>>();
   let mut packs = Vec::new();
   let mut manifests = BTreeMap::new();
   for path in found {
      let Some(folder) = path.file_name().and_then(std::ffi::OsStr::to_str) else {
         continue;
      };
      if folder.starts_with('.') {
         continue;
      }
      let Ok(bytes) = std::fs::read(path.join(MANIFEST)) else {
         continue;
      };
      let Ok(manifest) = serde_json::from_slice::<Manifest>(&bytes) else {
         log::warn!("icon packs: {folder} has no readable {MANIFEST}");
         continue;
      };
      packs.push(Pack {
         folder:      folder.to_owned(),
         name:        if manifest.name.is_empty() {
            folder.to_owned()
         } else {
            manifest.name.clone()
         },
         description: manifest.description.clone(),
         author:      manifest.author.clone(),
         version:     manifest.version.clone(),
         icons:       manifest.icons.len(),
         preview:     manifest
            .icons
            .values()
            .find_map(|value| preview(&path, value)),
      });
      manifests.insert(folder.to_owned(), (path, manifest));
   }
   packs.sort_by(|a, b| a.folder.cmp(&b.folder));
   Found { packs, manifests }
}

/// The folder `icons.json` names, if any.
#[must_use]
pub fn active(home: &Path) -> Option<String> {
   let bytes = std::fs::read(home.join(CONFIG)).ok()?;
   serde_json::from_slice::<Config>(&bytes).ok()?.active
}

/// Makes `folder` the showing pack, or none, in `icons.json`.
pub fn set_active(home: &Path, folder: Option<&str>) -> Result<(), String> {
   let config = Config {
      active: folder.map(str::to_owned),
   };
   let path = home.join(CONFIG);
   let bytes = serde_json::to_vec(&config).map_err(|err| err.to_string())?;
   std::fs::create_dir_all(home).map_err(|err| format!("Creating {}: {err}", home.display()))?;
   let tmp = home.join(format!(".{CONFIG}.tmp.{}", std::process::id()));
   std::fs::write(&tmp, bytes).map_err(|err| format!("Saving {}: {err}", path.display()))?;
   if let Err(err) = std::fs::rename(&tmp, &path) {
      let _ = std::fs::remove_file(&tmp);
      return Err(format!("Saving {}: {err}", path.display()));
   }
   Ok(())
}

/// Saves `manifest` and any relative assets it names into `home/icon-packs`,
/// replacing an existing pack of the same slug only after every asset succeeds.
pub fn install_with(
   home: &Path,
   hint: &str,
   manifest: &[u8],
   mut fetch_asset: impl FnMut(&str) -> Result<Vec<u8>, String>,
) -> Result<String, String> {
   let parsed: Manifest =
      serde_json::from_slice(manifest).map_err(|err| format!("Not an icon pack: {err}"))?;
   if parsed.icons.is_empty() {
      return Err("The icon pack has no icons".to_owned());
   }
   let name = if parsed.name.is_empty() {
      hint.to_owned()
   } else {
      parsed.name
   };
   let folder = slug(&name);
   if folder.is_empty() {
      return Err("The icon pack needs a name".to_owned());
   }

   let mut unique = BTreeSet::new();
   for value in parsed.icons.values() {
      if value.starts_with("data:") {
         if value.len() > MAX_DATA {
            return Err(format!("Icon data URL exceeds {MAX_DATA} bytes"));
         }
         continue;
      }
      if safe_rel_path(value).is_none() {
         return Err(format!("Invalid icon path in manifest: {value}"));
      }
      unique.insert(value.as_str());
   }

   let mut assets = Vec::with_capacity(unique.len());
   for rel in unique {
      let bytes = fetch_asset(rel)?;
      if bytes.len() > MAX_DATA {
         return Err(format!("Icon asset {rel} is larger than {MAX_DATA} bytes"));
      }
      assets.push((rel, bytes));
   }

   let packs_dir = home.join("icon-packs");
   std::fs::create_dir_all(&packs_dir)
      .map_err(|err| format!("Creating {}: {err}", packs_dir.display()))?;
   let stage = packs_dir.join(format!(".staging-{folder}-{}", std::process::id()));
   let _ = std::fs::remove_dir_all(&stage);
   let write_staged = (|| -> Result<(), String> {
      std::fs::create_dir_all(&stage)
         .map_err(|err| format!("Creating {}: {err}", stage.display()))?;
      for (rel, bytes) in &assets {
         let dest = stage.join(rel);
         if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)
               .map_err(|err| format!("Creating {}: {err}", parent.display()))?;
         }
         std::fs::write(&dest, bytes)
            .map_err(|err| format!("Saving {}: {err}", dest.display()))?;
      }
      let manifest_path = stage.join(MANIFEST);
      std::fs::write(&manifest_path, manifest)
         .map_err(|err| format!("Saving {}: {err}", manifest_path.display()))
   })();
   if let Err(err) = write_staged {
      let _ = std::fs::remove_dir_all(&stage);
      return Err(err);
   }

   let dir = packs_dir.join(&folder);
   if dir.exists() {
      std::fs::remove_dir_all(&dir).map_err(|err| {
         let _ = std::fs::remove_dir_all(&stage);
         format!("Replacing {}: {err}", dir.display())
      })?;
   }
   if let Err(err) = std::fs::rename(&stage, &dir) {
      let _ = std::fs::remove_dir_all(&stage);
      return Err(format!("Saving {}: {err}", dir.display()));
   }
   Ok(name)
}

/// Saves a self-contained `manifest` (embedded `data:` URLs only).
pub fn install_self_contained(home: &Path, hint: &str, manifest: &[u8]) -> Result<String, String> {
   install_with(home, hint, manifest, |rel| {
      Err(format!(
         "This pack references external file '{rel}'; import it from a link or place its folder in \
          icon-packs/"
      ))
   })
}

/// Deletes pack `folder` from `home`'s icon-packs folder.
pub fn uninstall(home: &Path, folder: &str) -> Result<(), String> {
   if !is_single_folder(folder) {
      return Err(format!("Invalid icon pack folder: {folder}"));
   }
   let dir = home.join("icon-packs").join(folder);
   std::fs::remove_dir_all(&dir).map_err(|err| format!("Removing {}: {err}", dir.display()))
}

fn is_single_folder(folder: &str) -> bool {
   if folder.is_empty() || folder.starts_with('.') {
      return false;
   }
   let mut parts = Path::new(folder).components();
   matches!(parts.next(), Some(Component::Normal(_))) && parts.next().is_none()
}

/// A folder name from `name`: letters, digits and dashes.
fn slug(name: &str) -> String {
   let mut slug = String::new();
   let mut dash = false;
   for letter in name.chars() {
      if letter.is_ascii_alphanumeric() {
         slug.push(letter.to_ascii_lowercase());
         dash = false;
      } else if !dash && !slug.is_empty() {
         slug.push('-');
         dash = true;
      }
   }
   slug.trim_end_matches('-').to_owned()
}

/// Whether `value` names a scheme, like `https:` or `file:`, so a pack value
/// cannot reach a host or the network.
#[must_use]
pub fn has_scheme(value: &str) -> bool {
   value.find(':').is_some_and(|at| {
      at > 0
         && value[..at]
            .chars()
            .all(|letter| letter.is_ascii_alphanumeric() || matches!(letter, '+' | '-' | '.'))
   })
}

/// `value` as a relative path with only normal components (no leading `/`, `..`,
/// `.`, backslashes, or URI schemes).
#[must_use]
pub fn safe_rel_path(value: &str) -> Option<&Path> {
   if value.is_empty() || value.starts_with('/') || value.contains('\\') || has_scheme(value) {
      return None;
   }
   let path = Path::new(value);
   let mut any = false;
   for comp in path.components() {
      match comp {
         Component::Normal(_) => any = true,
         _ => return None,
      }
   }
   any.then_some(path)
}

/// `value` under `pack`, canonical, or `None` when it leaves it, through `..`
/// or a symlink.
#[must_use]
pub fn inside(pack: &Path, value: &str) -> Option<PathBuf> {
   let rel = safe_rel_path(value)?;
   let root = pack.canonicalize().ok()?;
   let path = pack.join(rel).canonicalize().ok()?;
   path.starts_with(&root).then_some(path)
}

/// At most [`MAX_DATA`] bytes of `path`, read no further.
#[must_use]
pub fn read_capped(path: &Path) -> Option<Vec<u8>> {
   use std::io::Read as _;

   let mut bytes = Vec::new();
   std::fs::File::open(path)
      .ok()?
      .take(MAX_DATA as u64 + 1)
      .read_to_end(&mut bytes)
      .ok()?;
   (bytes.len() <= MAX_DATA).then_some(bytes)
}

/// The image MIME type of `bytes`, sniffing magic bytes first so symlinks to
/// extensionless files keep their real type, then falling back to `name`.
#[must_use]
pub fn sniff_mime(bytes: &[u8], name: Option<&str>) -> Option<&'static str> {
   let trimmed = bytes
      .strip_prefix(&[0xEF, 0xBB, 0xBF])
      .unwrap_or(bytes)
      .trim_ascii_start();
   if trimmed.starts_with(b"<svg")
      || trimmed.starts_with(b"<?xml")
      || (trimmed.starts_with(b"<!--") && std::str::from_utf8(trimmed).is_ok_and(|s| s.contains("<svg")))
   {
      return Some("image/svg+xml");
   }
   if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
      return Some("image/png");
   }
   if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
      return Some("image/jpeg");
   }
   if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
      return Some("image/gif");
   }
   if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
      return Some("image/webp");
   }
   let ext = name
      .and_then(|n| Path::new(n).extension())
      .and_then(std::ffi::OsStr::to_str)?;
   if ext.eq_ignore_ascii_case("svg") {
      Some("image/svg+xml")
   } else if ext.eq_ignore_ascii_case("png") {
      Some("image/png")
   } else if ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg") {
      Some("image/jpeg")
   } else if ext.eq_ignore_ascii_case("gif") {
      Some("image/gif")
   } else if ext.eq_ignore_ascii_case("webp") {
      Some("image/webp")
   } else {
      None
   }
}

#[cfg(test)]
mod tests {
   use super::{
      has_scheme,
      safe_rel_path,
      sniff_mime,
   };

   #[test]
   fn a_scheme_is_not_a_file_name() {
      assert!(has_scheme("https://x"));
      assert!(has_scheme("file:/x"));
      assert!(!has_scheme("icons/x.png"));
      assert!(safe_rel_path("icons/x.png").is_some());
      assert!(safe_rel_path("../outside.png").is_none());
      assert!(safe_rel_path("C:\\evil.png").is_none());
   }

   #[test]
   fn mime_sniffing_handles_bom_and_magic_bytes() {
      assert_eq!(sniff_mime(b"\xEF\xBB\xBF  <svg/>", None), Some("image/svg+xml"));
      assert_eq!(
         sniff_mime(b"\x89PNG\r\n\x1a\nrest", Some("payload.bin")),
         Some("image/png")
      );
      assert_eq!(sniff_mime(b"not an image", None), None);
   }
}
