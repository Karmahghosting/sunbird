use plugin_harness::{
   App,
   Change,
   Keys,
   scenario,
};

const SCREEN: &str = "bind:screen";
const DEVICE: &str = "bind:device";
const GAME: &str = "bind:game";
const STOP: &str = "bind:stop";
const NEXT_SCREEN: &str = "bind:next-screen";
const SWITCH_SOURCE: &str = "bind:switch-source";
const AUDIO: &str = "bind:audio";
const PREVIEW: &str = "bind:preview";

/// Records `keys` as the shortcut of `bind`, and returns them.
fn bind(app: &App, bind: &'static str, keys: Keys) -> Keys {
   app.press_when_recording(&keys);
   app.setting(bind).press();
   keys
}

/// Starts the plugin again with two displays to share, so its settings list
/// them as they do when it starts, then joins a call.
fn in_call(app: &App) -> [String; 2] {
   let screens = [app.screen("Main"), app.screen("Side")];
   app.restart();
   app.change(Change::SignedIn);
   app.join_voice(app.server());
   screens
}

/// Presses `preview` and waits out the stream's restart for its new setting,
/// which ends in a toast either way. The toasts are counted before the press,
/// so a restart done before the wait starts still counts.
fn restart_with(app: &App, preview: &Keys) {
   let toasts = app.toasts().len();
   app.press(preview);
   app.wait_until("the stream's restart", |app| app.toasts().len() > toasts);
}

scenario!(holds_and_shows_a_recorded_shortcut, |app| {
   assert_eq!(app.setting(SCREEN).title(), "Set shortcut");

   let keys = bind(app, SCREEN, Keys::new("f9").ctrl().shift());

   assert_eq!(app.global_shortcuts(), [keys]);
   assert_eq!(app.setting(SCREEN).title(), "Ctrl+Shift+F9");
});

scenario!(clears_a_shortcut_on_backspace, |app| {
   bind(app, SCREEN, Keys::new("f9"));

   bind(app, SCREEN, Keys::new("backspace"));

   assert_eq!(app.global_shortcuts(), []);
   assert_eq!(app.setting(SCREEN).title(), "Set shortcut");
});

scenario!(moves_a_shortcut_to_the_action_it_was_recorded_for, |app| {
   bind(app, SCREEN, Keys::new("f9"));

   let keys = bind(app, STOP, Keys::new("f9"));

   assert_eq!(app.global_shortcuts(), [keys]);
   assert_eq!(app.setting(SCREEN).title(), "Set shortcut");
   assert_eq!(app.setting(STOP).title(), "F9");
   assert_eq!(app.toasts(), [
      "F9 moved from Toggle Stream Screen to Stop Stream"
   ]);
});

scenario!(needs_a_call_to_share, |app| {
   let screen = bind(app, SCREEN, Keys::new("f9"));

   app.press(&screen);

   assert_eq!(app.stream(), None);
   assert_eq!(app.toasts(), ["No active call to start screenshare!"]);
});

scenario!(shares_the_default_display_then_stops, |app| {
   let [_, side] = in_call(app);
   app.setting("display").pick(&side);
   let screen = bind(app, SCREEN, Keys::new("f9"));

   app.press(&screen);
   let stream = app.stream().expect("the plugin shares");
   assert_eq!(stream.source, side);
   assert!(stream.sound);

   app.press(&screen);
   assert_eq!(app.stream(), None);
   assert_eq!(app.toasts(), [
      "Screenshare started!",
      "Screenshare stopped!"
   ]);
});

scenario!(shares_the_default_camera, |app| {
   let _webcam = app.camera("Webcam");
   let capture = app.camera("Capture card");
   in_call(app);
   app.setting("device").pick(&capture);
   let device = bind(app, DEVICE, Keys::new("f10"));

   app.press(&device);

   assert_eq!(app.stream().map(|stream| stream.source), Some(capture));
});

scenario!(shares_the_window_in_front, |app| {
   in_call(app);
   let _ = app.front_window("Launcher");
   let window = app.front_window("Game");
   let game = bind(app, GAME, Keys::new("f11"));

   app.press(&game);

   assert_eq!(app.stream().map(|stream| stream.source), Some(window));
});

scenario!(says_when_there_is_no_game_to_share, |app| {
   in_call(app);
   let game = bind(app, GAME, Keys::new("f11"));

   app.press(&game);

   assert_eq!(app.stream(), None);
   assert_eq!(app.toasts(), [
      "Screenshare failed: No available sources for type game!"
   ]);
});

