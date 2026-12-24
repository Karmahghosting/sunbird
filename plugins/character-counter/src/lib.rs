//! Shows the message box's character count as used/limit all the time, not
//! only near the limit.

use std::cell::RefCell;

use sunbird::plugin::ui::{
   Decorator,
   Piece,
   Rendered,
   decorate,
};
use sunbird_sdk::Decoration;

#[derive(Clone, Copy, sunbird_sdk::Tag)]
enum Hook {
   Count,
}

thread_local! {
   static COUNT: RefCell<Option<Decorator>> = const { RefCell::new(None) };
}

struct CharacterCounter;

#[sunbird_sdk::plugin(
   platform: ["windows-x86_64", "linux-x86_64", "macos-x86_64"],
   grants: [],
   description: "Always shows the message box's character count as used/limit (Desktop)",
   version: "0.1.0",
   author: "ganondorofu",
   tags: Hook,
)]
impl Plugin for CharacterCounter {
   async fn init() -> Result<(), String> {
      let decorator = decorate(Hook::Count.into(), Decoration::ComposerCount.name(), 0)?;
      COUNT.set(Some(decorator));
      Ok(())
   }

   fn render(_tag: Hook, id: u64) -> Option<Rendered> {
      let (limit, used) = (id >> 32, id & u64::from(u32::MAX));
      Some(Rendered {
         pieces: vec![Piece {
            text:  format!("{used}/{limit}"),
            color: None,
            icons: Vec::new(),
         }],
         tint:   None,
      })
   }
}
