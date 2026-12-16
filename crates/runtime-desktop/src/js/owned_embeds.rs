//! Opt-in native menu operations on the foreground user's own message previews.

use std::{
   path::PathBuf,
   sync::{Arc, atomic::{AtomicBool, Ordering}},
   time::{Duration, Instant},
};

use phoenix_runtime::{
   Here,
   discord::ForegroundSession,
   fetch::Response,
   js::granted,
   permissions::{Permission, Permissions},
   store::{self, Cell, SessionSelection},
};
use rquickjs::Ctx;
use serde::Deserialize;

use super::{Desktop, current_place::{canonical, verified_place}};

const SUPPRESS: u64 = 1 << 2;
const INELIGIBLE: u64 = (1 << 3) | (1 << 6) | (1 << 7) | (1 << 13) | (1 << 14) | (1 << 15);
const MAX_MESSAGE_BYTES: usize = 262_144;
const MENU_LIFETIME: Duration = Duration::from_secs(30);
const PRESS_LIFETIME: Duration = Duration::from_secs(8);
static PENDING: AtomicBool = AtomicBool::new(false);

struct Pending;

impl Pending {
   fn acquire() -> Option<Self> {
      PENDING.compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed).ok().map(|_| Self)
   }
}

impl Drop for Pending {
   fn drop(&mut self) { PENDING.store(false, Ordering::Release); }
}

const CACHE: &str = "SELECT CASE WHEN length(CAST(m.v AS BLOB)) <= 262144 THEN CAST(m.v AS TEXT) END AS doc \
  FROM messages AS m JOIN channels AS c ON c.k = ?2 WHERE m.k = ?1 \
  AND CASE WHEN length(CAST(c.v AS BLOB)) <= 262144 AND json_valid(CAST(c.v AS TEXT)) \
  THEN json_type(CAST(c.v AS TEXT), '$.type') = 'integer' \
  AND json_extract(CAST(c.v AS TEXT), '$.type') IN (0, 1, 3) \
  AND coalesce(json_type(CAST(c.v AS TEXT), '$.hidden'), 'null') IN ('false', 'null') \
  AND coalesce(json_type(CAST(c.v AS TEXT), '$.unavailable'), 'null') IN ('false', 'null') \
  AND coalesce(json_type(CAST(c.v AS TEXT), '$.deleted_at'), 'null') = 'null' END LIMIT 2";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Direction { Hide, Show }

impl Direction {
   pub(super) const fn label(self) -> &'static str {
      match self {
         Self::Hide => "Hide link previews",
         Self::Show => "Show link previews",
      }
   }

   fn expected(self, flags: u64) -> bool { (flags & SUPPRESS != 0) == (self == Self::Show) }

   fn apply(self, flags: u64) -> u64 {
      match self { Self::Hide => flags | SUPPRESS, Self::Show => flags & !SUPPRESS }
   }
}

#[derive(Clone)]
pub(super) struct Registration {
   pub(super) direction: Direction,
   pub(super) grant: Arc<Permissions>,
   pub(super) live: Arc<AtomicBool>,
}