scenario!(toggles_to_the_next_source_when_set_to, |app| {
   let [main, _] = in_call(app);
   let window = app.front_window("Game");
   app.setting("if-streaming").pick("switch");
   let screen = bind(app, SCREEN, Keys::new("f9"));

   app.press(&screen);
   app.press(&screen);
   assert_eq!(app.stream().map(|stream| stream.source), Some(window));

   let switch = bind(app, SWITCH_SOURCE, Keys::new("f8"));
   app.press(&switch);
   assert_eq!(app.stream().map(|stream| stream.source), Some(main));
   assert_eq!(app.toasts(), [
      "Screenshare started!",
      "Screenshare source switched to game!",
      "Screenshare source switched to screen!"
   ]);
});

scenario!(goes_round_the_displays, |app| {
   let [main, side] = in_call(app);
   let screen = bind(app, SCREEN, Keys::new("f9"));
   let next = bind(app, NEXT_SCREEN, Keys::new("f7"));

   app.press(&screen);
   app.press(&next);
   assert_eq!(app.stream().map(|stream| stream.source), Some(side));

   app.press(&next);
   assert_eq!(app.stream().map(|stream| stream.source), Some(main));
});

scenario!(stops_a_stream_started_from_discords_picker, |app| {
   in_call(app);
   app.share_from_picker(0);
   let stop = bind(app, STOP, Keys::new("f12"));

   app.press(&stop);

   assert_eq!(app.stream(), None);
   assert_eq!(app.toasts(), ["Screenshare stopped!"]);
});

scenario!(turns_sound_off_on_the_running_stream, |app| {
   let [main, _] = in_call(app);
   let screen = bind(app, SCREEN, Keys::new("f9"));
   let audio = bind(app, AUDIO, Keys::new("f6"));
   app.press(&screen);

   app.press(&audio);

   let stream = app.stream().expect("the stream goes on");
   assert_eq!(stream.source, main);
   assert!(!stream.sound);
   assert!(app.setting("audio").description().ends_with("Off"));
   assert_eq!(
      app.toasts().last().map(String::as_str),
      Some("Stream Audio sharing disabled!")
   );
});

scenario!(restarts_the_stream_to_hide_its_preview, |app| {
   in_call(app);
   let screen = bind(app, SCREEN, Keys::new("f9"));
   let preview = bind(app, PREVIEW, Keys::new("f5"));
   app.press(&screen);
   assert!(app.stream().is_some_and(|stream| stream.preview));

   // It waits for Discord to drop the old stream, then checks the new one.
   restart_with(app, &preview);

   assert!(app.previews_off());
   assert!(app.stream().is_some_and(|stream| !stream.preview));
   assert_eq!(
      app.toasts().last().map(String::as_str),
      Some("Stream Preview disabled!")
   );
});

scenario!(keeps_the_last_shortcut_when_escape_cancels, |app| {
   let keys = bind(app, SCREEN, Keys::new("f9"));

   bind(app, SCREEN, Keys::new("escape"));

   assert_eq!(app.global_shortcuts(), [keys]);
   assert_eq!(app.setting(SCREEN).title(), "F9");
});

scenario!(never_shares_another_camera_for_an_unplugged_one, |app| {
   let _webcam = app.camera("Webcam");
   let capture = app.camera("Capture card");
   in_call(app);
   app.setting("device").pick(&capture);
   app.unplug_camera(&capture);
   // The settings it starts with list no option for the capture card, and it
   // learns of the call from the next voice change.
   app.restart();
   app.join_voice(app.server());
   let device = bind(app, DEVICE, Keys::new("f10"));

   app.press(&device);

   assert_eq!(app.stream(), None);
   assert_eq!(app.toasts(), [
      "Screenshare failed: The chosen camera isn't connected"
   ]);
});

scenario!(goes_from_a_camera_to_the_only_display, |app| {
   let main = app.screen("Main");
   let webcam = app.camera("Webcam");
   app.restart();
   app.join_voice(app.server());
   let device = bind(app, DEVICE, Keys::new("f10"));
   let next = bind(app, NEXT_SCREEN, Keys::new("f7"));
   app.press(&device);
   assert_eq!(app.stream().map(|stream| stream.source), Some(webcam));

   app.press(&next);

   assert_eq!(app.stream().map(|stream| stream.source), Some(main));
   assert_eq!(
      app.toasts().last().map(String::as_str),
      Some("Screenshare switched to Display 1!")
   );
});

scenario!(keeps_the_source_discord_switched_to, |app| {
   let [_, side] = in_call(app);
   let screen = bind(app, SCREEN, Keys::new("f9"));
   let audio = bind(app, AUDIO, Keys::new("f6"));
   app.press(&screen);
   // Change Stream in Discord's own picker.
   app.share_from_picker(1);

   app.press(&audio);

   let stream = app.stream().expect("the stream goes on");
   assert_eq!(stream.source, side);
   assert!(!stream.sound);
});

