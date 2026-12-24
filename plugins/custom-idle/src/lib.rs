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

/// Discord goes idle after this many minutes on its own, and the timeout can
/// only put that off.
const DISCORD_MINUTES: u16 = 10;

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "minutes",
      title = "Minutes before idle",
      description = "How long without input before Discord sets you idle, from 10 minutes up. 0 \
                     never sets you idle",
      default = 30.0
   )]
   minutes: f64,
}

thread_local! {
   static HELD: RefCell<Option<Held>> = const { RefCell::new(None) };
}

fn apply(minutes: f64) -> Result<(), String> {
   // A small positive fraction must not round to "never".
   #[expect(
      clippy::cast_possible_truncation,
      clippy::cast_sign_loss,
      reason = "positive minutes are clamped to the supported u16 range"
   )]
   let minutes = if minutes <= 0.0 {
      0
   } else {
      minutes
         .round()
         .clamp(f64::from(DISCORD_MINUTES), f64::from(u16::MAX)) as u16
   };
   let held = take(&sunbird_sdk::idle_timeout(minutes)).map_err(|err| err.name())?;
   HELD.set(Some(held));
   Ok(())
}

struct CustomIdle;

#[sunbird_sdk::plugin(
   platform: "windows",
   settings: Options,
   grants: [],
   description: "Sets how long Discord waits without input before setting you idle, or never (Windows)",
   version: "0.1.0",
   author: "sodaqs",
)]
impl Plugin for CustomIdle {
   async fn init() -> Result<(), String> {
      apply(Options::load().minutes)
   }

   async fn setting_changed(_key: OptionsKey, options: Options) {
      if let Err(err) = apply(options.minutes) {
         write(Level::Warn, &format!("custom idle: {err}"));
      }
   }
}