impl Registration {
   pub(super) fn allowed(&self, ctx: &Ctx<'_>, owner: &str) -> bool {
      self.live.load(Ordering::Acquire)
         && self.grant.allows(Permission::DiscordRead) && self.grant.allows(Permission::DiscordWrite)
         && granted(ctx, owner).is_some_and(|grant| Arc::ptr_eq(&grant, &self.grant))
   }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Target { account: u64, channel: u64, guild: Option<u64>, message: u64 }

#[derive(Clone, Copy)]
struct Snapshot { flags: u64, has_embeds: bool }

impl Snapshot {
   fn eligible(self, direction: Direction) -> bool {
      (self.flags & INELIGIBLE == 0) && direction.expected(self.flags)
         && (direction == Direction::Show || self.has_embeds)
   }
}

fn snapshot(body: &[u8], target: Target, require_flags: bool) -> Option<Snapshot> {
   use serde::de::IgnoredAny;

   #[derive(Deserialize)]
   struct Author<'a> { id: &'a str, #[serde(default)] bot: bool }

   #[derive(Deserialize)]
   struct Message<'a> {
      id: &'a str,
      channel_id: &'a str,
      guild_id: Option<&'a str>,
      #[serde(borrow)]
      author: Author<'a>,
      #[serde(rename = "type")]
      kind: u8,
      flags: Option<u64>,
      webhook_id: Option<IgnoredAny>,
      #[serde(default)]
      embeds: Vec<IgnoredAny>,
      #[serde(default)]
      message_snapshots: Vec<IgnoredAny>,
      #[serde(default)]
      deleted: bool,
      #[serde(default)]
      redacted: bool,
      #[serde(default)]
      hidden: bool,
      deleted_at: Option<IgnoredAny>,
   }

   if body.len() > MAX_MESSAGE_BYTES { return None; }
   let message: Message<'_> = serde_json::from_slice(body).ok()?;
   if canonical(message.id) != Some(target.message) || canonical(message.channel_id) != Some(target.channel)
      || message.guild_id.is_some_and(|guild| canonical(guild) != target.guild || target.guild.is_none())
      || canonical(message.author.id) != Some(target.account) || message.author.bot || message.webhook_id.is_some()
      || !matches!(message.kind, 0 | 19) || !message.message_snapshots.is_empty()
      || message.deleted || message.redacted || message.hidden || message.deleted_at.is_some()
      || require_flags && message.flags.is_none()
   {
      return None;
   }
   Some(Snapshot { flags: message.flags.unwrap_or_default(), has_embeds: !message.embeds.is_empty() })
}

#[derive(Clone, Debug)]
pub(crate) struct MenuPress {
   action: u64,
   files: PathBuf,
   selection: SessionSelection,
   target: Target,
   expires: Instant,
   unused: Arc<AtomicBool>,
}

impl MenuPress {
   pub(super) fn issue(action: u64, message: u64, channel: u64, direction: Direction) -> Option<Self> {
      if message == 0 || channel == 0 { return None; }
      let files = phoenix_runtime::state()?.files_dir();
      let (selection, place) = verified_place(&files)?;
      if place.channel.as_deref().and_then(canonical) != Some(channel) { return None; }
      let guild = place.guild.as_deref().and_then(canonical);
      let account = selection.account;
      let db = files.join("store").join(account.to_string()).join("cache.sqlite");
      let message_key = format!("{channel:020}:{message:020}");
      let channel_key = format!("{:020}:{channel:020}", guild.unwrap_or_default());
      let target = Target { account, channel, guild, message };
      let docs = store::sqlite_without_wait(&db, CACHE, &[message_key, channel_key]).ok()?;
      let [row] = docs.rows.as_slice() else { return None; };
      let [Cell::Text(doc)] = row.as_slice() else { return None; };
      let press = Self {
         action, files, selection, target, expires: Instant::now() + MENU_LIFETIME,
         unused: Arc::new(AtomicBool::new(true)),
      };
      (snapshot(doc.as_bytes(), target, false)?.eligible(direction) && press.place_is_current()).then_some(press)
   }

   pub(crate) fn still_issued(&self) -> bool { Instant::now() < self.expires }

   pub(crate) fn can_render(&self) -> bool {
      self.still_issued() && self.unused.load(Ordering::Acquire)
   }

   pub(crate) fn same_scope(&self, next: &Self) -> bool {
      self.action == next.action && self.target == next.target && self.files == next.files
         && self.selection == next.selection
   }

   /// Several native items rendered for this row may carry the same lease.
   pub(crate) fn authorize_click(&self) -> bool {
      self.still_issued() && self.unused.swap(false, Ordering::AcqRel)
   }

