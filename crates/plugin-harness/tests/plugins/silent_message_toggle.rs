use plugin_harness::{
   Draft,
   scenario,
};

scenario!(sends_a_prefixed_message_silently, |app| {
   let sent = app
      .post(Draft::new("!s hello"))
      .expect("the message is sent");

   assert!(sent.silent());
   assert_eq!(sent.content(), "hello");
});

scenario!(notifies_for_the_message_after_a_silent_one, |app| {
   let _silent = app.post(Draft::new("!s hello"));

   let sent = app.post(Draft::new("hello")).expect("the message is sent");

   assert!(!sent.silent());
});

scenario!(silences_everything_when_set_to, |app| {
   app.setting("always").switch(true);

   let sent = app.post(Draft::new("hello")).expect("the message is sent");

   assert!(sent.silent());
});

scenario!(preview_does_not_consume_a_pending_silent_send, |app| {
   assert_eq!(app.send("!s first").as_deref(), Some("first"));
   assert_eq!(app.rehearse("plain").as_deref(), Some("plain"));
   assert!(app.post(Draft::new("first")).unwrap().silent());
   assert_eq!(app.rehearse("!s second").as_deref(), Some("second"));
   assert!(!app.post(Draft::new("ordinary")).unwrap().silent());
});
