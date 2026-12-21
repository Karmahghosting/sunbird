use std::cell::Cell;

use super::*;

fn gif(name: &str) -> Input {
   Input {
      url:    format!("https://tenor.com/view/{name}"),
      src:    format!("https://media.tenor.com/{name}.gif"),
      width:  320,
      height: 180,
      format: 1,
   }
}

fn section(items: &[(&Input, u32)]) -> Vec<u8> {
   let mut data = Vec::new();
   for (item, order) in items {
      bytes(&mut data, 1, &item.entry(*order));
   }
   data
}

fn raw(version: u32, favorites: &[u8]) -> Vec<u8> {
   let mut versions = vec![8, 1, 16, 5];
   number(&mut versions, 3, version);
   let mut settings = Vec::new();
   bytes(&mut settings, 1, &versions);
   bytes(&mut settings, 2, favorites);
   bytes(&mut settings, 9, b"unrelated settings");
   settings
}

fn reply(body: &[u8]) -> Response {
   Response {
      status:  200,
      headers: Vec::new(),
      body:    body.to_vec(),
   }
}

fn settings(version: u32, favorites: &[u8]) -> Response {
   let payload = STANDARD.encode(raw(version, favorites));
   reply(format!(r#"{{"settings":"{payload}"}}"#).as_bytes())
}

#[derive(Default)]
struct Trace {
   reads: usize,
   patch: Option<Vec<u8>>,
}

fn run(
   items: &[Option<Input>],
   live: impl Fn() -> bool,
   reads: impl IntoIterator<Item = Response>,
   ack: Result<Response, Error>,
) -> (Result<Vec<Status>, Error>, Trace) {
   let mut replies = reads.into_iter();
   let mut trace = Trace::default();
   let result = apply(
      items,
      live,
      || {
         trace.reads += 1;
         replies.next().ok_or(Error::Unreadable)
      },
      |patch| {
         trace.patch = Some(patch.body().to_vec());
         ack
      },
   );
   (result, trace)
}

#[test]
fn patch_extends_only_the_original_favorites_section_in_input_order() {
   #[derive(Deserialize)]
   #[serde(deny_unknown_fields)]
   struct Body {
      required_data_version: u32,
      settings:              String,
   }

   let mut existing = gif("before").entry(255);
   bytes(&mut existing, 7, b"unrecognized map metadata");
   let mut before = Vec::new();
   bytes(&mut before, 1, &existing);
   number(&mut before, 2, 1);
   bytes(&mut before, 3, b"category metadata");
   before.extend_from_slice(&[0x4D, 1, 2, 3, 4]);

   let video = || Input {
      src:    "https://media.tenor.com/clip.mp4".into(),
      format: 2,
      ..gif("clip")
   };
   let mut after = before.clone();
   after.extend(section(&[(&gif("first"), 256), (&video(), 257)]));
   let items = [
      Some(gif("before")),
      Some(gif("first")),
      None,
      Some(gif("first")),
      Some(video()),
   ];
   let (result, trace) = run(
      &items,
      || true,
      [settings(42, &before), settings(43, &after)],
      Ok(reply(b"{}")),
   );
   assert_eq!(
      result,
      Ok(vec![
         Status::Present,
         Status::Added,
         Status::Unsupported,
         Status::Present,
         Status::Added,
      ])
   );
   assert_eq!(trace.reads, 2);
   let patch: Body = serde_json::from_slice(&trace.patch.unwrap()).unwrap();
   assert_eq!(patch.required_data_version, 42);
   let mut expected = Vec::new();
   bytes(&mut expected, 2, &after);
   assert_eq!(STANDARD.decode(patch.settings).unwrap(), expected);
   let saved = parse(&raw(43, &after)).unwrap();
   assert_eq!(saved.gifs[&gif("first").url].order, 256);
   assert_eq!(saved.gifs[&video().url].order, 257);
}

#[test]
fn invalid_inputs_or_batch_sizes_never_reach_the_transport() {
   let mut invalid = vec![None];
   for url in [
      "http://media.tenor.com/file.gif",
      "https://media.tenor.com.invalid/file.gif",
      "https://tenor.com@localhost/view/file",
      "https://127.0.0.1/test.gif",
      "https://media.tenor.com/../file.gif",
      "https://media.tenor.com/%2E%2e/file.gif",
      "https://media.tenor.com/%252e%252e/file.gif",
      "https://cdn.discordapp.com/ephemeral-attachments/1/2/file.gif",
      "https://cdn.discordapp.com/attachments/1/2/file.gif?HM=test",
      "https://media.discordapp.net/attachments/1/2/file.gif?is=1",
      "https://media.discordapp.net/attachments/1/2/file.gif?%68m=test",
      "https://media.discordapp.net/attachments/1/2/file.gif?token=test",
      "https://media.discordapp.net/attachments/1/2/file.gif?signature=test",
   ] {
      invalid.push(Some(Input {
         url: url.into(),
         ..gif("invalid")
      }));
   }
   invalid.push(Some(Input {
      src: gif("a-page-is-not-media").url,
      ..gif("invalid")
   }));
   invalid.push(Some(gif(&"a".repeat(MAX_URL))));
   invalid.push(Some(Input { width: 0, ..gif("zero") }));
   invalid.push(Some(Input { height: 16_385, ..gif("large") }));
   invalid.push(Some(Input { format: 3, ..gif("other") }));
   for batch in invalid.chunks(BATCH) {
      let (result, trace) = run(batch, || true, [], Err(Error::Unconfirmed));
      assert_eq!(result, Ok(vec![Status::Unsupported; batch.len()]));
      assert_eq!(trace.reads, 0);
      assert!(trace.patch.is_none());
   }
   let many: Vec<_> = (0..=BATCH).map(|_| Some(gif("valid"))).collect();
   for batch in [&many[..0], &many[..]] {
      let (result, trace) = run(batch, || true, [], Err(Error::Unconfirmed));
      assert_eq!(result, Err(Error::Unreadable));
      assert_eq!(trace.reads, 0);
      assert!(trace.patch.is_none());
   }
   let (result, trace) = run(
      &many[..BATCH],
      || true,
      [settings(1, &section(&[(&gif("valid"), 1)]))],
      Err(Error::Unconfirmed),
   );
   assert_eq!(result, Ok(vec![Status::Present; BATCH]));
   assert_eq!(trace.reads, 1);
   assert!(trace.patch.is_none());
}

#[test]
fn malformed_json_inputs_are_not_coerced() {
   for text in [
      r#"{"url":"x","src":"y","width":1,"height":1,"format":1,"order":9}"#,
      r#"{"url":"x","src":"y","width":-1,"height":1,"format":1}"#,
      r#"{"url":"x","src":"y","width":1,"height":"1","format":1}"#,
      r#"{"url":"x","src":"y","width":1,"height":1}"#,
   ] {
      assert!(serde_json::from_str::<Input>(text).is_err());
   }
}

#[test]
fn ambiguous_versions_or_map_entries_abort_the_merge() {
   for data in [
      &[][..],
      &[10, 0],
      &[10, 4, 24, 1, 24, 2],
      &[10, 2, 24, 1, 10, 2, 24, 2],
      &[10, 6, 24, 128, 128, 128, 128, 16],
      &[10, 2, 24, 1, 18, 0, 18, 0],
      &[10, 2, 24, 1, 18, 4, 1],
      &[10, 2, 24, 1, 16, 1],
   ] {
      assert!(parse(data).is_none());
   }
   for pair in [
      &[10, 1, b'k'][..],
      &[18, 0],
      &[10, 0, 18, 0],
      &[10, 1, 0xFF, 18, 0],
      &[10, 1, b'k', 10, 1, b'k', 18, 0],
      &[10, 1, b'k', 18, 0, 18, 0],
      &[10, 1, b'k', 18, 1, 0x80],
   ] {
      let mut bad = Vec::new();
      bytes(&mut bad, 1, pair);
      assert!(parse(&raw(1, &bad)).is_none());
   }
   let duplicate = section(&[(&gif("same"), 1), (&gif("same"), 2)]);
   let (result, trace) = run(
      &[Some(gif("new"))],
      || true,
      [settings(1, &duplicate)],
      Ok(reply(b"{}")),
   );
   assert_eq!(result, Err(Error::Unreadable));
   assert!(trace.patch.is_none());
}

#[test]
fn section_size_and_order_checks_never_drop_an_existing_favorite() {
   let before = section(&[(&gif("last"), u32::MAX)]);
   let full = parse(&raw(1, &before)).unwrap();
   let (result, patch) = full.plan(&[Some(gif("last")), Some(gif("extra"))]);
   assert_eq!(result, [Status::Present, Status::Unsupported]);
   assert!(patch.is_none());

   let single = section(&[(&gif("fits"), 1)]);
   // The padding field has a one-byte key and a three-byte length.
   let mut padded = Vec::new();
   bytes(&mut padded, 7, &vec![0; MAX_SECTION - single.len() - 4]);
   assert_eq!(padded.len() + single.len(), MAX_SECTION);
   let near_limit = parse(&raw(2, &padded)).unwrap();
   let (result, patch) = near_limit.plan(&[Some(gif("too-large")), Some(gif("fits"))]);
   assert_eq!(result, [Status::Unsupported, Status::Added]);
   assert!(patch.is_some());
   padded.extend(single);
   let full = parse(&raw(3, &padded)).unwrap();
   let (result, patch) = full.plan(&[Some(gif("extra"))]);
   assert_eq!(result, [Status::Unsupported]);
   assert!(patch.is_none());
   number(&mut padded, 5, 1);
   assert!(parse(&raw(4, &padded)).is_none());
}

#[test]
fn server_conflicts_and_transport_errors_never_retry_the_patch() {
   for (ack, error) in [
      (Ok(reply(br#"{"out_of_date":true}"#)), Error::Conflict),
      (Ok(Response { status: 429, ..reply(b"{}") }), Error::Unconfirmed),
      (Ok(reply(b"bad json")), Error::Unconfirmed),
      (Err(Error::Unconfirmed), Error::Unconfirmed),
   ] {
      let (result, trace) = run(&[Some(gif("new"))], || true, [settings(1, &[])], ack);
      assert_eq!(result, Err(error));
      assert_eq!(trace.reads, 1);
      assert!(trace.patch.is_some());
   }
   for (first, error) in [
      (reply(br#"{"settings":"!"}"#), Error::Unreadable),
      (reply(b"{}"), Error::Unreadable),
      (reply(br#"{"out_of_date":true}"#), Error::Conflict),
      (reply(&vec![0; MAX_BASE64 + 4097]), Error::Unconfirmed),
      (Response { status: 503, ..reply(b"{}") }, Error::Unconfirmed),
   ] {
      let (result, trace) = run(&[Some(gif("new"))], || true, [first], Ok(reply(b"{}")));
      assert_eq!(result, Err(error));
      assert!(trace.patch.is_none());
   }
}

#[test]
fn cancellation_before_dispatch_and_lost_confirmation_are_distinct() {
   let saved = section(&[(&gif("new"), 1)]);
   for (stop, reads, sent, error) in [
      (1, 0, false, Error::Cancelled),
      (2, 1, false, Error::Cancelled),
      (3, 1, true, Error::Unconfirmed),
      (4, 2, true, Error::Unconfirmed),
   ] {
      let checks = Cell::new(0);
      let (result, trace) = run(
         &[Some(gif("new"))],
         || {
            checks.set(checks.get() + 1);
            checks.get() < stop
         },
         [settings(1, &[]), settings(2, &saved)],
         Ok(reply(b"{}")),
      );
      assert_eq!(result, Err(error));
      assert_eq!(trace.reads, reads);
      assert_eq!(trace.patch.is_some(), sent);
   }
}

#[test]
fn confirmation_requires_a_newer_version_old_urls_and_matching_saved_media() {
   let old = gif("old");
   let before = section(&[(&old, 1)]);
   let complete = section(&[(&old, 1), (&gif("new"), 2)]);
   let modified = |input: Input| section(&[(&old, 1), (&input, 2)]);
   for (version, after) in [
      (41, complete.clone()),
      (42, complete),
      (43, before.clone()),
      (43, section(&[(&gif("new"), 2)])),
      (43, modified(gif("new-suffix"))),
      (43, modified(Input { src: gif("different").src, ..gif("new") })),
      (43, modified(Input { width: 321, ..gif("new") })),
      (43, modified(Input { height: 181, ..gif("new") })),
      (43, modified(Input { format: 2, ..gif("new") })),
   ] {
      let (result, trace) = run(
         &[Some(gif("new"))],
         || true,
         [settings(42, &before), settings(version, &after)],
         Ok(reply(b"{}")),
      );
      assert_eq!(result, Err(Error::Unconfirmed));
      assert_eq!(trace.reads, 2);
      assert!(trace.patch.is_some());
   }
}
