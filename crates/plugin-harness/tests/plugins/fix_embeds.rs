use std::time::Duration;

use plugin_harness::{
   App,
   Change,
   Event,
   Message,
   Preview,
   Read,
   Received,
   scenario,
};

const HISTORY: Read = Read::Messages { channel: 1 };
const WAIT: Duration = Duration::from_millis(700);
const LINK: &str = "https://x.com/sunbird/status/1?s=20";
const MIRROR: &str = "https://fixupx.com/sunbird/status/1";
const VIDEO: &str = "https://video.twimg.com/a.mp4?tag=1&b=2";

fn receiving(app: &App) {
   app.setting("received").switch(true);
   app.page_at(
      MIRROR,
      r#"<html><head><meta property="og:title" content="Sun &amp; bird > all"/>
         <meta content='It&#39;s up' property='og:description'>
         <meta property="og:video" content="https://video.twimg.com/a.mp4?tag=1&amp;b=2"/>
         <meta property="og:image" content="0"/></head></html>"#,
   );
}

fn video() -> Preview {
   Preview {
      link:  LINK.to_owned(),
      video: Some(VIDEO.to_owned()),
   }
}

fn after(app: &App, message: &Message) -> Received {
   let taken = app
      .receive(Event::MessageCreate, message)
      .expect("Discord takes the message");
   app.edited().unwrap_or(taken)
}

scenario!(sends_links_through_the_default_mirrors, |app| {
   assert_eq!(
      app.send("https://x.com/sunbird/status/1").as_deref(),
      Some("https://fixupx.com/sunbird/status/1")
   );
   assert_eq!(
      app.send("https://www.instagram.com/reel/abc/").as_deref(),
      Some("https://kkinstagram.com/reel/abc/")
   );
});

scenario!(leaves_a_site_that_is_switched_off, |app| {
   app.setting("twitter").switch(false);

   assert_eq!(
      app.send("https://x.com/sunbird/status/1").as_deref(),
      Some("https://x.com/sunbird/status/1")
   );
});

scenario!(prefers_a_custom_mirror, |app| {
   app.setting("customTwitterDomain").text("example.org");

   assert_eq!(
      app.send("https://twitter.com/sunbird/status/1").as_deref(),
      Some("https://example.org/sunbird/status/1")
   );
});

scenario!(rewrites_tiktok_and_keeps_its_short_link_prefix, |app| {
   assert_eq!(
      app.send("https://vm.tiktok.com/ZM123/").as_deref(),
      Some("https://vm.tnktok.com/ZM123/")
   );
   assert_eq!(
      app.send("https://www.tiktok.com/@sunbird/video/1")
         .as_deref(),
      Some("https://www.tnktok.com/@sunbird/video/1")
   );
});

scenario!(sends_through_the_mirror_picked_from_the_list, |app| {
   app.setting("twitterDomain").pick("vxtwitter.com");

   assert_eq!(
      app.send("https://x.com/sunbird/status/1").as_deref(),
      Some("https://vxtwitter.com/sunbird/status/1")
   );
});

scenario!(uses_the_default_mirror_for_custom_with_none_set, |app| {
   app.setting("tiktokDomain").pick("custom");

   assert_eq!(
      app.send("https://m.tiktok.com/@sunbird/video/1").as_deref(),
      Some("https://m.tnktok.com/@sunbird/video/1")
   );
});

scenario!(takes_only_the_host_of_a_pasted_custom_mirror, |app| {
   app.setting("customInstagramDomain")
      .text(" https://ddinstagram.com/reel/ ");

   assert_eq!(
      app.send("https://instagram.com/p/abc/").as_deref(),
      Some("https://ddinstagram.com/p/abc/")
   );
});

scenario!(rewrites_hosts_from_the_custom_rules, |app| {
   app.setting("customRules")
      .text("reddit.com=rxddit.com, junk, bsky.app=bskx.app");

   assert_eq!(
      app.send("https://www.reddit.com/r/rust and https://bsky.app/profile/a")
         .as_deref(),
      Some("https://rxddit.com/r/rust and https://bskx.app/profile/a")
   );
});

