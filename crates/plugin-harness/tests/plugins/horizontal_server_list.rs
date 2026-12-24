use phoenix_runtime::{
   RowAlign,
   RowLook,
   Tweak,
};
use plugin_harness::scenario;

scenario!(row_follows_the_settings, |app| {
   let mut look = RowLook::default();
   assert_eq!(app.tweaks(), [Tweak::HorizontalServers(look)]);

   app.setting("position").pick("bottom");
   look.bottom = true;
   assert_eq!(app.tweaks(), [Tweak::HorizontalServers(look)]);

   app.setting("alignment").pick("center");
   look.align = RowAlign::Center;
   assert_eq!(app.tweaks(), [Tweak::HorizontalServers(look)]);

   app.setting("reverse").switch(true);
   look.reverse = true;
   assert_eq!(app.tweaks(), [Tweak::HorizontalServers(look)]);

   app.setting("alignment").pick("end");
   look.align = RowAlign::End;
   assert_eq!(app.tweaks(), [Tweak::HorizontalServers(look)]);

   app.setting("position").pick("top");
   app.setting("alignment").pick("start");
   app.setting("reverse").switch(false);
   assert_eq!(app.tweaks(), [Tweak::HorizontalServers(RowLook::default())]);
});
