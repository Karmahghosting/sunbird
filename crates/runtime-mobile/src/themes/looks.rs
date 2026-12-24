//! Who set the theme showing, so a plugin stopping takes back only its own,
//! and the theme files Sunbird's home keeps. The same rules as desktop's
//! `looks`: applying a file saves it for the next start, CSS a plugin passes
//! lasts until something replaces it, and clearing forgets the saved file.

use std::{
   path::PathBuf,
   sync::{
      Mutex,
      MutexGuard,
      PoisonError,
   },
};

use phoenix_themes::{
   Param,
   Picked,
   ThemeConfig,
   ThemeSpec,
   import,
   list_themes,
   load_active_spec,
   load_config,
   read_contained_theme,
   save_config,
   store::read_config,
};

#[derive(Clone, PartialEq, Eq)]
pub enum Owner {
   /// The Themes page, which no plugin can release.
   Settings,
   Js(String),
   /// The id of the look a wasm plugin holds.
   Wasm(u64),
}

struct Held {
   owner: Owner,
   /// The themes folder file, `None` for CSS a plugin passed.
   file:  Option<String>,
}

// A plugin switching themes and the settings worker editing a radius both
// replace themes.json. Keep the read, write and live change together.
fn held() -> MutexGuard<'static, Option<Held>> {
   static HELD: Mutex<Option<Held>> = Mutex::new(None);
   HELD.lock().unwrap_or_else(PoisonError::into_inner)
}

fn home() -> Option<PathBuf> {
   phoenix_runtime::state().map(|state| state.home.clone())
}

pub fn themes_dir() -> PathBuf {
   home().map_or_else(|| PathBuf::from("themes"), |home| super::themes_dir(&home))
}

fn config() -> ThemeConfig {
   home().map_or_else(ThemeConfig::default, |home| {
      load_config(&super::config_path(&home))
   })
}

fn edit(change: impl FnOnce(&mut ThemeConfig) -> bool) -> Result<ThemeConfig, String> {
   let path = super::config_path(&home().ok_or("Sunbird has not started")?);
   let mut config =
      read_config(&path).map_err(|err| format!("Could not read themes.json: {err}"))?;
   if change(&mut config) {
      save_config(&path, &config).map_err(|err| format!("Could not save themes.json: {err}"))?;
   }
   Ok(config)
}

/// Shows `file` from the themes folder and saves it for the next start.
pub fn apply_file(owner: Owner, file: &str) -> Result<(), String> {
   super::ready().map_err(|off| off.to_string())?;
   let raw = read_contained_theme(&themes_dir(), file)?;
   if !ThemeSpec::parse_file(file, &raw)?.is_active() {
      return Err(format!("theme {file} sets no colors"));
   }
   let mut held = held();
   let config = edit(|config| {
      config.active = Some(file.to_owned());
      true
   })?;
   show(&config)?;
   *held = Some(Held {
      owner,
      file: Some(file.to_owned()),
   });
   drop(held);
   Ok(())
}

/// Shows `css` until something replaces it. Returns whether it themes
/// anything, and changes nothing on a build theming is off on.
pub fn set_css(owner: Owner, css: &str) -> bool {
   if super::ready().is_err() {
      return false;
   }
   let spec = ThemeSpec::parse_css(css);
   let active = spec.is_active();
   let mut held = held();
   let saved = forget_saved();
   if super::show(Some(&spec), None).is_err() {
      return false;
   }
   *held = Some(Held { owner, file: None });
   drop(held);
   if saved.is_err() {
      phoenix_runtime::toast("Could not clear the saved theme. It may return after restart.");
   }
   crate::settings::repaint();
   active
}

pub fn owns_file(owner: &Owner) -> bool {
   held()
      .as_ref()
      .is_some_and(|held| &held.owner == owner && held.file.is_some())
}

/// Reads the active file again, for a plugin that edited it.
pub fn reload() -> Result<(), String> {
   let _held = held();
   show(&config())
}

pub(super) fn saved_radius(config: &ThemeConfig) -> Option<u16> {
   config
      .active
      .as_deref()
      .and_then(|file| config.look(file).radius)
}

/// The active theme includes Quick CSS. Other themes preview their own
/// settings.
pub fn radius(file: &str) -> u16 {
   let mut config = config();
   if showing(held().as_ref(), &config) == Some(file) && super::ready().is_ok() {
      return super::radius();
   }
   let saved = config.look(file).radius;
   config.active = Some(file.to_owned());
   config.quick_css.clear();
   let spec = saved
      .is_none()
      .then(|| load_active_spec(&themes_dir(), &config))
      .flatten();
   super::current(phoenix_themes::mobile::radii(spec.as_ref(), saved))
}

pub fn set_radius(file: &str, percent: u16) -> bool {
   let held = held();
   let Ok(config) = edit(|config| {
      config.looks.entry(file.to_owned()).or_default().radius = Some(percent);
      true
   }) else {
      drop(held);
      phoenix_runtime::toast("Could not save the corner radius");
      return false;
   };
   if showing(held.as_ref(), &config) == Some(file) && super::ready().is_ok() {
      let previous = super::radius();
      super::set_radius(None, Some(percent));
      if previous != percent {
         super::live::redraw_radius();
      }
   }
   drop(held);
   true
}

