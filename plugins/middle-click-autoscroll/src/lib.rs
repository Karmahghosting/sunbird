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

struct MiddleClickAutoscroll;

#[sunbird_sdk::plugin(
   platform: "desktop",
   grants: [],
   description: "Middle click to autoscroll: the list under the click scrolls toward the pointer \
                 until the next click, or until you let go after dragging (Desktop)",
   version: "0.1.0",
   author: "bilgi42",
)]
impl Plugin for MiddleClickAutoscroll {
   async fn init() -> Result<(), String> {
      match take(Tweak::MiddleClickAutoscroll.name()) {
         Ok(held) => HELD.set(Some(held)),
         Err(err) => {
            write(
               Level::Warn,
               &format!(
                  "middle click cannot autoscroll on this build: {}",
                  err.name()
               ),
            )
         },
      }
      Ok(())
   }
}
