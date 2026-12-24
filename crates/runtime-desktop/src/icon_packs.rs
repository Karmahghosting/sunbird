//! Icon packs for Desktop Phoenix: a folder of images and a manifest, in the
//! same format phones use. A pack names Phoenix icons, and the asset loader
//! answers with the pack's picture instead of Discord's own.

use std::{
   collections::BTreeMap,
   path::{
      Path,
      PathBuf,
   },
   sync::{
      LazyLock,
      Mutex,
      OnceLock,
      PoisonError,
      RwLock,
   },
};

use base64::{
   Engine,
   engine::general_purpose::STANDARD,
};
use phoenix_runtime::fetch::{
   self,
   Request,
};
use phoenix_themes::icon_packs::{
   self as shared,
   MAX_DATA,
   Pack,
};

/// Prefix of the asset paths that draw pack icons.
pub const PACK: &str = "sunbird/icons/pack/";
/// The size an embedded picture is drawn at, in points.
const SIZE: f64 = 24.0;

#[derive(Default)]
struct Active {
   /// Bumped on every reload so GPUI's path-keyed asset cache serves fresh bytes.
   generation: u64,
   showing:    Option<String>,
   icons:      BTreeMap<String, Vec<u8>>,
   paths:      BTreeMap<String, &'static str>,
}

static ACTIVE: LazyLock<RwLock<Active>> = LazyLock::new(|| RwLock::new(Active::default()));

/// Every pack found, in folder order.
static PACKS: Mutex<Vec<Pack>> = Mutex::new(Vec::new());

/// The Sunbird home the packs live in, from the loader's start.
static HOME: OnceLock<PathBuf> = OnceLock::new();

/// One pack mutation at a time so overlapping settings workers cannot publish
/// stale selections or interleave disk writes.
static MUTATIONS: Mutex<()> = Mutex::new(());

fn mutate<T>(change: impl FnOnce() -> T) -> T {
   let _guard = MUTATIONS.lock().unwrap_or_else(PoisonError::into_inner);
   change()
}

fn home() -> Result<&'static Path, String> {
   HOME
      .get()
      .map(PathBuf::as_path)
      .ok_or_else(|| "Sunbird has no home yet".to_owned())
}

/// Every pack found, in folder order.
pub fn packs() -> Vec<Pack> {
   PACKS
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .clone()
}

/// The folder of the pack showing, if one is.
pub fn showing() -> Option<String> {
   ACTIVE
      .read()
      .unwrap_or_else(PoisonError::into_inner)
      .showing
      .clone()
}

/// Loads every pack, then the one `icons.json` names.
pub fn load(home: &Path) {
   let _ = HOME.set(home.to_path_buf());
   let found = shared::find(home, |path, value| {
      let bytes = resolve(path, value)?;
      let svg = drawable(bytes, Some(value))?;
      (svg.len() <= crate::icons::MAX_SVG)
         .then(|| String::from_utf8(svg).ok())
         .flatten()
   });
   *PACKS.lock().unwrap_or_else(PoisonError::into_inner) = found.packs;

   let showing = shared::active(home).filter(|name| found.manifests.contains_key(name));
   let mut icons = BTreeMap::new();
   if let Some((path, manifest)) = showing.as_ref().and_then(|name| found.manifests.get(name)) {
      for (key, value) in &manifest.icons {
         if let Some(bytes) = resolve(path, value)
            && let Some(svg) = drawable(bytes, Some(value))
         {
            icons
               .entry(phoenix_themes::icon_name(key))
               .or_insert(svg);
         }
      }
   }
   let mut state = ACTIVE.write().unwrap_or_else(PoisonError::into_inner);
   state.generation = state.generation.wrapping_add(1);
   state.showing = showing;
   state.icons = icons;
   state.paths.clear();
}

/// Turns pack `folder` on (replacing any active pack) or off if it is currently
/// showing. Returns whether the active selection changed.
pub fn set_enabled(folder: &str, on: bool) -> Result<bool, String> {
   let home = home()?;
   mutate(|| {
      let next = if on {
         Some(folder)
      } else if showing().as_deref() == Some(folder) {
         None
      } else {
         return Ok(false);
      };
      shared::set_active(home, next)?;
      load(home);
      Ok(true)
   })
}

/// Installs `manifest`, copying any relative icon files from `base_dir`.
pub fn install_from_dir(
   hint: &str,
   manifest: &[u8],
   base_dir: Option<&Path>,
) -> Result<String, String> {
   let home = home()?;
   mutate(|| {
      let name = shared::install_with(home, hint, manifest, |rel| {
         let Some(dir) = base_dir else {
            return Err(format!("Cannot resolve relative icon '{rel}' without a folder"));
         };
         let src = shared::inside(dir, rel)
            .ok_or_else(|| format!("Icon file '{rel}' is missing or outside the pack folder"))?;
         shared::read_capped(&src)
            .ok_or_else(|| format!("Icon file '{rel}' could not be read or exceeds {MAX_DATA} bytes"))
      })?;
      load(home);
      Ok(name)
   })
}

