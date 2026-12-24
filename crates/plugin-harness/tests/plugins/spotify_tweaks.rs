use phoenix_runtime::Tweak;
use plugin_harness::scenario;

scenario!(holds_both_tweaks_until_one_is_switched_off, |app| {
   assert_eq!(app.tweaks(), [
      Tweak::SpotifyKeepActivityWhenIdle,
      Tweak::SpotifyKeepPlayingInVoice
   ]);

   app.setting("keepPlayingInVoice").switch(false);

   assert_eq!(app.tweaks(), [Tweak::SpotifyKeepActivityWhenIdle]);
});

scenario!(free_listen_along_is_off_until_switched_on, |app| {
   app.setting("freeListenAlong").switch(true);

   assert_eq!(app.tweaks(), [
      Tweak::SpotifyFreeListenAlong,
      Tweak::SpotifyKeepActivityWhenIdle,
      Tweak::SpotifyKeepPlayingInVoice
   ]);
});
