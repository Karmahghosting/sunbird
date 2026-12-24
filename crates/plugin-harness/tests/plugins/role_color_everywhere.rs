use phoenix_runtime::{
   RoleColorPlace,
   Tweak,
};
use plugin_harness::{
   Host,
   scenario,
};

scenario!(switches_are_independent_of_message_tint, |app| {
   if !matches!(app.host(), Host::Windows | Host::Linux) {
      assert!(app.tweaks().is_empty());
      return;
   }
   let labels = [
      ("chatMentions", RoleColorPlace::Mentions),
      ("memberList", RoleColorPlace::MemberList),
      ("voiceUsers", RoleColorPlace::VoiceUsers),
      ("reactorsList", RoleColorPlace::Reactors),
      ("pollResults", RoleColorPlace::PollVoters),
   ];
   let mut all = labels.map(|(_, place)| Tweak::RoleColors(place));
   all.sort_by_key(|tweak| format!("{tweak:?}"));
   assert_eq!(app.tweaks(), all);
   app.setting("colorChatMessages").switch(false);
   app.setting("messageSaturation").number(75.0);
   for (key, place) in labels {
      app.setting(key).switch(false);
      let mut expected = all.to_vec();
      expected.retain(|&held| held != Tweak::RoleColors(place));
      assert_eq!(app.tweaks(), expected, "{key}");
      app.setting(key).switch(true);
      assert_eq!(app.tweaks(), all, "{key}");
   }
});
