use plugin_harness::{
   Message,
   scenario,
};

scenario!(mentions_the_author_from_the_message_menu, |app| {
   let row = app.action();
   assert_eq!(row.label(), "Quick Mention");
   let user = app.user();
   let message = Message::new(900).by(user.id());
   assert!(row.shown_on(&message));
   row.press(&message);
   assert_eq!(app.composed(), [format!("<@{}> ", user.id())]);
   assert_eq!(app.toasts(), [""; 0]);
});
