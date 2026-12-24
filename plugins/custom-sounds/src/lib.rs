use std::{
   cell::RefCell,
   collections::BTreeMap,
};

use sunbird::plugin::{
   log::{
      Level,
      write,
   },
   settings::{
      Choice,
      Kind,
      Select,
      Spec,
      Value,
      define,
      get,
   },
   sounds::{
      import_file,
      names,
      silence,
      use_imported,
   },
   tweaks::Held,
   ui::{
      UiError,
      toast,
   },
};

/// The press key of a sound's file button, after the sound's name.
const FILE: &str = ".file";
const FORMATS: &str = "MP3, Ogg Vorbis, FLAC or WAV up to 4 MiB";

thread_local! {
   static NAMES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
   static HELD: RefCell<BTreeMap<String, Held>> = const { RefCell::new(BTreeMap::new()) };
}

/// `call_ringing_beat` as `Call ringing beat`.
fn title(name: &str) -> String {
   let words = name.replace('_', " ");
   let mut chars = words.chars();
   chars.next().map_or_else(String::new, |first| {
      first.to_uppercase().chain(chars).collect()
   })
}

fn mode(name: &str) -> String {
   match get(name) {
      Value::Text(mode) => mode,
      _ => "default".to_owned(),
   }
}

/// One choice per sound, and a file button under each sound set to Custom.
fn define_page(show_files: bool) {
   let choice = |value: &str, label: &str| {
      Choice {
         value: value.to_owned(),
         label: label.to_owned(),
      }
   };
   let options = vec![
      choice("default", "Default"),
      choice("off", "Off"),
      choice("custom", "Custom"),
   ];
   let specs = NAMES.with_borrow(|names| {
      let mut specs = Vec::new();
      for name in names {
         specs.push(Spec {
            key:         name.clone(),
            title:       title(name),
            description: None,
            kind:        Kind::Select(Select {
               options: options.clone(),
               default: "default".to_owned(),
            }),
         });
         if show_files && mode(name) == "custom" {
            specs.push(Spec {
               key:         format!("{name}{FILE}"),
               title:       "Choose file".to_owned(),
               description: Some(format!("{FORMATS} for {}.", title(name))),
               kind:        Kind::Button(None),
            });
         }
      }
      specs
   });
   define(&specs);
}

fn apply(name: &str, prompt_for_file: bool) -> bool {
   let mode = mode(name);
   let result = match mode.as_str() {
      "off" => silence(name),
      "custom" => use_imported(name),
      _ => {
         HELD.with_borrow_mut(|held| held.remove(name));
         return false;
      },
   };
   match result {
      Ok(held) => {
         HELD.with_borrow_mut(|holds| holds.insert(name.to_owned(), held));
         true
      },
      Err(UiError::Failed) if mode == "custom" => {
         HELD.with_borrow_mut(|held| held.remove(name));
         if prompt_for_file {
            toast(&format!("Choose a file for {}", title(name)));
         }
         false
      },
      Err(err) => {
         write(Level::Warn, &format!("{name}: {}", err.name()));
         false
      },
   }
}

struct CustomSounds;

#[sunbird_sdk::plugin(
   platform: "desktop",
   grants: [],
   description: "Silences or replaces individual Discord sounds. Restart Discord to change a sound that already played (Desktop)",
   version: "0.1.0",
   min_sunbird: "2026.12.20.1823",
   author: "Bilgi, based on Equicord's CustomSounds by ScattrdBlade and TheKodeToad",
)]
impl Plugin for CustomSounds {
   async fn init() -> Result<(), String> {
      let found = match names() {
         Ok(names) => names,
         Err(UiError::NotFoundInThisBuild) => {
            write(Level::Info, "This Discord build has no replaceable sounds.");
            return Ok(());
         },
         Err(err) => return Err(format!("sounds: {}", err.name())),
      };
      NAMES.set(found.clone());
      // The host only returns saved values for settings already defined.
      define_page(false);
      if found.iter().any(|name| mode(name) == "custom") {
         define_page(true);
      }
      for name in &found {
         apply(name, false);
      }
      Ok(())
   }

   async fn setting_changed(key: String, _value: Value) {
      if NAMES.with_borrow(|names| names.contains(&key)) {
         apply(&key, true);
         define_page(true);
      }
   }

   async fn setting_pressed(key: String) {
      let Some(name) = key.strip_suffix(FILE) else {
         return;
      };
      if mode(name) != "custom" {
         return;
      }
      match import_file(name.to_owned()).await {
         Ok(true) if mode(name) == "custom" && apply(name, true) => {
            toast(&format!(
               "{} replaced. If it already played, restart Discord to hear it.",
               title(name)
            ));
         },
         Ok(_) => {},
         Err(_) => toast(&format!("Choose a sound: {FORMATS}")),
      }
   }
}
