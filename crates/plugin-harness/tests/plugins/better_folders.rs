use phoenix_runtime::{
   FolderAct,
   Tweak,
};
use plugin_harness::{
   Change,
   scenario,
};

scenario!(keeps_the_folder_switches_as_pictures_change, |app| {
   assert_eq!(app.tweaks(), [Tweak::FolderColumn]);
   app.setting("plainFolderIcons").switch(true);
   app.folders(&[42, 43]);
   app.change(Change::Settings);

   let link = app.setting("folder-42");
   let url = "https://example.org/icon.png";
   link.text(url);
   assert_eq!(app.folder_icon(42).as_deref(), Some(url));
   assert_eq!(app.folder_icon(43), None);
   assert_eq!(app.tweaks(), [Tweak::FolderColumn, Tweak::PlainFolderIcons]);

   link.text("");
   assert_eq!(app.folder_icon(42), None);
   assert_eq!(app.tweaks(), [Tweak::FolderColumn, Tweak::PlainFolderIcons]);

   link.text(url);
   app.folders(&[43]);
   app.change(Change::Settings);
   assert_eq!(app.folder_icon(42), None);
   app.folders(&[42]);
   app.change(Change::Presences);
   assert_eq!(app.folder_icon(42).as_deref(), Some(url));

   app.setting("plainFolderIcons").switch(false);
   app.setting("forceOpen").switch(true);
   assert_eq!(app.tweaks(), [
      Tweak::FolderColumn,
      Tweak::Folders(FolderAct::ForceOpen)
   ]);
   assert_eq!(app.folder_icon(42).as_deref(), Some(url));
});

scenario!(switches_folder_behaviors_independently, |app| {
   assert_eq!(app.tweaks(), [Tweak::FolderColumn]);
   app.setting("sidebar").switch(false);
   assert!(app.tweaks().is_empty());

   for (name, action) in [
      ("closeAllFolders", FolderAct::CloseOutside),
      ("closeAllHomeButton", FolderAct::CloseOnHome),
      ("closeOthers", FolderAct::CloseOthers),
      ("closeServerFolder", FolderAct::CloseSelected),
      ("forceOpen", FolderAct::ForceOpen),
   ] {
      app.setting(name).switch(true);
      assert_eq!(app.tweaks(), [Tweak::Folders(action)]);
      app.setting(name).switch(false);
      assert!(app.tweaks().is_empty());
   }
});

scenario!(restores_the_sidebar_and_auto_open_together, |app| {
   app.setting("forceOpen").switch(true);
   app.restart();
   assert_eq!(app.tweaks(), [
      Tweak::FolderColumn,
      Tweak::Folders(FolderAct::ForceOpen)
   ]);
});
