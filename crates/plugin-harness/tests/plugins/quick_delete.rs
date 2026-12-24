use phoenix_runtime::Tweak;
use plugin_harness::{
   Api,
   HeldKeys,
   Host,
   Message,
   scenario,
};

const DELETE: Api = Api::DeleteMessage {
   channel: 500,
   message: 900,
};

scenario!(discords_own_delete_stops_asking, |app| {
   assert_eq!(app.tweaks(), [Tweak::NoDeleteConfirm]);
   app.setting("menuAction").switch(false);
   assert_eq!(app.tweaks(), []);
});

const BACKSPACE: HeldKeys = HeldKeys {
   backspace: true,
   shift:     false,
   ctrl:      false,
   alt:       false,
};

scenario!(backspace_click_deletes_my_own_message, |app| {
   if !matches!(app.host(), Host::Linux | Host::Windows) {
      return;
   }
   app.reply(DELETE, 204);
   let mine = Message::new(900).in_channel(500).by(app.me());
   assert!(!app.click(&mine, HeldKeys::default()));
   assert!(!app.click(&Message::new(901).in_channel(500), BACKSPACE));
   // A removed decoration can remain on screen until the next redraw.
   assert!(!app.click_on(&mine, BACKSPACE, Some(u64::MAX)));
   assert!(app.requests().is_empty());
   assert!(app.click(&mine, BACKSPACE));
   assert_eq!(app.requests(), [DELETE]);
});

scenario!(says_when_discord_refuses, |app| {
   if !matches!(app.host(), Host::Linux | Host::Windows) {
      return;
   }
   app.reply(DELETE, 403);
   assert!(app.click(&Message::new(900).in_channel(500).by(app.me()), BACKSPACE));
   assert_eq!(app.toasts(), ["Delete failed: Discord returned HTTP 403"]);
});
