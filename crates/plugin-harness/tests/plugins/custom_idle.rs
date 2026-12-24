use phoenix_runtime::Tweak;
use plugin_harness::scenario;

scenario!(waits_half_an_hour_and_never_less_than_discord, |app| {
   assert_eq!(app.tweaks(), [Tweak::IdleTimeout(30)]);

   app.setting("minutes").number(0.0);
   assert_eq!(app.tweaks(), [Tweak::IdleTimeout(0)]);

   app.setting("minutes").number(0.25);
   assert_eq!(app.tweaks(), [Tweak::IdleTimeout(10)]);

   app.setting("minutes").number(4.0);
   assert_eq!(app.tweaks(), [Tweak::IdleTimeout(10)]);

   app.setting("minutes").number(-3.0);
   assert_eq!(app.tweaks(), [Tweak::IdleTimeout(0)]);

   app.setting("minutes").number(90.4);
   assert_eq!(app.tweaks(), [Tweak::IdleTimeout(90)]);
});
