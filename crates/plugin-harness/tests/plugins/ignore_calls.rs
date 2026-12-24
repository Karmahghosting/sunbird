use plugin_harness::{
   Change,
   Host,
   scenario,
};

scenario!(remembers_an_ignored_dm_after_a_restart, |app| {
   let dm = app.dm().open();
   drop(app.command("ignorecalls", ""));

   app.restart();
   drop(app.command("ignorecalls", "list"));

   assert_eq!(app.toasts(), [
      "Added this DM to the ignore list, so its calls won't ring".to_owned(),
      format!("Ignoring calls from {}", dm.id()),
   ]);
});

scenario!(ignores_no_server_channel, |app| {
   let _channel = app.server().channel().open();
   drop(app.command("ignorecalls", ""));
   drop(app.command("ignorecalls", "list"));

   assert_eq!(app.toasts(), [
      "Open a DM or group DM to ignore its calls",
      "No calls are ignored from here yet",
   ]);
});

scenario!(declares_what_the_command_takes, |app| {
   let _dm = app.dm().open();
   drop(app.command("ignorecalls", "lst"));
   drop(app.command("ignorecalls", "list"));

   assert_eq!(app.toasts(), [
      "/ignorecalls: action takes one of list, clear",
      "No calls are ignored from here yet",
   ]);
});

scenario!(lists_who_is_ignored_by_name, |app| {
   let (shown, plain) = (app.user(), app.user());
   shown.display_name("Ana");
   let dm = app.dm_with(shown).open();
   drop(app.command("ignorecalls", ""));
   let group = app.group_dm(&[shown, plain]).open();
   drop(app.command("ignorecalls", ""));
   drop(app.command("ignorecalls", "list"));

   assert_eq!(app.toasts()[2..], [format!(
      "Ignoring calls from Ana ({}), Ana & {} ({})",
      dm.id(),
      plain.username(),
      group.id()
   )]);
});

scenario!(clears_the_list_and_says_how_many, |app| {
   let _dm = app.dm().open();
   drop(app.command("ignorecalls", ""));
   drop(app.command("ignorecalls", "clear"));
   drop(app.command("ignorecalls", "list"));

   assert_eq!(app.toasts()[1..], [
      "Cleared the ignore list, 1 removed",
      "No calls are ignored from here yet",
   ]);
});

scenario!(takes_a_dm_off_the_list_when_run_again, |app| {
   let _dm = app.dm().open();
   drop(app.command("ignorecalls", ""));
   drop(app.command("ignorecalls", ""));
   drop(app.command("ignorecalls", "list"));

   assert_eq!(app.toasts()[1..], [
      "Took this DM off the ignore list",
      "No calls are ignored from here yet",
   ]);
});

scenario!(silences_a_call_in_an_ignored_dm_and_says_so_once, |app| {
   app.change(Change::SignedIn);
   let dm = app.dm().open();
   drop(app.command("ignorecalls", ""));

   assert!(!app.called(dm, app.user()));
   assert!(!app.rung_again(dm));

   assert_eq!(app.toasts()[1..], ["Silenced an incoming call"]);
});

scenario!(lets_a_call_ring_from_a_dm_not_on_the_list, |app| {
   app.change(Change::SignedIn);
   let _ignored = app.dm().open();
   drop(app.command("ignorecalls", ""));
   let other = app.dm();

   assert!(app.called(other, app.user()));
   assert!(app.rung_again(other));

   assert_eq!(app.toasts().len(), 1);
});

scenario!(silences_a_later_ring_from_a_listed_caller, |app| {
   app.change(Change::SignedIn);
   let (dm, caller) = (app.dm(), app.user());
   app.setting("ids").text(&caller.id().to_string());

   assert!(!app.called(dm, caller));
   assert!(!app.rung_again(dm));
});

scenario!(silences_every_call_quietly_with_the_notice_off, |app| {
   app.change(Change::SignedIn);
   app.setting("all").switch(true);
   app.setting("notice").switch(false);

   assert!(!app.called(app.dm(), app.user()));

   assert_eq!(app.toasts(), [""; 0]);
});

scenario!(ignores_and_forgives_a_person_from_their_menu, |app| {
   if matches!(app.host(), Host::Android | Host::Ios) {
      return;
   }
   app.change(Change::SignedIn);
   let (dm, caller) = (app.dm(), app.user());
   let rows = app.user_actions();
   let [ignore, stop] = rows.as_slice() else {
      panic!("{} rows on the menu", rows.len());
   };
   assert_eq!(ignore.label(), "Ignore Calls");
   assert_eq!(stop.label(), "Stop Ignoring Calls");
   assert!(ignore.shown_on(caller) && !stop.shown_on(caller));

   ignore.press(caller);
   assert!(!ignore.shown_on(caller) && stop.shown_on(caller));
   assert!(!app.called(dm, caller));

   stop.press(caller);
   assert!(app.rung_again(dm));

   assert_eq!(app.toasts(), [
      "Added them to the ignore list, so their calls won't ring",
      "Silenced an incoming call",
      "Took them off the ignore list",
   ]);
});
