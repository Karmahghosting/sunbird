//! Searching plugin lists and sharing installed plugins through
//! `sunbird-plugins.json`.
//!
//! The file names each plugin an install has, whether it is on, and the
//! settings the user changed. The site reads the same file to preselect the
//! plugins it bundles.

use std::{
   collections::BTreeMap,
   fmt,
};

use serde::{
   Deserialize,
   Serialize,
};

use crate::{
   ChoiceSpec,
   Chosen,
   Control,
   PluginInfo,
   update::Catalog,
};

/// Whether every word of `query` is in `name` or `description`, ignoring case
/// and the dashes in plugin names, so "message logger" and "messagelogger"
/// both find `message-logger`.
#[must_use]
pub fn matches_query(name: &str, description: Option<&str>, query: &str) -> bool {
   let fold = |text: &str| text.to_lowercase().replace(['-', '_'], " ");
   let name = fold(name);
   let compact = name.replace(' ', "");
   let text = format!("{name} {}", description.map_or_else(String::new, fold));
   fold(query)
      .split_whitespace()
      .all(|word| text.contains(word) || compact.contains(word))
}

/// The format version this build writes and reads.
const VERSION: u32 = 1;
/// More than any real list needs, so a wrong file is refused before parsing.
const MAX_BYTES: usize = 1 << 20;

/// The name exports suggest.
pub const FILE_NAME: &str = "sunbird-plugins.json";

#[derive(Serialize, Deserialize)]
struct List {
   sunbird: u32,
   plugins: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
   name:     String,
   #[serde(default = "on")]
   enabled:  bool,
   #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
   settings: BTreeMap<String, Value>,
}

const fn on() -> bool {
   true
}

/// A setting's value, or anything else a hand-edited file holds there, which
/// is skipped rather than refusing the whole list.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Value {
   Chosen(Chosen),
   #[serde(skip_serializing)]
   Other(serde::de::IgnoredAny),
}

/// What `plugins.json` keeps of each plugin's settings.
#[derive(Default, Deserialize)]
struct Saved {
   #[serde(default)]
   settings: BTreeMap<String, BTreeMap<String, Chosen>>,
}

#[derive(Debug, flub::Error)]
pub enum ListError {
   #[error("the runtime has not started")]
   NotStarted,
   #[error("the file is over 1 MiB, not a plugin list")]
   TooLarge,
   #[error("not a Sunbird plugin list: {0}")]
   Json(serde_json::Error),
   #[error("the list is format {0}, update Sunbird to import it")]
   Newer(u32),
}

/// Every plugin with its switch and the settings the user changed, as JSON.
/// Secret settings (tokens) never leave, nor buttons and notices.
pub fn export() -> Result<String, ListError> {
   let state = crate::state().ok_or(ListError::NotStarted)?;
   let saved = std::fs::read(state.choices_path())
      .ok()
      .and_then(|bytes| serde_json::from_slice::<Saved>(&bytes).ok())
      .unwrap_or_default();
   let plugins = crate::plugins()
      .iter()
      .map(|plugin| entry(plugin, saved.settings.get(&plugin.name)))
      .collect();
   serde_json::to_string_pretty(&List {
      sunbird: VERSION,
      plugins,
   })
   .map_err(ListError::Json)
}

fn entry(plugin: &PluginInfo, saved: Option<&BTreeMap<String, Chosen>>) -> Entry {
   let settings = plugin
      .settings
      .iter()
      .filter_map(|setting| {
         let value = accept(&setting.control, saved?.get(&setting.key)?)?;
         Some((setting.key.clone(), Value::Chosen(value)))
      })
      .collect();
   Entry {
      name: plugin.name.clone(),
      enabled: plugin.state.requested(),
      settings,
   }
}

/// `value` as setting `control` takes it, `None` for a secret, a control
/// with no value, or a value of the wrong kind.
fn accept(control: &Control, value: &Chosen) -> Option<Chosen> {
   if matches!(control, Control::Secret(_)) {
      return None;
   }
   control.accept(value.clone())
}

/// What setting `control` holds now, in the form [`accept`] returns.
fn current(control: &Control) -> Option<Chosen> {
   match control {
      Control::Switch(on) => Some(Chosen::Switch(*on)),
      Control::Number(number) | Control::Slider { value: number, .. } => {
         Some(Chosen::Number(*number))
      },
      Control::Text(text) | Control::Color(text) => Some(Chosen::Text(text.clone())),
      Control::Select { chosen, .. } => Some(Chosen::Text(chosen.clone())),
      Control::Multi { chosen, .. } => Some(Chosen::List(chosen.clone())),
      Control::Shortcut { keys, .. } => Some(Chosen::Text(keys.clone())),
      Control::Secret(_) | Control::Button | Control::Notice { .. } => None,
   }
}

