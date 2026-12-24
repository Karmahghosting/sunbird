use phoenix_runtime::Tweak;
use plugin_harness::scenario;

scenario!(scrolls_on_a_middle_click_while_on, |app| {
   assert_eq!(app.tweaks(), [Tweak::MiddleClickAutoscroll]);
   app.turn(false);
   assert_eq!(app.tweaks(), []);
});
