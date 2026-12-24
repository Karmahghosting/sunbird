use phoenix_runtime::{
   SoundSource,
   UiRefusal,
};
use plugin_harness::scenario;

scenario!(holds_only_the_selected_sound, |app| {
   let message = app.setting("message1");
   assert_eq!(app.sound("message1"), None);
   message.pick("off");
   assert_eq!(app.sound("message1"), Some(SoundSource::Silence));
   assert_eq!(app.sound("call_ringing"), None);
   message.pick("default");
   assert_eq!(app.sound("message1"), None);
});

scenario!(imports_and_restores_a_custom_sound, |app| {
   let button = app.setting("message1.file");
   app.setting("message1").pick("custom");
   assert_eq!(app.sound("message1"), None);
   button.press();
   assert_eq!(app.sound("message1"), None);
   app.pick_sound(Ok(true));
   button.press();
   assert_eq!(app.sound("message1"), Some(SoundSource::Imported));
   app.turn(false);
   assert_eq!(app.sound("message1"), None);
   app.turn(true);
   assert_eq!(app.sound("message1"), Some(SoundSource::Imported));
   let plugin = phoenix_runtime::plugins()
      .into_iter()
      .find(|p| p.name == "custom-sounds")
      .unwrap();
   assert!(
      plugin
         .settings
         .iter()
         .any(|setting| setting.key == "message1.file")
   );
   app.pick_sound(Err(UiRefusal::Failed));
   button.press();
   assert!(app.toasts().last().is_some_and(|text| text.contains("MP3")));
   assert_eq!(app.sound("message1"), Some(SoundSource::Imported));
});
