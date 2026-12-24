use phoenix_runtime::{
   ButtonStyle,
   MountSlot,
};
use plugin_harness::scenario;

scenario!(reads_a_server_whose_ping_is_in_a_muted_channel, |app| {
   let quiet = app.server();
   let chatty = app.server();
   chatty.channel().message();
   let pinged = app.server();
   pinged.channel().muted().ping();

   app.button(MountSlot::ServerList).press();

   assert!(!quiet.unread() && !chatty.unread());
   assert_eq!(pinged.mentions(), 0);
   assert_eq!(app.toasts(), ["Marked 2 servers as read"]);
});

scenario!(reads_a_server_unread_in_an_unopened_channel, |app| {
   let fresh = app.server();
   fresh.channel().unopened().message();

   app.button(MountSlot::ServerList).press();

   assert!(!fresh.unread());
   assert_eq!(app.toasts(), ["Marked 1 server as read"]);
});

scenario!(reads_a_server_whose_channel_row_lags, |app| {
   let busy = app.server();
   busy.channel().stale().message();

   app.button(MountSlot::ServerList).press();

   assert!(!busy.unread());
   assert_eq!(app.toasts(), ["Marked 1 server as read"]);
});

scenario!(leaves_unread_dms_alone, |app| {
   let dm = app.dm();
   dm.ping();

   app.button(MountSlot::ServerList).press();

   assert!(dm.unread());
   assert_eq!(app.toasts(), [
      "No unread servers (1 unread DM left untouched)"
   ]);
});

scenario!(skips_a_blacklisted_server_and_counts_it, |app| {
   let kept = app.server();
   kept.channel().message();
   let listed = app.server();
   listed.channel().message();
   app.setting("blacklistedGuildIds")
      .text(&format!(" {}, 12x", listed.id()));

   app.button(MountSlot::ServerList).press();

   assert!(!kept.unread() && listed.unread());
   assert_eq!(app.toasts(), [
      "Marked 1 server as read (1 blacklisted skipped)"
   ]);
});

scenario!(reads_a_muted_server_unless_told_to_skip_it, |app| {
   let muted = app.server().muted();
   muted.channel().message();
   app.setting("includeMuted").switch(false);

   app.button(MountSlot::ServerList).press();
   app.setting("includeMuted").switch(true);
   app.button(MountSlot::ServerList).press();

   assert_eq!(app.toasts(), [
      "No servers marked as read (1 muted)",
      "Marked 1 server as read",
   ]);
});

scenario!(says_so_when_nothing_is_unread, |app| {
   let _channel = app.server().channel();

   app.button(MountSlot::ServerList).press();

   assert_eq!(app.toasts(), ["No unread servers"]);
});

scenario!(drops_the_background_when_told_to, |app| {
   let style = || app.button(MountSlot::ServerList).style();
   assert_eq!(style(), ButtonStyle::Secondary);

   app.setting("textOnly").switch(true);
   assert_eq!(style(), ButtonStyle::Ghost);

   app.setting("textOnly").switch(false);
   assert_eq!(style(), ButtonStyle::Secondary);
});