   pub(crate) fn revoke(&self) { self.unused.store(false, Ordering::Release); }

   fn place_is_current(&self) -> bool {
      verified_place(&self.files).is_some_and(|(selection, place)| self.matches_place(&selection, &place))
   }

   fn matches_place(&self, selection: &SessionSelection, place: &Here) -> bool {
      *selection == self.selection
         && place.channel.as_deref().and_then(canonical) == Some(self.target.channel)
         && place.guild.as_deref().and_then(canonical) == self.target.guild
   }

   pub(super) fn claim(self, action: u64, registration: &Registration) -> Option<Edit> {
      if action != self.action || !self.still_issued() || !self.place_is_current() { return None; }
      let session = crate::discord::foreground_session(self.target.account)?;
      (session.selection == self.selection && self.still_issued()).then_some(Edit {
         press: self, session, direction: registration.direction, live: Arc::clone(&registration.live),
         deadline: Instant::now() + PRESS_LIFETIME,
      })
   }
}

#[derive(Clone)]
pub(crate) struct Edit {
   press: MenuPress,
   pub(crate) session: ForegroundSession,
   direction: Direction,
   live: Arc<AtomicBool>,
   deadline: Instant,
}

impl Edit {
   pub(crate) fn current(&self) -> bool {
      self.live.load(Ordering::Acquire) && Instant::now() < self.deadline
         && self.press.place_is_current()
         && crate::discord::foreground_session(self.press.target.account).as_ref() == Some(&self.session)
         && self.live.load(Ordering::Acquire) && Instant::now() < self.deadline
   }

   pub(super) fn run(&self) -> Outcome {
      apply(self.press.target, self.direction, || self.current(), |request| {
         crate::discord::send_owned_embed_request(self, request)
      })
   }
}

/// A request can only be constructed here, for the verified target and flag envelope.
pub(crate) struct Request { path: String, flags: Option<u64> }

impl Request {
   pub(crate) fn transport(self) -> (String, Option<Vec<u8>>) {
      (self.path, self.flags.map(|flags| format!("{{\"flags\":{flags}}}").into_bytes()))
   }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Outcome { Updated, Stale, Refused, Unavailable, Unconfirmed }

impl Outcome {
   const fn name(self, direction: Direction) -> &'static str {
      match self {
         Self::Updated => match direction { Direction::Hide => "hidden", Direction::Show => "shown" },
         Self::Stale => "stale",
         Self::Refused => "refused",
         Self::Unavailable => "unavailable",
         Self::Unconfirmed => "unconfirmed",
      }
   }
}

pub(super) fn dispatch(ctx: &Ctx<'_>, action: u64, press: MenuPress) {
   let Some((owner, registration)) = ctx.userdata::<Desktop<'_>>().and_then(|registry| {
      let actions = registry.actions.borrow();
      let row = actions.iter().find(|row| row.id == action)?;
      Some((row.plugin.clone(), row.owned_embeds.clone()?))
   }) else { return; };
   if !registration.allowed(ctx, &owner) { return; }
   let Some(edit) = press.claim(action, &registration) else { return; };
   let Some(pending) = Pending::acquire() else { return; };
   if let Err(error) = std::thread::Builder::new().name("sunbird-own-embed-visibility".to_owned()).spawn(move || {
      let _pending = pending;
      let result = edit.run();
      let Some(engine) = phoenix_runtime::engine() else { return; };
      engine.with(|ctx| {
         if !registration.allowed(&ctx, &owner) || !edit.current() { return; }
         let callback = ctx.userdata::<Desktop<'_>>().and_then(|registry| {
            registry.actions.borrow().iter().find(|row| row.id == action && row.plugin == owner)
               .map(|row| row.on_press.clone())
         });
         if let Some(callback) = callback {
            use rquickjs::CatchResultExt;
            if callback.call::<_, rquickjs::Value<'_>>((result.name(registration.direction),)).catch(&ctx).is_err() {
               log::warn!("[{owner}] Own link preview result callback failed");
            }
         }
      });
   }) {
      log::warn!("Starting the own link preview worker failed: {error}");
   }
}

