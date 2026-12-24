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
use sunbird_sdk::RowAlign;

#[derive(Clone, Copy, sunbird_sdk::Choice)]
enum Position {
   #[choice(value = "top", label = "Top")]
   Top,
   #[choice(value = "bottom", label = "Bottom")]
   Bottom,
}

#[derive(Clone, Copy, sunbird_sdk::Choice)]
enum Alignment {
   #[choice(value = "start", label = "Start")]
   Start,
   #[choice(value = "center", label = "Center")]
   Center,
   #[choice(value = "end", label = "End")]
   End,
}

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "position",
      title = "Position",
      description = "Which edge of the window the servers run along",
      default = Position::Top
   )]
   position:  Position,
   #[setting(
      key = "alignment",
      title = "Alignment",
      description = "Where the servers sit when they do not fill the row",
      default = Alignment::Start
   )]
   alignment: Alignment,
   #[setting(
      key = "reverse",
      title = "Reverse order",
      description = "Starts with Home at the right",
      default = false
   )]
   reverse:   bool,
}

thread_local! {
   static HELD: RefCell<Option<Held>> = const { RefCell::new(None) };
}

/// Takes the row as `options` say. The hold before stays when that fails.
fn apply(options: &Options) -> Result<(), String> {
   let align = match options.alignment {
      Alignment::Start => RowAlign::Start,
      Alignment::Center => RowAlign::Center,
      Alignment::End => RowAlign::End,
   };
   let bottom = matches!(options.position, Position::Bottom);
   let row = sunbird_sdk::horizontal_servers(bottom, align, options.reverse);
   let held = take(&row).map_err(|err| format!("server row: {}", err.name()))?;
   // The old hold drops after the new one is taken, so the list does not move
   // back to the side in between.
   drop(HELD.replace(Some(held)));
   Ok(())
}

struct HorizontalServerList;

#[sunbird_sdk::plugin(
   platform: "desktop",
   settings: Options,
   grants: [],
   description: "Shows the server list in a row across the top or bottom of the window",
   version: "0.1.0",
   author: "Cindercord",
   enabled: false,
)]
impl Plugin for HorizontalServerList {
   async fn init() -> Result<(), String> {
      apply(&Options::load())
   }

   async fn setting_changed(_key: OptionsKey, options: Options) {
      if let Err(err) = apply(&options) {
         write(Level::Warn, &err);
      }
   }
}