/// Installs `manifest` downloaded from `url`, fetching any relative icon files
/// from the same base URL.
pub fn install_from_url(url: &str, manifest: &[u8]) -> Result<String, String> {
   let home = home()?;
   let base = url
      .split(['?', '#'])
      .next()
      .and_then(|clean| clean.rsplit_once('/').map(|(prefix, _)| prefix))
      .unwrap_or("");
   let hint = url
      .split(['?', '#'])
      .next()
      .and_then(|clean| clean.rsplit('/').next())
      .unwrap_or("pack")
      .trim_end_matches(".json");
   mutate(|| {
      let name = shared::install_with(home, hint, manifest, |rel| {
         if base.is_empty() {
            return Err(format!("Cannot resolve relative icon '{rel}' from {url}"));
         }
         let asset_url = format!("{base}/{rel}");
         let request = Request {
            url:              asset_url,
            method:           "GET".to_owned(),
            headers:          Vec::new(),
            body:             None,
            follow_redirects: false,
         };
         let response = fetch::send_within(request, |next| {
            next.starts_with("https://") || fetch::local_http(next)
         })
         .map_err(|err| format!("Downloading {rel}: {err}"))?;
         if !(200..300).contains(&response.status) {
            return Err(format!("Downloading {rel}: HTTP {}", response.status));
         }
         Ok(response.body)
      })?;
      load(home);
      Ok(name)
   })
}

/// Deletes pack `folder` and turns it off.
pub fn remove(folder: &str) -> Result<(), String> {
   let home = home()?;
   mutate(|| {
      shared::uninstall(home, folder)?;
      let saved = if shared::active(home).as_deref() == Some(folder) {
         shared::set_active(home, None)
      } else {
         Ok(())
      };
      // The pack is gone from disk either way, so the loaded state follows.
      load(home);
      saved
   })
}

/// The active pack's picture for Phoenix icon `name`, as SVG source.
pub fn icon(name: &str) -> Option<Vec<u8>> {
   ACTIVE
      .read()
      .unwrap_or_else(PoisonError::into_inner)
      .icons
      .get(name)
      .cloned()
}

/// The asset path that draws pack icon `name`, if the pack has it.
pub fn path(name: &str) -> Option<&'static str> {
   {
      let state = ACTIVE.read().unwrap_or_else(PoisonError::into_inner);
      if !state.icons.contains_key(name) {
         return None;
      }
      if let Some(&cached) = state.paths.get(name) {
         return Some(cached);
      }
   }
   let mut state = ACTIVE.write().unwrap_or_else(PoisonError::into_inner);
   if !state.icons.contains_key(name) {
      return None;
   }
   let generation = state.generation;
   Some(*state.paths.entry(name.to_owned()).or_insert_with(|| {
      crate::gpui::intern_str(&format!("{PACK}{generation}/{name}"))
   }))
}

/// `bytes` as SVG source: kept when already SVG, wrapped in `<svg><image>` for
/// raster formats, or `None` for unrecognized data.
fn drawable(bytes: Vec<u8>, hint: Option<&str>) -> Option<Vec<u8>> {
   let mime = shared::sniff_mime(&bytes, hint)?;
   if mime == "image/svg+xml" {
      return Some(bytes);
   }
   Some(
      format!(
         "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{SIZE}\" height=\"{SIZE}\" \
          viewBox=\"0 0 {SIZE} {SIZE}\"><image width=\"{SIZE}\" height=\"{SIZE}\" \
          href=\"data:{mime};base64,{}\"/></svg>",
         STANDARD.encode(bytes)
      )
      .into_bytes(),
   )
}

/// A manifest value as bytes, or `None` when it breaks the pack rules.
fn resolve(pack: &Path, value: &str) -> Option<Vec<u8>> {
   if value.len() > MAX_DATA {
      return None;
   }
   if let Some(data) = value.strip_prefix("data:") {
      let (meta, payload) = data.split_once(',')?;
      if meta.ends_with(";base64") {
         return STANDARD.decode(payload).ok();
      }
      if meta.starts_with("image/svg+xml") {
         return Some(percent_decode(payload));
      }
      return None;
   }
   shared::read_capped(&shared::inside(pack, value)?)
}

fn percent_decode(input: &str) -> Vec<u8> {
   let bytes = input.as_bytes();
   let mut out = Vec::with_capacity(bytes.len());
   let mut i = 0;
   while i < bytes.len() {
      if bytes[i] == b'%'
         && i + 2 < bytes.len()
         && let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
      {
         out.push((hi << 4) | lo);
         i += 3;
      } else {
         out.push(bytes[i]);
         i += 1;
      }
   }
   out
}

const fn hex(byte: u8) -> Option<u8> {
   match byte {
      b'0'..=b'9' => Some(byte - b'0'),
      b'a'..=b'f' => Some(byte - b'a' + 10),
      b'A'..=b'F' => Some(byte - b'A' + 10),
      _ => None,
   }
}