fn apply(
   target: Target, direction: Direction, current: impl Fn() -> bool,
   mut send: impl FnMut(Request) -> (Option<Response>, bool),
) -> Outcome {
   if !current() { return Outcome::Stale; }
   let path = format!("/channels/{}/messages/{}", target.channel, target.message);
   let (checked, _) = send(Request { path: path.clone(), flags: None });
   if !current() { return Outcome::Stale; }
   let Some(checked) = checked else { return Outcome::Unavailable; };
   if matches!(checked.status, 401 | 403 | 404) { return Outcome::Refused; }
   if checked.status != 200 { return Outcome::Unavailable; }
   let Some(observed) = snapshot(&checked.body, target, true).filter(|item| item.eligible(direction)) else {
      return Outcome::Stale;
   };
   let flags = direction.apply(observed.flags);
   if !current() { return Outcome::Stale; }
   let (response, claimed) = send(Request { path, flags: Some(flags) });
   if !claimed { return if current() { Outcome::Unavailable } else { Outcome::Stale }; }
   if !current() { return Outcome::Unconfirmed; }
   let Some(response) = response else { return Outcome::Unconfirmed; };
   match response.status {
      200 if snapshot(&response.body, target, true).is_some_and(|item| item.flags == flags) => Outcome::Updated,
      400 | 401 | 403 | 404 | 429 => Outcome::Refused,
      _ => Outcome::Unconfirmed,
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use serde_json::{Value, json};
   use std::cell::Cell as Latch;

   const TARGET: Target = Target { account: 42, channel: 43, guild: Some(44), message: 45 };
   const PATH: &str = "/channels/43/messages/45";
   const OTHER_BITS: u64 = (1 << 12) | (1 << 59);

   fn message(flags: u64) -> Value {
      json!({"id":"45", "channel_id":"43", "guild_id":"44", "type":0,
         "author":{"id":"42"}, "flags":flags, "embeds":[{}], "attachments":[{"id":"51"}]})
   }

   fn reply(status: i32, body: Value) -> Option<Response> {
      Some(Response { status, headers: Vec::new(), body: serde_json::to_vec(&body).unwrap() })
   }

   #[test]
   fn updates_only_the_suppression_bit_with_one_exact_read_and_edit() {
      for (direction, before, after) in [(Direction::Hide, OTHER_BITS, OTHER_BITS | SUPPRESS), (Direction::Show, OTHER_BITS | SUPPRESS, OTHER_BITS)] {
         let mut calls = Vec::new();
         let outcome = apply(TARGET, direction, || true, |request| {
            let (path, body) = request.transport();
            calls.push((path, body.map(|bytes| serde_json::from_slice::<Value>(&bytes).unwrap())));
            let mut payload = message(if calls.len() == 1 { before } else { after });
            if direction == Direction::Show && calls.len() == 1 { payload["embeds"] = json!([]); }
            (reply(200, payload), true)
         });
         assert_eq!(calls, [(PATH.to_owned(), None), (PATH.to_owned(), Some(json!({"flags":after})))]);
         assert_eq!(outcome, Outcome::Updated);
      }
   }

   #[test]
   fn never_edits_messages_that_are_stale_inaccessible_or_not_ours() {
      let variants = [
         (200, "id", json!("80")), (200, "channel_id", json!("80")), (200, "guild_id", json!("80")),
         (200, "author", json!({"id":"80"})), (200, "author", json!({"id":"42", "bot":true})),
         (200, "flags", json!(SUPPRESS)), (200, "flags", json!(1 << 15)), (200, "flags", Value::Null),
         (200, "embeds", json!([])), (200, "webhook_id", json!("80")), (200, "type", json!(6)),
         (200, "hidden", json!(true)), (200, "message_snapshots", json!([{}])),
         (403, "flags", json!(0)), (404, "flags", json!(0)),
      ];
      for (status, field, value) in variants {
         let mut payload = message(0);
         payload[field] = value;
         let outcome = apply(TARGET, Direction::Hide, || true, |request| {
            assert_eq!(request.transport(), (PATH.to_owned(), None));
            (reply(status, payload.clone()), true)
         });
         assert_eq!(outcome, if status == 200 { Outcome::Stale } else { Outcome::Refused }, "field {field}");
      }
   }

   #[test]
   fn scope_changes_around_dispatch_fail_closed_and_never_retry() {
      for (revoked_after, expected) in [(0, Outcome::Stale), (1, Outcome::Stale), (2, Outcome::Unconfirmed)] {
         let live = Latch::new(revoked_after != 0);
         let mut calls = 0;
         let outcome = apply(TARGET, Direction::Hide, || live.get(), |request| {
            calls += 1;
            assert_eq!(request.flags.is_some(), calls == 2);
            if calls == revoked_after { live.set(false); }
            (reply(200, message(0)), true)
         });
         assert_eq!((outcome, calls), (expected, revoked_after));
      }

      for (confirmed, outcome) in [(false, Outcome::Unavailable), (true, Outcome::Unconfirmed)] {
         let mut count = 0;
         assert_eq!(apply(TARGET, Direction::Hide, || true, |request| {
            count += 1;
            if request.flags.is_some() { (None, confirmed) } else { (reply(200, message(0)), true) }
         }), outcome);
         assert_eq!(count, 2);
      }
   }

   #[test]
   fn a_success_status_must_still_confirm_the_exact_owner_message_and_flags() {
      let mut wrong = message(SUPPRESS);
      wrong["id"] = json!("80");
      for reply_doc in [message(0), wrong, message(SUPPRESS | (1 << 12))] {
         let result = apply(TARGET, Direction::Hide, || true, |request| {
            if request.flags.is_some() { (reply(200, reply_doc.clone()), true) }
            else { (reply(200, message(0)), true) }
         });
         assert_eq!(result, Outcome::Unconfirmed);
      }
   }

   #[test]
   fn an_issued_row_cannot_adopt_another_place_account_or_session_revision() {
      use std::fs;

      let files = std::env::temp_dir().join(format!("sunbird-own-embeds-scope-{}", std::process::id()));
      fs::create_dir(&files).unwrap();
      let record = files.join("session.json");
      let write_selection = |account: u64, step: &str| {
         fs::write(&record, format!(r#"{{"user_id":"{account}","fixture":"{step}"}}"#)).unwrap();
         store::session_selection(&files).unwrap()
      };
      let first = write_selection(TARGET.account, "first");
      let mut press = MenuPress {
         action: 11, files: files.clone(), selection: first.clone(), target: TARGET,
         expires: Instant::now() + MENU_LIFETIME,
         unused: Arc::new(AtomicBool::new(true)),
      };
      let mut place = Here { channel: Some("43".to_owned()), guild: Some("44".to_owned()), me: Some("42".to_owned()) };
      assert!(press.still_issued());
      assert!(press.matches_place(&first, &place));
      place.channel = Some("80".to_owned());
      assert!(!press.matches_place(&first, &place));
      place.channel = Some("43".to_owned());
      assert!(!press.matches_place(&write_selection(81, "other account"), &place));
      assert!(!press.matches_place(&write_selection(TARGET.account, "returned to first account"), &place));
      let repainted = press.clone();
      assert!(press.authorize_click());
      assert!(press.still_issued());
      assert!(!repainted.authorize_click());
      assert!(!repainted.can_render());
      press.expires = Instant::now();
      assert!(!press.still_issued());
      fs::remove_file(record).unwrap();
      fs::remove_dir(files).unwrap();
   }
}