scenario!(turns_sound_off_on_a_stream_from_discords_picker, |app| {
   let [main, _] = in_call(app);
   app.share_from_picker(0);
   let audio = bind(app, AUDIO, Keys::new("f6"));

   app.press(&audio);

   let stream = app.stream().expect("the stream goes on");
   assert_eq!(stream.source, main);
   assert!(!stream.sound);
});

scenario!(turns_off_the_sound_a_picker_stream_has, |app| {
   in_call(app);
   let audio = bind(app, AUDIO, Keys::new("f6"));
   app.press(&audio);
   app.share_from_picker(0);

   app.press(&audio);

   assert!(!app.stream().expect("the stream goes on").sound);
});

scenario!(restarts_a_picker_stream_to_hide_its_preview, |app| {
   let [_, side] = in_call(app);
   app.share_from_picker(1);
   let preview = bind(app, PREVIEW, Keys::new("f5"));

   restart_with(app, &preview);

   let stream = app.stream().expect("the stream starts again");
   assert_eq!(stream.source, side);
   assert!(!stream.preview);
   assert_eq!(
      app.toasts().last().map(String::as_str),
      Some("Stream Preview disabled!")
   );
});

scenario!(keeps_the_sound_of_a_stream_it_restarts, |app| {
   in_call(app);
   // Share Audio off, then a stream with sound from Discord's picker.
   app.setting("audio").press();
   app.share_from_picker(0);
   let preview = bind(app, PREVIEW, Keys::new("f5"));

   restart_with(app, &preview);

   let stream = app.stream().expect("the stream starts again");
   assert!(stream.sound);
   assert!(!stream.preview);
});

scenario!(leaves_a_stream_it_cant_start_again, |app| {
   in_call(app);
   app.miss_share_start();
   app.share_from_picker(0);
   let preview = bind(app, PREVIEW, Keys::new("f5"));

   app.press(&preview);

   assert!(app.previews_off());
   assert!(app.stream().is_some_and(|stream| stream.preview));
   assert_eq!(
      app.toasts().last().map(String::as_str),
      Some("Stream Preview disabled! It applies when the screenshare starts again")
   );
});

scenario!(goes_to_the_display_after_the_one_discord_shares, |app| {
   let [main, side] = in_call(app);
   let screen = bind(app, SCREEN, Keys::new("f9"));
   let next = bind(app, NEXT_SCREEN, Keys::new("f7"));
   app.press(&screen);
   // Change Stream in Discord's own picker.
   app.share_from_picker(1);

   app.press(&next);

   assert_eq!(app.stream().map(|stream| stream.source), Some(main));
   app.share_from_picker(0);
   app.press(&next);
   assert_eq!(app.stream().map(|stream| stream.source), Some(side));
});

scenario!(wont_switch_a_stream_it_cant_see, |app| {
   in_call(app);
   app.miss_share_start();
   app.share_from_picker(0);
   let next = bind(app, NEXT_SCREEN, Keys::new("f7"));
   let shared = app.stream();

   app.press(&next);

   assert_eq!(app.toasts(), [
      "Discord didn't say what the stream shares, so it wasn't switched"
   ]);
   assert_eq!(app.stream(), shared);
});

scenario!(starts_no_stream_to_change_sound, |app| {
   in_call(app);
   let audio = bind(app, AUDIO, Keys::new("f6"));

   app.press(&audio);

   assert_eq!(app.stream(), None);
   assert_eq!(app.toasts(), ["Stream Audio sharing disabled!"]);
});

scenario!(never_substitutes_another_display, |app| {
   let [main, side] = in_call(app);
   app.setting("display").pick(&main);
   let screen = bind(app, SCREEN, Keys::new("f9"));
   app.unplug_screen(&main);
   app.restart();
   app.join_voice(app.server());
   app.press(&screen);
   assert_eq!(app.stream(), None);
   assert_eq!(app.toasts(), [
      "Screenshare failed: The chosen display isn't connected"
   ]);
   app.setting("display").pick(&side);
   app.press(&screen);
   assert_eq!(app.stream().unwrap().source, side);
});

scenario!(changes_preview_from_settings_without_toasts, |app| {
   app.setting("toasts").switch(false);
   app.setting("preview").press();
   assert!(app.previews_off());
   assert!(app.toasts().is_empty());
});

scenario!(stop_cancels_a_preview_restart, |app| {
   in_call(app);
   let preview = bind(app, PREVIEW, Keys::new("f8"));
   let stop = bind(app, STOP, Keys::new("f9"));
   app.share_from_picker(0);
   app.press(&preview);
   app.wait_until("preview stops the stream", |app| app.stream().is_none());
   app.press(&stop);
   app.wait_until("restart cancelled", |app| {
      app.toasts()
         .iter()
         .any(|text| text.contains("wasn't restarted"))
   });
   assert!(app.stream().is_none());
});
