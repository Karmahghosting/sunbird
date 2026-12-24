//! `ui.add-message-fold`: messages plugins fold into one row in the chat.

use wasmtime::component::Resource;

use crate::{
   MessageFold,
   wasm::{
      Guest,
      bindings::sunbird::plugin::ui,
      imports::{
         next_id,
         refusal,
      },
   },
};

/// The longest text a folded row has.
const MAX_TEXT: usize = 256;
/// The most messages one fold holds.
const MAX_MESSAGES: usize = 65_536;

/// Messages a plugin folds, shown again when dropped.
pub struct Fold(u64);

impl Drop for Fold {
   fn drop(&mut self) {
      if let Some(platform) = crate::platform() {
         platform.fold_removed(self.0);
      }
   }
}

impl ui::HostMessageFold for Guest {
   fn update(&mut self, held: Resource<Fold>, mut messages: Vec<u64>) {
      if let Ok(fold) = self.table.get(&held)
         && let Some(platform) = crate::platform()
      {
         messages.truncate(MAX_MESSAGES);
         platform.fold_updated(fold.0, messages);
      }
   }

   fn drop(&mut self, held: Resource<Fold>) -> wasmtime::Result<()> {
      self.table.delete(held)?;
      Ok(())
   }
}

impl Guest {
   pub(crate) fn add_message_fold(
      &mut self,
      one: String,
      other: String,
   ) -> Result<Resource<Fold>, ui::UiError> {
      let platform = crate::platform().ok_or(ui::UiError::NotOnThisPlatform)?;
      if [&one, &other]
         .iter()
         .any(|text| text.is_empty() || text.len() > MAX_TEXT)
      {
         return Err(ui::UiError::Invalid);
      }
      let id = next_id();
      platform
         .fold_added(MessageFold { id, one, other })
         .map_err(refusal)?;
      self.table.push(Fold(id)).map_err(|_| ui::UiError::Failed)
   }
}