fn parse(bytes: &[u8]) -> Result<List, ListError> {
   if bytes.len() > MAX_BYTES {
      return Err(ListError::TooLarge);
   }
   let list: List = serde_json::from_slice(bytes).map_err(ListError::Json)?;
   if list.sunbird > VERSION {
      return Err(ListError::Newer(list.sunbird));
   }
   Ok(list)
}

/// What [`import`] did, for its toast.
#[derive(Debug, Default)]
pub struct Imported {
   pub applied:   usize,
   pub installed: Vec<String>,
   /// Not installed here and not in Sunbird's catalog for this build.
   pub missing:   Vec<String>,
   pub failed:    Vec<String>,
   /// Settings this install's plugins don't have, or values they don't take.
   pub skipped:   usize,
}

impl fmt::Display for Imported {
   fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
      let plural = if self.applied == 1 { "" } else { "s" };
      write!(f, "Imported {} plugin{plural}", self.applied)?;
      if !self.installed.is_empty() {
         write!(f, ", installed {}", self.installed.join(", "))?;
      }
      if !self.missing.is_empty() {
         write!(f, ". Not in the catalog: {}", self.missing.join(", "))?;
      }
      if !self.failed.is_empty() {
         write!(f, ". Could not install {}", self.failed.join(", "))?;
      }
      if self.skipped > 0 {
         write!(f, ". Skipped {} settings", self.skipped)?;
      }
      Ok(())
   }
}

/// Applies a plugin list, `None` when the user declined.
///
/// Installs the list's plugins this install lacks from Sunbird's catalog,
/// then sets each plugin's switch and settings as the list has them. Plugins
/// and settings this install can't take are counted and skipped. Asks first,
/// so it blocks.
pub fn import(bytes: &[u8]) -> Result<Option<Imported>, ListError> {
   let list = parse(bytes)?;
   let mut done = Imported::default();
   let have = crate::plugins();
   let mut wanted = Vec::new();
   for entry in &list.plugins {
      if !crate::repos::plugin_name(&entry.name) {
         done.missing.push(entry.name.chars().take(64).collect());
      } else if !have.iter().any(|plugin| plugin.name == entry.name) {
         wanted.push(entry.name.as_str());
      }
   }
   let listed = if wanted.is_empty() {
      Vec::new()
   } else {
      match crate::update::catalog_now() {
         Catalog::Loaded(listed) => listed,
         _ => Vec::new(),
      }
   };
   let mut install = Vec::new();
   for name in wanted {
      match listed.iter().find(|item| item.name == name) {
         Some(item) => install.push(item),
         None => done.missing.push(name.to_owned()),
      }
   }
   if !confirmed(list.plugins.len(), &install) {
      return Ok(None);
   }
   for item in install {
      match crate::update::install_item(item) {
         Ok(_) => done.installed.push(item.name.clone()),
         Err(err) => {
            log::warn!("plugin list: install {}: {err}", item.name);
            done.failed.push(item.name.clone());
         },
      }
   }
   let have = crate::plugins();
   for entry in &list.plugins {
      let Some(plugin) = have.iter().find(|plugin| plugin.name == entry.name) else {
         continue;
      };
      done.applied += 1;
      if plugin.state.supported() && plugin.state.is_on() != entry.enabled {
         crate::set_enabled(&plugin.name, entry.enabled);
      }
      for (key, value) in &entry.settings {
         let setting = plugin.settings.iter().find(|setting| setting.key == *key);
         let accepted = match (setting, value) {
            (Some(setting), Value::Chosen(value)) => accept(&setting.control, value),
            _ => None,
         };
         let (Some(setting), Some(value)) = (setting, accepted) else {
            done.skipped += 1;
            continue;
         };
         if current(&setting.control).as_ref() != Some(&value) {
            crate::set_setting(&plugin.name, key, value);
         }
      }
   }
   crate::refresh_settings();
   Ok(Some(done))
}

