use plugin_harness::{
   Change,
   DmChannelMove,
   DmSectionEvent,
   DmSectionMove,
   DmSectionOrder,
   Event,
   Host,
   scenario,
};

fn user_action<'a>(app: &'a plugin_harness::App, label: &str) -> plugin_harness::UserAction<'a> {
   app.user_actions()
      .into_iter()
      .find(|a| a.label() == label)
      .unwrap_or_else(|| panic!("missing user menu action {label:?}"))
}

fn channel_action<'a>(
   app: &'a plugin_harness::App,
   label: &str,
) -> plugin_harness::ChannelAction<'a> {
   app.channel_actions()
      .into_iter()
      .find(|a| a.label() == label)
      .unwrap_or_else(|| panic!("missing channel menu action {label:?}"))
}

fn create_cat(
   app: &plugin_harness::App,
   user: plugin_harness::User,
   name: &str,
   hex: Option<&str>,
) {
   user_action(app, "Pin DMs").press_row(0, user);
   let dialog = app.page();
   assert_eq!(dialog.title(), "New Category");
   dialog.type_text(0, name);
   if let Some(color) = hex {
      dialog.type_text(1, color);
   }
   dialog.press(1);
}

fn section_names(app: &plugin_harness::App) -> Vec<String> {
   app.dm_list()
      .unwrap()
      .sections
      .into_iter()
      .map(|s| s.name)
      .collect()
}

fn move_section(app: &plugin_harness::App, section: &str, target: &str, after: bool) {
   app.dm_section(DmSectionEvent::MoveSection(DmSectionMove {
      section: section.to_owned(),
      target: target.to_owned(),
      after,
   }));
}

fn move_channel(
   app: &plugin_harness::App,
   channel: u64,
   section: Option<&str>,
   target: Option<u64>,
   after: bool,
) {
   app.dm_section(DmSectionEvent::MoveChannel(DmChannelMove {
      channel,
      section: section.map(str::to_owned),
      target,
      after,
   }));
}

scenario!(pins_and_unpins_dms_and_group_dms, |app| {
   if matches!(app.host(), Host::Android | Host::Ios) {
      return;
   }
   let (alice, stranger) = (app.user(), app.user());
   let dm = app.dm_with(alice);
   let gdm = app.group_dm(&[alice, stranger]);
   let guild_ch = app.server().channel();
   app.change(Change::SignedIn);

   let (pin, unpin) = (user_action(app, "Pin DMs"), user_action(app, "Unpin DM"));
   assert!(pin.shown_on(alice) && !pin.shown_on(stranger) && !unpin.shown_on(alice));
   assert_eq!(pin.children(alice), ["Add Category"]);

   create_cat(app, alice, "Best Friends", Some("#E74C3C"));
   let layout = app.dm_list().unwrap();
   assert_eq!(layout.sections.len(), 1);
   assert_eq!(layout.sections[0].name, "Best Friends");
   assert_eq!(layout.sections[0].color, Some(0x00E7_4C3C));
   assert_eq!(layout.sections[0].channels, [dm.id()]);
   assert!(!layout.sections[0].collapsed && layout.sections[0].order == DmSectionOrder::Recent);

   assert!(!user_action(app, "Pin DMs").shown_on(alice) && unpin.shown_on(alice));
   unpin.press(alice);
   assert_eq!(app.dm_list().unwrap().sections[0].channels, [0u64; 0]);

   let pin = user_action(app, "Pin DMs");
   assert!(pin.shown_on(alice) && pin.children(alice) == ["Add Category", "Best Friends"]);
   pin.press_row(1, alice);
   assert_eq!(app.dm_list().unwrap().sections[0].channels, [dm.id()]);

   let (pin, unpin) = (
      channel_action(app, "Pin DMs"),
      channel_action(app, "Unpin DM"),
   );
   assert!(pin.shown_on(gdm) && !pin.shown_on(guild_ch) && !unpin.shown_on(gdm));
   pin.press_row(0, gdm);
   let dialog = app.page();
   dialog.type_text(0, "Squad");
   dialog.press(1);
   let layout = app.dm_list().unwrap();
   assert_eq!(layout.sections[1].name, "Squad");
   assert_eq!(layout.sections[1].channels, [gdm.id()]);
   assert!(unpin.shown_on(gdm));
   unpin.press(gdm);
   assert_eq!(app.dm_list().unwrap().sections[1].channels, [0u64; 0]);
});

