//! Keep only the feedback type name. Host numbers can change between
//! launches and the bridge must never persist a call.

use phoenix_wire::{
   HostCall,
   Value,
};

use crate::host::{
   self,
   Field,
   Method,
};

/// A `Haptics.perform` type is one short camelCase word, so nothing else is
/// saved or replayed.
fn valid(name: &str) -> bool {
   (1..=40).contains(&name.len()) && name.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

pub fn observe_haptic(head: &[u8], frame: impl FnOnce() -> Vec<u8>) {
   if let Some(target) = host::table().and_then(|table| table.call(Method::HapticsPerform))
      && HostCall::target(head) == Some(target)
      && let Ok(call) = HostCall::decode(&frame())
      && let Some(Value::Str(name)) = host::field(&call.args, Field::Type)
      && valid(name)
   {
      super::send(super::Job::Haptic(name.as_str().into()));
   }
}

/// Only the settings worker reads or writes this preference.
pub(super) struct Haptics {
   last:  Box<str>,
   saved: Option<Box<str>>,
}

impl Haptics {
   pub fn load() -> Self {
      let saved = phoenix_runtime::state()
         .and_then(|state| std::fs::read_to_string(state.home.join("haptic-type")).ok())
         .filter(|name| valid(name))
         .map(String::into_boxed_str);
      Self {
         last: "selection".into(),
         saved,
      }
   }

   pub fn remember(&mut self, kind: &str) {
      self.last = kind.into();
      // Startup effects must not replace a switch press from Settings.
      if self.saved.as_deref() != Some(kind)
         && super::settings().screen.is_some()
         && let Some(state) = phoenix_runtime::state()
      {
         match std::fs::write(state.home.join("haptic-type"), kind) {
            Ok(()) => self.saved = Some(kind.into()),
            Err(err) => log::warn!("settings: could not save haptic type: {err}"),
         }
      }
   }

   pub fn play(&self) {
      if !crate::bridge::haptics_disabled()
         && let Err(err) = host::send(
            Method::HapticsPerform,
            &[(
               Field::Type,
               Value::Str(self.saved.as_deref().unwrap_or(&self.last).to_owned()),
            )],
            Vec::new(),
         )
      {
         log::warn!("settings: haptic feedback unavailable: {err}");
      }
   }
}
