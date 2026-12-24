use std::cell::RefCell;

use sunbird::plugin::{
   appearance::{
      Look,
      LookError,
      TimestampFormats,
      set_timestamps,
   },
   log::{
      Level,
      write,
   },
   ui::toast,
};

/// Discord's English look with seconds. Each takes `YYYY` `YY` `MMMM` `MMM`
/// `MM` `M` `DD` `D` `dddd` `ddd` `HH` `H` `hh` `h` `mm` `m` `ss` `s` `A` `a`,
/// with `[text]` kept as written.
#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "same_day",
      title = "Today",
      description = "Over messages sent today, like h:mm:ss A or HH:mm:ss. Empty keeps Discord's",
      default = "h:mm:ss A"
   )]
   same_day: String,
   #[setting(
      key = "last_day",
      title = "Yesterday",
      description = "Over messages sent yesterday. Text in [brackets] stays as written",
      default = "[Yesterday at] h:mm:ss A"
   )]
   last_day: String,
   #[setting(
      key = "older",
      title = "Older",
      description = "Over messages from any other day",
      default = "M/D/YY, h:mm:ss A"
   )]
   older:    String,
   #[setting(
      key = "tooltip",
      title = "Tooltip",
      description = "The full date on hovering a message's time",
      default = "dddd, MMMM D, YYYY [at] h:mm:ss A"
   )]
   tooltip:  String,
}

thread_local! {
   static SHOWN: RefCell<Option<Look>> = const { RefCell::new(None) };
}

fn format(text: &str) -> Option<String> {
   (!text.trim().is_empty()).then(|| text.to_owned())
}

/// Shows `options`, then drops the look they replace, so Discord's text never
/// comes back in between.
fn apply(options: &Options) {
   let formats = TimestampFormats {
      same_day: format(&options.same_day),
      last_day: format(&options.last_day),
      older:    format(&options.older),
      tooltip:  format(&options.tooltip),
   };
   match set_timestamps(&formats) {
      Ok(look) => SHOWN.set(Some(look)),
      Err(LookError::NotOnThisPlatform) => SHOWN.set(None),
      Err(LookError::Failed(why)) => {
         SHOWN.set(None);
         write(Level::Warn, &why);
         toast(&why);
      },
   }
}

struct CustomTimestamps;

#[sunbird_sdk::plugin(
   platform: "desktop",
   settings: Options,
   grants: [],
   description: "Writes message times your own way, with seconds, on messages drawn after a change (Desktop)",
   version: "0.1.0",
   author: "Bilgi, based on Equicord's CustomTimestamps by rini, nvhhr, Suffocate and Obsidian",
)]
impl Plugin for CustomTimestamps {
   async fn init() -> Result<(), String> {
      apply(&Options::load());
      Ok(())
   }

   async fn setting_changed(_key: OptionsKey, options: Options) {
      apply(&options);
   }
}
