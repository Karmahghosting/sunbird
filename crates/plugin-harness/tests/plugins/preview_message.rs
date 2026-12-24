use phoenix_runtime::MountSlot;
use plugin_harness::scenario;

scenario!(shows_what_the_message_box_holds, |app| {
   let _channel = app.dm().open();
   app.type_message("**bold** and <@42>");
   app.button(MountSlot::ComposerActions).press();

   assert_eq!(app.toasts(), [""; 0]);
   let preview = app.added().expect("the preview is in the chat");
   assert_eq!(preview.content(), "**bold** and <@42>");
   app.type_message("second draft");
   app.button(MountSlot::ComposerActions).press();
   assert_eq!(app.added().unwrap().content(), "second draft");
   assert!(app.composed().is_empty());
   assert!(app.requests().is_empty());
});

scenario!(adds_nothing_while_the_message_box_is_empty, |app| {
   let _channel = app.dm().open();
   app.type_message("  \n");
   app.button(MountSlot::ComposerActions).press();

   assert_eq!(app.toasts(), ["Nothing to preview yet"]);
   assert!(app.added().is_none());
});

scenario!(says_so_without_a_message_box, |app| {
   app.type_message("left in a channel now closed");
   app.button(MountSlot::ComposerActions).press();

   assert_eq!(app.toasts(), ["No message box to preview"]);
   assert!(app.added().is_none());
});

scenario!(avoids_an_ambiguous_account, |app| {
   let _channel = app.dm().open();
   app.accounts(42, true);
   app.type_message("private draft");
   app.button(MountSlot::ComposerActions).press();
   assert!(app.added().is_none());
   assert_eq!(app.toasts(), ["Could not preview here"]);
});