/// Whether the user wants a list of `count` plugins applied, which installs
/// `install`. A platform with no dialog goes ahead, as its user just picked
/// the file.
fn confirmed(count: usize, install: &[&crate::update::Listed]) -> bool {
   let mut message =
      format!("Sets the switches and settings of the {count} plugins the list names to match it.");
   if !install.is_empty() {
      let names = install
         .iter()
         .map(|item| item.name.as_str())
         .collect::<Vec<_>>()
         .join(", ");
      message = format!("{message} Installs {names} from Sunbird's catalog.");
   }
   let choices = [
      ChoiceSpec::new("Import", false),
      ChoiceSpec::new("Cancel", false),
   ];
   crate::platform().is_none_or(|platform| {
      !platform
         .choose(Some("Import plugin list?"), Some(&message), &choices)
         .is_ok_and(|picked| picked != Some(0))
   })
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::{
      Choice,
      Header,
      PluginState,
      Setting,
   };

   #[test]
   fn search_ignores_dashes_and_word_order() {
      let desc = Some("Keeps deleted messages and edit history");
      for query in [
         "message logger",
         "messagelogger",
         "Message-Logger",
         "MESSAGE_LOGGER",
         "logger",
         "edit deleted",
         "messagelogger history",
         "  ",
      ] {
         assert!(matches_query("message-logger", desc, query), "{query}");
      }
      assert!(!matches_query("message-logger", desc, "typing"));
      assert!(!matches_query("message-logger", desc, "message-loggers"));
      assert!(!matches_query("message-logger", None, "edit"));
      for query in [
         "no blocked",
         "noblocked",
         "blocked messages",
         "No Blocked Messages",
      ] {
         assert!(matches_query("no_blocked_messages", None, query), "{query}");
      }
   }

   fn setting(key: &str, control: Control) -> Setting {
      Setting {
         key: key.to_owned(),
         title: key.to_owned(),
         description: None,
         control,
         multiline: false,
      }
   }

   fn choices(values: &[&str]) -> Vec<Choice> {
      values
         .iter()
         .map(|value| {
            Choice {
               value: (*value).to_owned(),
               label: (*value).to_owned(),
            }
         })
         .collect()
   }

   #[test]
   fn exports_changed_settings_without_secrets() {
      let plugin = PluginInfo {
         name:        "demo".to_owned(),
         state:       PluginState::Unsupported { requested: true },
         installed:   true,
         header:      Header::default(),
         settings:    vec![
            setting("on", Control::Switch(false)),
            setting("token", Control::Secret(String::new())),
            setting("mode", Control::Select {
               options: choices(&["a", "b"]),
               chosen:  "a".to_owned(),
            }),
            setting("untouched", Control::Number(1.0)),
         ],
         permissions: Vec::new(),
      };
      let saved = BTreeMap::from([
         ("on".to_owned(), Chosen::Switch(true)),
         ("token".to_owned(), Chosen::Text("hunter2".to_owned())),
         ("mode".to_owned(), Chosen::Text("gone".to_owned())),
         ("removed".to_owned(), Chosen::Number(2.0)),
      ]);
      let json = serde_json::to_string(&List {
         sunbird: VERSION,
         plugins: vec![entry(&plugin, Some(&saved))],
      })
      .expect("serializes");
      assert_eq!(
         json,
         r#"{"sunbird":1,"plugins":[{"name":"demo","enabled":true,"settings":{"on":true}}]}"#
      );
   }

   #[test]
   fn reads_lists_and_skips_bad_values() {
      let list = parse(
         br#"{"sunbird":1,"extra":0,"plugins":[{"name":"a","settings":{"x":{"y":1},"n":2,"l":["p","q"]}}]}"#,
      )
      .expect("parses");
      let entry = &list.plugins[0];
      assert!(entry.enabled);
      assert!(matches!(entry.settings["x"], Value::Other(_)));
      assert!(matches!(
         entry.settings["n"],
         Value::Chosen(Chosen::Number(_))
      ));
      let Value::Chosen(picked) = &entry.settings["l"] else {
         panic!("a list is a value");
      };
      let multi = Control::Multi {
         options: choices(&["p"]),
         chosen:  Vec::new(),
      };
      assert_eq!(
         accept(&multi, picked),
         Some(Chosen::List(vec!["p".to_owned()]))
      );
      assert_eq!(
         accept(&Control::Secret(String::new()), &Chosen::Text("t".into())),
         None
      );
      assert_eq!(accept(&Control::Switch(true), &Chosen::Number(1.0)), None);
      assert!(matches!(
         parse(br#"{"sunbird":2,"plugins":[]}"#),
         Err(ListError::Newer(2))
      ));
      assert!(matches!(parse(b"[]"), Err(ListError::Json(_))));
      assert!(matches!(
         parse(&vec![b' '; MAX_BYTES + 1]),
         Err(ListError::TooLarge)
      ));
   }
}