/// What was picked for `file`'s `@param`s.
pub fn picked(file: &str) -> Picked {
   config().picked(file)
}

/// Saves `picked` for `file`'s `@param`s in `themes.json`, forgetting them
/// when empty, and shows them when `file` is the theme showing.
pub fn set_picked(file: &str, picked: Picked) {
   let held = held();
   let Ok(config) = edit(|config| {
      if picked.is_empty() {
         config.settings.remove(file);
      } else {
         config.settings.insert(file.to_owned(), picked);
      }
      true
   }) else {
      drop(held);
      phoenix_runtime::toast("Could not save the theme settings");
      return;
   };
   if showing(held.as_ref(), &config) == Some(file) {
      let _ = show(&config);
   }
}

pub fn quick_css() -> String {
   config().quick_css
}

/// Brings back Discord's colors, or quick CSS alone, and forgets the saved
/// theme.
pub fn clear() {
   let result = clear_held(&mut held());
   if let Err(err) = result {
      phoenix_runtime::toast(&err);
   }
}

fn clear_held(held: &mut Option<Held>) -> Result<(), String> {
   let config = forget_saved()?;
   *held = None;
   show(&config)
}

fn show(config: &ThemeConfig) -> Result<(), String> {
   let spec = load_active_spec(&themes_dir(), config);
   super::show(spec.as_ref(), saved_radius(config)).map_err(|off| off.to_string())?;
   crate::settings::repaint();
   Ok(())
}

fn forget_saved() -> Result<ThemeConfig, String> {
   edit(|config| config.active.take().is_some())
}

/// Clears the theme where `owner` set it last.
pub fn release(owner: &Owner) {
   let mut held = held();
   if held.as_ref().is_some_and(|held| &held.owner == owner)
      && let Err(err) = clear_held(&mut held)
   {
      drop(held);
      phoenix_runtime::toast(&err);
   }
}

/// The file showing, whether a plugin applied it or Discord started with it.
pub fn active_file() -> Option<String> {
   showing(held().as_ref(), &config()).map(str::to_owned)
}

fn showing<'a>(held: Option<&'a Held>, config: &'a ThemeConfig) -> Option<&'a str> {
   held.map_or(config.active.as_deref(), |held| held.file.as_deref())
}

/// Checks `bytes` imported as `name` and saves them into the themes folder.
pub fn import(name: &str, bytes: &[u8]) -> Result<String, String> {
   let theme = import::prepare(name, bytes).map_err(|err| format!("Not imported: {err}"))?;
   let replaced = import::save(&themes_dir(), &theme).map_err(|err| err.to_string())?;
   if !replaced {
      return Ok(format!("Imported {}", theme.file));
   }
   if active_file().as_deref() == Some(theme.file.as_str()) {
      reload().map_err(|err| format!("Updated {}, but not shown: {err}", theme.file))?;
   }
   Ok(format!("Updated {}", theme.file))
}

/// Imports the theme `url` serves, over HTTPS only (every redirect too) and
/// without Discord's session.
pub fn download(url: &str) -> Result<String, String> {
   if !url.starts_with("https://") && !phoenix_runtime::fetch::local_http(url) {
      return Err("Theme links must use https, or http on the local network".to_owned());
   }
   let request = phoenix_runtime::fetch::Request {
      url:              url.to_owned(),
      method:           "GET".to_owned(),
      headers:          Vec::new(),
      body:             None,
      follow_redirects: false,
   };
   let response = phoenix_runtime::fetch::send_within(request, |next| {
      next.starts_with("https://") || phoenix_runtime::fetch::local_http(next)
   })
      .map_err(|err| format!("Downloading the theme: {err}"))?;
   if !(200..300).contains(&response.status) {
      return Err(format!("Downloading the theme: HTTP {}", response.status));
   }
   import(url, &response.body)
}

/// Deletes `file`, clearing it first when it is showing.
pub fn delete(file: &str) -> Result<String, String> {
   let mut held = held();
   if showing(held.as_ref(), &config()) == Some(file) {
      clear_held(&mut held)?;
   }
   import::delete(&themes_dir(), file).map_err(|err| err.to_string())?;
   drop(held);
   Ok(format!("Deleted {file}"))
}

/// A theme file in the themes folder.
pub struct Listed {
   pub file:        String,
   pub name:        String,
   pub description: Option<String>,
   pub author:      Option<String>,
   /// The settings its `@param` tags give.
   pub params:      Vec<Param>,
}

/// Installed Sunbird stylesheets and JSON manifests.
pub fn list() -> Vec<Listed> {
   list_themes(&themes_dir())
      .into_iter()
      .map(|theme| {
         Listed {
            file:        theme.file,
            name:        theme.meta.name,
            description: theme.meta.description,
            author:      theme.meta.author,
            params:      theme.meta.params,
         }
      })
      .collect()
}
