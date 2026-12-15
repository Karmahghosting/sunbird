use std::cell::RefCell;

use sunbird::plugin::{
   log::{
      Level,
      write,
   },
   tweaks::{
      Held,
      take,
   },
};
use sunbird_sdk::Tweak;

thread_local! {
   static HELD: RefCell<Option<Held>> = const { RefCell::new(None) };
}

struct PlainFolderIcons;

#[sunbird_sdk::plugin(
   platform: "desktop",
   grants: [],
   description: "Shows a plain folder icon on collapsed server folders instead of their servers' icons (Desktop)",
   version: "0.1.1",
   author: "bilgi42",
   min_sunbird: "2026.12.13.2208",
   enabled: false,
)]
impl Plugin for PlainFolderIcons {
   async fn init() -> Result<(), String> {
      match take(Tweak::PlainFolderIcons.name()) {
         Ok(held) => HELD.set(Some(held)),
         Err(err) => {
            write(
               Level::Warn,
               &format!("folders keep their server icons here: {}", err.name()),
            )
         },
      }
      Ok(())
   }
}
