use plugin_harness::scenario;

scenario!(replaces_a_literal, |app| {
   app.setting("rules").text("brb=>be right back");

   assert_eq!(app.send("brb in 5").as_deref(), Some("be right back in 5"));
});

scenario!(a_rehearsed_message_is_replaced_too, |app| {
   app.setting("rules").text("brb=>be right back");

   assert_eq!(
      app.rehearse("brb in 5").as_deref(),
      Some("be right back in 5")
   );
   assert!(app.requests().is_empty());
});

scenario!(replaces_by_regex, |app| {
   app.setting("rules").text("/colou?r/gi=>hue");

   assert_eq!(app.send("Color and colour").as_deref(), Some("hue and hue"));
});

scenario!(rewrites_a_link_to_another_host, |app| {
   app.setting("rules")
      .text(r"/https:\/\/example\.com\/([^\s]+)/g=>https://example.org/$1");

   assert_eq!(
      app.send("See https://example.com/post/1").as_deref(),
      Some("See https://example.org/post/1")
   );
});

scenario!(keeps_a_message_no_rule_matches, |app| {
   app.setting("rules").text("brb=>be right back");

   assert_eq!(app.send("hello").as_deref(), Some("hello"));
});

scenario!(counts_rules_that_do_not_compile, |app| {
   app.setting("rules").text("/(/=>oops\nbrb=>be right back");

   assert_eq!(app.toasts(), ["1 rule(s) have an invalid regex"]);
   assert_eq!(app.send("brb").as_deref(), Some("be right back"));
});