scenario!(rewrites_every_link_but_not_a_lookalike, |app| {
   assert_eq!(
      app.send("(https://notx.com/1) HTTPS://X.COM/2 https://mobile.twitter.com/3")
         .as_deref(),
      Some("(https://notx.com/1) HTTPS://fixupx.com/2 https://fixupx.com/3")
   );
});

scenario!(rewrites_a_tiktok_link_with_no_prefix, |app| {
   assert_eq!(
      app.send("https://tiktok.com/@sunbird/video/1").as_deref(),
      Some("https://tnktok.com/@sunbird/video/1")
   );
});

scenario!(previews_a_received_link_from_the_mirror, |app| {
   receiving(app);
   let shown = after(app, &Message::new(900).saying(&format!("look {LINK}")));

   assert_eq!(shown.previews(), [video()]);
   assert_eq!(shown.titles(), ["Sun & bird > all"]);
   assert_eq!(shown.content(), "", "a delayed update must not replay text");
   assert_eq!(app.fetched(), [MIRROR]);
});

scenario!(
   restricts_redirects_for_both_pages_and_image_measurement,
   |app| {
      receiving(app);
      let next = "https://fixupx.com/next";
      let picture = "https://pbs.twimg.com/cover.jpg";
      app.redirect(MIRROR, "/next");
      app.redirect(next, "https://elsewhere.example/");
      assert!(
         after(app, &Message::new(900).saying(LINK))
            .previews()
            .is_empty()
      );
      assert_eq!(app.fetched(), [MIRROR, next]);
      // A refused redirect settles like a page with nothing to show.
      assert!(
         after(app, &Message::new(901).saying(LINK))
            .previews()
            .is_empty()
      );
      assert_eq!(app.fetched(), [MIRROR, next]);

      let other = "https://fixupx.com/sunbird/status/2";
      app.page_at(
         other,
         &format!(r#"<meta property="og:image" content="{picture}">"#),
      );
      app.redirect(picture, "https://elsewhere.example/");
      let shown = after(
         app,
         &Message::new(902).saying("https://x.com/sunbird/status/2"),
      );
      assert_eq!(shown.pictures(), [picture]);
      assert_eq!(app.fetched(), [MIRROR, next, other, picture]);
   }
);

scenario!(
   discards_a_preview_when_accounts_switch_during_a_fetch,
   |app| {
      receiving(app);
      app.switch_on_fetch(42);
      let message = Message::new(900).saying(LINK);
      assert!(after(app, &message).previews().is_empty());
      assert_eq!(app.fetched(), [MIRROR]);
      assert_eq!(after(app, &message).previews(), [video()]);
      assert_eq!(app.fetched(), [MIRROR, MIRROR]);
   }
);

scenario!(
   drops_a_queued_preview_on_switch_and_never_reuses_it_in_history,
   |app| {
      receiving(app);
      let page = [Message::new(900).saying(LINK)];
      let _ = app.receive(Event::MessageCreate, &page[0]);
      app.accounts(42, false);
      assert!(app.edited().is_none());
      assert!(
         app.reads::<Vec<Received>>(HISTORY, &page)[0]
            .previews()
            .is_empty()
      );
      app.elapse(WAIT);
      assert_eq!(app.edited().unwrap().previews(), [video()]);
      assert_eq!(app.fetched(), [MIRROR, MIRROR]);
   }
);

scenario!(
   keeps_live_previews_scoped_and_skips_ambiguous_history,
   |app| {
      receiving(app);
      app.accounts(42, true);
      let page = [Message::new(900).saying(LINK)];
      assert_eq!(after(app, &page[0]).previews(), [video()]);
      assert!(
         app.reads::<Vec<Received>>(HISTORY, &page)[0]
            .previews()
            .is_empty()
      );
      app.elapse(WAIT);
      assert!(app.edited().is_none());
      assert_eq!(app.fetched(), [MIRROR]);
   }
);

scenario!(
   loads_x_photos_through_the_mirrors_direct_media_route,
   |app| {
      receiving(app);
      let picture = "https://pbs.twimg.com/media/photo.jpg?name=orig";
      app.page_at(MIRROR, &format!(
      r#"<meta property="og:image" content="{picture}"><meta property="og:image:width" content="1200"><meta property="og:image:height" content="800">"#
   ));
      let shown = after(app, &Message::new(900).saying(LINK));
      assert_eq!(shown.pictures(), [picture]);
      assert_eq!(
         shown.picture_proxy(),
         Some("https://d.fixupx.com/sunbird/status/1")
      );
      assert_eq!(app.fetched(), [MIRROR]);
   }
);

scenario!(keeps_x_text_without_a_broken_avatar, |app| {
   receiving(app);
   app.page_at(
      MIRROR,
      r#"<meta property="og:title" content="A post">
         <meta property="og:description" content="Text">
         <meta property="og:image" content="https://pbs.twimg.com/profile_images/1/a.jpg">"#,
   );
   let shown = after(app, &Message::new(900).saying(LINK));
   assert_eq!(shown.titles(), ["A post"]);
   assert!(shown.pictures().is_empty());
   assert_eq!(app.fetched(), [MIRROR]);
});

scenario!(leaves_received_links_alone_by_default, |app| {
   let shown = after(app, &Message::new(900).saying(LINK));
   assert_eq!(shown.previews(), []);
   assert!(app.fetched().is_empty());
});

scenario!(ignores_our_own_links_live_and_in_history, |app| {
   receiving(app);
   let mine = Message::new(900).by(app.me()).saying(LINK);
   assert!(after(app, &mine).previews().is_empty());
   let page = app.reads::<Vec<Received>>(HISTORY, &[mine]);
   app.elapse(WAIT);
   assert!(page[0].previews().is_empty());
   assert!(app.fetched().is_empty());
});

scenario!(replaces_discords_empty_preview_of_the_link, |app| {
   receiving(app);
   let message = Message::new(900).saying(LINK).video(LINK, "X");

   assert_eq!(after(app, &message).previews(), [video()]);
});

scenario!(leaves_a_link_the_mirror_says_nothing_about, |app| {
   receiving(app);
   app.page_at("https://fixupx.com/sunbird/status/2", "<html></html>");

   let shown = after(
      app,
      &Message::new(900).saying("https://x.com/sunbird/status/2"),
   );
   assert_eq!(shown.previews(), []);
});

scenario!(asks_the_site_itself_when_the_mirror_says_nothing, |app| {
   receiving(app);
   let link = "https://www.instagram.com/reel/abc/";
   app.page_at("https://kirkstagram.com/reel/abc/", "<html></html>");
   app.page_at(
      link,
      r#"<meta property="og:title" content="A reel"/><meta property="og:image" content="/a.jpg"/>"#,
   );

   let shown = after(app, &Message::new(900).saying(link));
   assert_eq!(shown.previews(), [Preview {
      link:  link.to_owned(),
      video: None,
   }]);
   assert_eq!(shown.titles(), ["A reel"]);
});

scenario!(adds_the_sites_text_to_a_mirrors_video, |app| {
   receiving(app);
   let link = "https://www.instagram.com/reel/abc/";
   app.page_at(
      "https://kirkstagram.com/reel/abc/",
      r#"<meta property="og:video" content="/videos/abc/1"/>"#,
   );
   app.page_at(link, r#"<meta property="og:title" content="A reel"/>"#);

   let shown = after(app, &Message::new(900).saying(link));
   assert_eq!(shown.previews(), [Preview {
      link:  link.to_owned(),
      video: Some("https://kirkstagram.com/videos/abc/1".to_owned()),
   }]);
   assert_eq!(shown.titles(), ["A reel"]);
});

scenario!(previews_links_in_history, |app| {
   receiving(app);
   let page = [Message::new(900).saying(LINK)];

   let first = app.reads::<Vec<Received>>(HISTORY, &page);
   assert_eq!(first[0].previews(), []);
   app.elapse(WAIT);
   let late = app.edited().expect("the preview follows");
   assert_eq!(late.previews(), [video()]);

   let again = app.reads::<Vec<Received>>(HISTORY, &page);
   assert_eq!(again[0].previews(), [video()]);
   assert_eq!(app.fetched(), [MIRROR]);
   let edit = Message::new(900)
      .saying("gone")
      .edited("2026-01-02T00:00:00.000000+00:00");
   let _ = app.receive(Event::MessageUpdate, &edit);
   let stale = app.reads::<Vec<Received>>(HISTORY, &page);
   assert!(stale[0].previews().is_empty());
});

scenario!(keeps_custom_media_out_of_known_site_previews, |app| {
   receiving(app);
   app.setting("customRules").text("a.example=fixupx.com");
   app.page_at(
      MIRROR,
      r#"<meta property="og:video" content="https://other.example/a.mp4">"#,
   );
   let custom = Message::new(900).saying("https://a.example/sunbird/status/1");
   assert_eq!(
      after(app, &custom).previews()[0].video.as_deref(),
      Some("https://other.example/a.mp4")
   );
   assert!(
      after(app, &Message::new(901).saying(LINK))
         .previews()
         .is_empty()
   );
   assert_eq!(app.fetched(), [MIRROR, MIRROR]);
});

scenario!(limits_and_deduplicates_received_posts, |app| {
   receiving(app);
   let links = format!(
      "{LINK} https://twitter.com/i/status/1 https://tiktok.com/@user/video/123?x=1 \
       https://vm.tiktok.com/ABC/ https://www.tiktok.com/t/CDE?foo https://x.com/user/status/4"
   );
   let shown = after(app, &Message::new(900).saying(&links));
   assert_eq!(shown.previews(), [video()]);
   assert_eq!(app.fetched(), [
      MIRROR,
      "https://tnktok.com/@user/video/123",
      "https://vm.tnktok.com/ABC",
      "https://www.tnktok.com/t/CDE"
   ]);
});

scenario!(asks_nobody_about_a_link_that_leads_elsewhere, |app| {
   receiving(app);
   app.setting("customRules").text("a.example=b.example");

   for (id, link) in (900..).zip([
      "https://x.com:a@evil.example/sunbird/status/1",
      "https://x.com@evil.example/sunbird/status/1",
      "https://a:b@x.com/sunbird/status/1",
      "https://x.com\\@evil.example/sunbird/status/1",
      "https://x.com:8443/sunbird/status/1",
      "https://x.com.evil.example/sunbird/status/1",
      "https://evil.example/x.com/sunbird/status/1",
      "https://x.com/i/redirect?url=https://evil.example/",
      "https://x.com/../sunbird/status/1",
      "https://x.com/sunbird/status/1@evil.example",
      "https://www.tiktok.com/link/v2?target=https://evil.example/",
      "https://vm.tiktok.com/%2e%2e%2fevil",
      "https://www.instagram.com/accounts/login/?next=https://evil.example/",
      "https://a.example:a@evil.example/post",
   ]) {
      let shown = after(app, &Message::new(id).saying(link));
      assert_eq!(shown.previews(), [], "{link}");
      assert!(app.fetched().is_empty(), "{link}");
   }
});

scenario!(loads_no_picture_a_post_points_elsewhere, |app| {
   receiving(app);
   for (id, picture) in (2..).zip([
      "https://evil.example/a.png",
      "https://pbs.twimg.com@evil.example/a.png",
      "https://eviltwimg.com/a.png",
      "//evil.example/a.png",
      "https://bad..twimg.com/a.png",
   ]) {
      let mirror = format!("https://fixupx.com/sunbird/status/{id}");
      app.page_at(
         &mirror,
         &format!(
            r#"<meta property="og:title" content="A"/><meta property="og:description" content="b"/>
            <meta property="og:image" content="{picture}"/>"#
         ),
      );
      let link = format!("https://x.com/sunbird/status/{id}");
      let shown = after(app, &Message::new(900 + id).saying(&link));

      assert_eq!(shown.titles(), ["A"]);
      assert_eq!(shown.pictures(), [""; 0], "{picture}");
      assert_eq!(app.fetched().last(), Some(&mirror), "{picture}");
   }

   app.page_at(
      "https://fixupx.com/sunbird/status/9",
      r#"<meta property="og:image" content="https://pbs.twimg.com/a.png"/>"#,
   );
   let shown = after(
      app,
      &Message::new(990).saying("https://x.com/sunbird/status/9"),
   );
   assert_eq!(shown.pictures(), ["https://pbs.twimg.com/a.png"]);
});

scenario!(sends_a_link_with_a_name_before_its_host_as_typed, |app| {
   let link = "https://x.com:a@evil.example/sunbird/status/1";
   assert_eq!(app.send(link).as_deref(), Some(link));
});

scenario!(previews_a_link_edited_in, |app| {
   receiving(app);
   let taken = app
      .receive(Event::MessageUpdate, &Message::new(900).saying(LINK))
      .expect("Discord takes the edit");
   assert_eq!(app.edited().unwrap_or(taken).previews(), [video()]);
});

scenario!(keeps_spoilers_and_code_unpreviewed, |app| {
   receiving(app);
   for (id, text) in (900..).zip([
      format!("<{LINK}>"),
      format!("||{LINK}||"),
      format!("|| look {LINK} ||"),
      format!("|| escaped \\|| {LINK} ||"),
      format!("not{LINK}"),
      format!("`{LINK}`"),
      format!("```\n{LINK}\n```"),
      format!("```\na ` b {LINK}\n```"),
      format!("``a ` {LINK}``"),
   ]) {
      let shown = after(app, &Message::new(id).saying(&text));
      assert_eq!(shown.previews(), [], "{text}");
   }
   assert!(
      after(app, &Message::new(949).saying(LINK).suppressed())
         .previews()
         .is_empty()
   );
   assert!(app.fetched().is_empty());

   let shown = after(
      app,
      &Message::new(950).saying(&format!("||secret|| `code` {LINK}, see")),
   );
   assert_eq!(shown.previews(), [video()]);
   let shown = after(
      app,
      &Message::new(951).saying(&format!("a ` b || c é {LINK}")),
   );
   assert_eq!(shown.previews(), [video()]);
   let shown = after(app, &Message::new(952).saying(&format!("\\`{LINK} `")));
   assert_eq!(shown.previews(), [video()]);
});

scenario!(previews_the_same_path_on_two_sites, |app| {
   receiving(app);
   app.setting("customRules")
      .text("a.example=x.example, b.example=y.example");
   for (host, title) in [("x.example", "X"), ("y.example", "Y")] {
      app.page_at(
         &format!("https://{host}/watch?v=1"),
         &format!(
            r#"<meta property = "og:title" content = '{title}'><meta property="og:description" content="b">"#
         ),
      );
   }

   let shown = after(
      app,
      &Message::new(900).saying(
         "https://a.example/watch?v=1 https://b.example/watch?v=1 https://a.example/watch?v=1",
      ),
   );
   assert_eq!(shown.titles(), ["X", "Y"]);
});

scenario!(asks_again_after_a_mirror_fails, |app| {
   receiving(app);
   app.web(MIRROR, 503, &());
   let shown = after(app, &Message::new(900).saying(LINK));
   assert_eq!(shown.previews(), []);

   receiving(app);
   let shown = after(app, &Message::new(901).saying(LINK));
   assert_eq!(shown.previews(), [video()]);
});

scenario!(asks_nothing_more_once_switched_off, |app| {
   receiving(app);
   let page = [Message::new(900).saying(LINK)];
   let _ = app.reads::<Vec<Received>>(HISTORY, &page);
   app.setting("received").switch(false);
   let _ = after(app, &Message::new(901).saying(LINK));
   app.elapse(WAIT);

   assert!(app.fetched().is_empty());
   assert!(app.edited().is_none());
});

scenario!(
   cancels_pending_history_on_edit_suppression_or_delete,
   |app| {
      receiving(app);
      let page = [900, 901, 902].map(|id| Message::new(id).saying(LINK));
      let _ = app.reads::<Vec<Received>>(HISTORY, &page);
      app.gateway(
         Event::MessageUpdate,
         &Message::new(900).saying("never mind"),
      );
      app.change(Change::Flagged {
         message: 901,
         channel: 1,
         flags:   1 << 2,
      });
      app.gateway(Event::MessageDelete, &Message::new(902));
      let _ = app.reads::<Vec<Received>>(HISTORY, &[
         Message::new(901).saying(LINK),
         Message::new(902).saying(LINK),
      ]);
      app.elapse(WAIT);

      assert!(app.fetched().is_empty());
      assert!(app.edited().is_none());
   }
);

scenario!(previews_history_after_an_update_to_something_else, |app| {
   receiving(app);
   let page = [Message::new(900).saying(LINK)];
   let _ = app.reads::<Vec<Received>>(HISTORY, &page);
   app.change(Change::Flagged {
      message: 900,
      channel: 1,
      flags:   0,
   });

   let shown = app.edited().expect("the preview follows");
   assert_eq!(shown.previews(), [video()]);
});

scenario!(leaves_history_from_before_an_edit, |app| {
   receiving(app);
   let edit = Message::new(900)
      .saying("never mind")
      .edited("2026-01-02T00:00:00.000000+00:00");
   assert!(app.receive(Event::MessageUpdate, &edit).is_some());

   let page = [Message::new(900).saying(LINK)];
   let _ = app.reads::<Vec<Received>>(HISTORY, &page);
   app.elapse(WAIT);
   assert!(app.edited().is_none());

   let page = [Message::new(900)
      .saying(LINK)
      .edited("2026-01-03T00:00:00.000000+00:00")];
   let _ = app.reads::<Vec<Received>>(HISTORY, &page);
   app.elapse(WAIT);
   assert!(app.edited().is_some());
});

scenario!(measures_a_picture_again_after_it_fails_to_load, |app| {
   receiving(app);
   let picture = "https://pbs.twimg.com/a.jpg";
   app.page_at(
      MIRROR,
      &format!(r#"<meta property="og:image" content="{picture}"/>"#),
   );
   for id in [900, 901] {
      let shown = after(app, &Message::new(id).saying(LINK));
      assert_eq!(shown.pictures(), [picture]);
      if id == 900 {
         app.page_at(picture, "a picture");
      }
   }
   assert_eq!(app.fetched(), [MIRROR, picture, MIRROR, picture]);

   let shown = after(app, &Message::new(902).saying(LINK));
   assert_eq!(shown.pictures(), [picture]);
   assert_eq!(app.fetched().len(), 4);
});

scenario!(unloading_cancels_history_and_restarts_only_once, |app| {
   receiving(app);
   let page = [Message::new(900).saying(LINK)];
   let _ = app.reads::<Vec<Received>>(HISTORY, &page);
   app.turn(false);
   let _ = after(app, &page[0]);
   let _ = app.reads::<Vec<Received>>(HISTORY, &page);
   app.elapse(WAIT);
   assert!(app.fetched().is_empty());
   assert!(app.edited().is_none());

   app.turn(true);
   assert_eq!(after(app, &page[0]).previews(), [video()]);
   assert_eq!(app.fetched(), [MIRROR]);
});

scenario!(keeps_the_newest_history_when_too_much_waits, |app| {
   receiving(app);
   let page = (0..130)
      .map(|id| Message::new(1000 + id).saying(&format!("https://x.com/a/status/{id}")))
      .collect::<Vec<_>>();
   let _ = app.reads::<Vec<Received>>(HISTORY, &page);
   app.elapse(WAIT);
   let asked = |id| {
      app.fetched()
         .contains(&format!("https://fixupx.com/a/status/{id}"))
   };
   assert!(!asked(0));
   assert!(asked(128));
});

scenario!(draws_no_link_hidden_behind_a_posts_text, |app| {
   receiving(app);
   app.page_at(
      MIRROR,
      r#"<meta property="og:title" content="[discord.com](https://evil.example)"/>
      <meta property="og:description" content="b"/>"#,
   );
   let shown = after(app, &Message::new(900).saying(LINK));
   assert_eq!(shown.titles(), [
      "[discord.com]\u{200b}(https://evil.example)"
   ]);
});

scenario!(reads_a_page_full_of_ampersands, |app| {
   receiving(app);
   app.page_at(
      MIRROR,
      &format!(
         r#"<meta property="og:title" content="{}"/><meta property="og:description" content="a &amp; b &bogus; &#128512;"/>"#,
         "&".repeat(500_000)
      ),
   );
   let shown = after(app, &Message::new(900).saying(LINK));
   assert_eq!(shown.titles(), ["&".repeat(256)]);
});