scenario!(pins_uncached_dms_from_both_session_events, |app| {
   if matches!(app.host(), Host::Android | Host::Ios) {
      return;
   }
   let (alice, bob) = (app.user(), app.user());
   app.gateway_json(
      Event::Ready,
      &format!(
         r#"{{"user":{{"id":"1"}},"lazy_private_channels":[{{"id":"21","type":1,"recipient_ids":["{}"]}}]}}"#,
         alice.id()
      ),
   );
   assert!(user_action(app, "Pin DMs").shown_on(alice));
   assert!(!user_action(app, "Pin DMs").shown_on(bob));
   let group = app.group_dm(&[alice, bob]);
   assert!(!channel_action(app, "Pin DMs").shown_on(group));

   app.gateway_json(
      Event::ReadySupplemental,
      &format!(
         r#"{{"private_channels":[{{"id":"{}","type":3}}],
              "lazy_private_channels":[{{"id":"22","type":1,"recipient_ids":["{}"]}}]}}"#,
         group.id(),
         bob.id()
      ),
   );
   assert!(channel_action(app, "Pin DMs").shown_on(group));
   create_cat(app, bob, "Best Friends", None);

   assert_eq!(app.dm_list().unwrap().sections[0].channels, [22]);
});

scenario!(offers_only_cached_dms_beside_another_account, |app| {
   if matches!(app.host(), Host::Android | Host::Ios) {
      return;
   }
   let person = app.user();
   let theirs = Change::DmCreated {
      channel:   22,
      recipient: person.id(),
   };
   app.change(theirs);
   assert!(user_action(app, "Pin DMs").shown_on(person));
   app.gateway_json(Event::Ready, r#"{"user":{"id":"2"}}"#);
   assert!(!user_action(app, "Pin DMs").shown_on(person));
   app.change(theirs);
   assert!(!user_action(app, "Pin DMs").shown_on(person));
   app.change(Change::SignedIn);
   app.change(theirs);
   assert!(!user_action(app, "Pin DMs").shown_on(person));

   let mine = app.dm_with(person);
   app.change(theirs);
   create_cat(app, person, "Best Friends", None);

   assert_eq!(app.dm_list().unwrap().sections[0].channels, [mine.id()]);

   app.accounts(42, true);
   assert!(!user_action(app, "Unpin DM").shown_on(person));
   app.gateway_json(Event::Ready, r#"{"user":{"id":"42"}}"#);
   assert!(!user_action(app, "Pin DMs").shown_on(person));
});

scenario!(
   collapse_survives_a_restart_and_the_layout_leaves_with_the_plugin,
   |app| {
      if matches!(app.host(), Host::Android | Host::Ios) {
         return;
      }
      let coworker = app.user();
      let dm = app.dm_with(coworker);
      app.change(Change::SignedIn);
      let layout = app.dm_list().expect("dm list registered on start");
      assert_eq!(layout.sections, []);
      assert!(!layout.dm_section_collapsible && !layout.dm_section_collapsed);
      create_cat(app, coworker, "Work", None);

      let cat_id = app.dm_list().unwrap().sections[0].id.clone();
      app.dm_section(DmSectionEvent::Toggle(cat_id));
      assert!(app.dm_list().unwrap().sections[0].collapsed);

      app.setting("canCollapseDmSection").switch(true);
      app.dm_section(DmSectionEvent::ToggleDmSection);
      let collapsed = app.dm_list().unwrap();
      assert!(collapsed.dm_section_collapsible && collapsed.dm_section_collapsed);

      app.turn(false);
      assert!(app.dm_list().is_none());
      app.turn(true);
      let restored = app.dm_list().unwrap();
      assert!(restored.dm_section_collapsible && restored.dm_section_collapsed);
      assert_eq!(restored.sections[0].name, "Work");
      assert!(restored.sections[0].collapsed && restored.sections[0].channels == [dm.id()]);
   }
);

scenario!(
   custom_order_reorders_channels_and_context_menu_manages_categories,
   |app| {
      if matches!(app.host(), Host::Android | Host::Ios) {
         return;
      }
      let (u1, u2, u3) = (app.user(), app.user(), app.user());
      let (dm1, dm2, dm3) = (app.dm_with(u1), app.dm_with(u2), app.dm_with(u3));
      app.change(Change::SignedIn);
      app.setting("pinOrder").pick("custom");

      create_cat(app, u1, "First", None);
      user_action(app, "Pin DMs").press_row(1, u2);
      create_cat(app, u3, "Second", None);

      let layout = app.dm_list().unwrap();
      let (first_id, second_id) = (layout.sections[0].id.clone(), layout.sections[1].id.clone());
      assert_eq!(layout.sections[0].channels, [dm1.id(), dm2.id()]);
      assert_eq!(layout.sections[1].channels, [dm3.id()]);
      assert_eq!(layout.sections[0].order, DmSectionOrder::Custom);

      let (move_up, move_down) = (
         user_action(app, "Move Pin Up"),
         user_action(app, "Move Pin Down"),
      );
      assert!(
         !move_up.shown_on(u1)
            && move_down.shown_on(u1)
            && move_up.shown_on(u2)
            && !move_down.shown_on(u2)
      );
      move_up.press(u2);
      assert_eq!(app.dm_list().unwrap().sections[0].channels, [
         dm2.id(),
         dm1.id()
      ]);
      move_down.press(u2);
      assert_eq!(app.dm_list().unwrap().sections[0].channels, [
         dm1.id(),
         dm2.id()
      ]);

      // Move Down, Move Up, then move Second up via context menu.
      for (id, expected) in [
         (&first_id, [&second_id, &first_id]),
         (&first_id, [&first_id, &second_id]),
         (&second_id, [&second_id, &first_id]),
      ] {
         app.pick(1);
         app.dm_section(DmSectionEvent::ContextMenu(id.clone()));
         let secs = app.dm_list().unwrap().sections;
         assert_eq!([&secs[0].id, &secs[1].id], expected);
      }

      app.pick(0);
      app.dm_section(DmSectionEvent::ContextMenu(first_id));
      let edit = app.page();
      assert_eq!(edit.title(), "Edit Category");
      edit.type_text(0, "VIP");
      edit.type_text(1, "#2ECC71");
      edit.press(1);
      let edited = app.dm_list().unwrap();
      assert_eq!(edited.sections[1].name, "VIP");
      assert_eq!(edited.sections[1].color, Some(0x002E_CC71));

      app.pick(2);
      app.dm_section(DmSectionEvent::ContextMenu(second_id));
      assert_eq!(section_names(app), ["VIP"]);
      assert!(app.toasts().iter().any(|t| t == "Category deleted"));
   }
);

scenario!(
   drag_and_drop_reorders_categories_and_moves_channels,
   |app| {
      if matches!(app.host(), Host::Android | Host::Ios) {
         return;
      }
      let (u1, u2, u3, u4) = (app.user(), app.user(), app.user(), app.user());
      let (dm1, dm2, dm3, dm4) = (
         app.dm_with(u1),
         app.dm_with(u2),
         app.dm_with(u3),
         app.dm_with(u4),
      );
      app.change(Change::SignedIn);

      create_cat(app, u1, "Alpha", None);
      create_cat(app, u2, "Beta", None);
      create_cat(app, u3, "Gamma", None);
      let secs = app.dm_list().unwrap().sections;
      let (alpha, beta, gamma) = (secs[0].id.clone(), secs[1].id.clone(), secs[2].id.clone());

      move_section(app, &alpha, &gamma, true);
      assert_eq!(section_names(app), ["Beta", "Gamma", "Alpha"]);
      assert_eq!(user_action(app, "Pin DMs").children(u4), [
         "Add Category",
         "Beta",
         "Gamma",
         "Alpha"
      ]);

      move_channel(app, dm3.id(), Some(&gamma), Some(dm3.id()), false);
      move_channel(app, dm4.id(), Some(&gamma), None, false);
      move_channel(app, dm2.id(), Some(&gamma), Some(dm4.id()), true);
      move_channel(app, dm2.id(), Some(&gamma), Some(dm4.id()), false);
      assert!(app.toasts().iter().any(|t| t.contains("Custom")));

      app.setting("pinOrder").pick("custom");
      assert_eq!(app.dm_list().unwrap().sections[1].channels, [
         dm2.id(),
         dm4.id(),
         dm3.id()
      ]);

      move_channel(app, dm1.id(), Some(&gamma), Some(dm4.id()), false);
      let updated = app.dm_list().unwrap();
      assert_eq!(updated.sections[2].channels, [0u64; 0]);
      assert_eq!(updated.sections[1].channels, [
         dm2.id(),
         dm1.id(),
         dm4.id(),
         dm3.id()
      ]);

      move_section(app, &beta, &alpha, false);
      move_channel(app, dm1.id(), None, None, false);
      assert_eq!(section_names(app), ["Gamma", "Beta", "Alpha"]);
      assert_eq!(app.dm_list().unwrap().sections[0].channels, [
         dm2.id(),
         dm4.id(),
         dm3.id()
      ]);
      assert!(!user_action(app, "Unpin DM").shown_on(u1));

      app.restart();
      let reloaded = app.dm_list().unwrap();
      assert_eq!(section_names(app), ["Gamma", "Beta", "Alpha"]);
      assert_eq!(reloaded.sections[0].id, gamma);
      assert_eq!(reloaded.sections[0].channels, [
         dm2.id(),
         dm4.id(),
         dm3.id()
      ]);
   }
);

scenario!(
   settings_new_category_button_color_select_and_hex_validation,
   |app| {
      if matches!(app.host(), Host::Android | Host::Ios) {
         return;
      }
      app.change(Change::SignedIn);
      app.setting("addCategory").press();
      let dialog = app.page();
      assert_eq!(dialog.title(), "New Category");
      dialog.type_text(0, "Palette");
      dialog.type_text(1, "not-a-hex");
      dialog.press(1);
      assert!(app.dm_list().unwrap().sections.is_empty());

      dialog.pick(0, "1abc9c");
      dialog.press(1);
      let layout = app.dm_list().unwrap();
      assert_eq!(layout.sections[0].name, "Palette");
      assert_eq!(layout.sections[0].color, Some(0x001A_BC9C));
   }
);

scenario!(
   tracks_gateway_channel_lifecycle_and_unpins_deleted_channels,
   |app| {
      if matches!(app.host(), Host::Android | Host::Ios) {
         return;
      }
      let (alice, bob) = (app.user(), app.user());
      let (created_dm_id, updated_dm_id) = (9_100_000_001_u64, 9_100_000_002_u64);
      app.change(Change::SignedIn);
      assert!(
         !user_action(app, "Pin DMs").shown_on(alice) && !user_action(app, "Pin DMs").shown_on(bob)
      );

      app.change(Change::DmCreated {
         channel:   created_dm_id,
         recipient: alice.id(),
      });
      app.change(Change::DmUpdated {
         channel:   updated_dm_id,
         recipient: bob.id(),
      });
      assert!(
         user_action(app, "Pin DMs").shown_on(alice) && user_action(app, "Pin DMs").shown_on(bob)
      );

      create_cat(app, alice, "Live", None);
      user_action(app, "Pin DMs").press_row(1, bob);
      assert_eq!(app.dm_list().unwrap().sections[0].channels, [
         created_dm_id,
         updated_dm_id
      ]);

      app.change(Change::ChannelDeleted {
         channel: created_dm_id,
      });
      assert_eq!(app.dm_list().unwrap().sections[0].channels, [updated_dm_id]);
      assert!(
         !user_action(app, "Pin DMs").shown_on(alice)
            && !user_action(app, "Unpin DM").shown_on(alice)
      );
   }
);
