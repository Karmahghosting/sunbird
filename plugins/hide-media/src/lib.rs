//! Hides attachments, link previews and stickers until asked for, taking them
//! off messages before Discord stores them so they are never downloaded.

use std::{
   cell::{
      Cell,
      RefCell,
   },
   collections::{
      HashMap,
      HashSet,
      VecDeque,
   },
};

use exports::sunbird::plugin::rewrite_handler::Verdict;
use sunbird::plugin::{
   discord::{
      self,
      Interceptor,
      Method,
      Request,
      Response,
      Route,
   },
   discord_write::intercept_responses,
   entities::{
      Body,
      Message,
   },
   gateway::{
      Filter,
      Payload,
      Subscription,
   },
   host::{
      current_user,
      defer,
      now,
      running_on,
      sleep,
   },
   json::{
      Kind as JsonKind,
      Value,
   },
   log::{
      Level,
      write,
   },
   rewrite::{
      ApplyError,
      apply,
      intercept,
   },
   storage,
   stores::{
      self,
      drawn_message,
      held,
      sql,
   },
   types::{
      Icon,
      Platform,
   },
   ui::{
      Action,
      Choice as Row,
      ClickSpot,
      clicked_on,
      Decorator,
      MediaAction,
      MessageAction,
      Mounted,
      Piece,
      Rendered,
      add_media_action,
      add_message_action,
      add_message_click,
      decorate,
   },
};
use sunbird_sdk::{
   Api,
   Decoration,
   Event,
};

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "hideAutomatically",
      title = "Hide automatically",
      description = "Hide the media of every new message. Off, only messages you hide from their \
                     menu stay hidden",
      default = true
   )]
   automatic:   bool,
   #[setting(
      key = "attachments",
      title = "Attachments",
      description = "Hide uploaded files, images and videos",
      default = true
   )]
   attachments: bool,
   #[setting(
      key = "previews",
      title = "Link previews",
      description = "Hide the previews under links, embeds included",
      default = true
   )]
   previews:    bool,
   #[setting(
      key = "stickers",
      title = "Stickers",
      description = "Hide stickers",
      default = true
   )]
   stickers:    bool,
   #[setting(
      key = "ignoreOwnMessages",
      title = "Ignore your own messages",
      description = "Leave the media of messages you sent",
      default = false
   )]
   ignore_own:  bool,
   #[setting(
      key = "clickToShow",
      title = "Click to show",
      description = "A click on the note under a hidden message shows its media, on phones a \
                     tap on the message. Off, use Show media in the message menu, and links in \
                     hidden messages open as usual",
      default = true
   )]
   click:       bool,
}

const SHOW: u32 = 1;
const HIDE: u32 = 2;
/// The Hide media button on the media itself.
const MEDIA: u32 = 8;
/// `deferred` tag: show the media of a clicked message.
const CLICK: u32 = 3;
/// `deferred` tag: forget the oldest hidden messages no account's cache holds.
const TRIM: u32 = 4;
const DRAW: u32 = 5;
const RECHECK: u32 = 6;
/// `deferred` tag: save the records a gateway handler changed.
const SAVE: u32 = 7;
/// Phoenix took 2.3 s to flush a new attachment to SQLite on Linux.
// ponytail: one rescan after a fixed wait, since no plugin API says when
// Phoenix flushed its cache. A message from before `init` that reaches SQLite
// later and is never drawn keeps its media until the next start; a flush
// notice from the runtime would replace this.
const CACHE_FLUSH_MS: u32 = 3_500;
/// Media kept to put back without asking Discord again.
const MAX_SAVED: usize = 512;
/// Messages remembered at most. Past it new media stay visible until [`trim`]
/// makes room, so no hidden message loses its way back.
const MAX_REMEMBERED: usize = 4096;
/// Remembered messages past which [`trim`] looks for some to forget.
const TRIM_FROM: usize = MAX_REMEMBERED - 512;
/// The oldest hidden messages [`trim`] asks about at once.
const TRIM_BATCH: usize = 512;
/// How long [`trim`] waits before asking again when nothing new came in.
const TRIM_EVERY_MS: u64 = 60_000;
/// Cached messages [`cleanse`] reads per query.
const CLEANSE_BATCH: usize = 64;
/// Discord runs every submitted update ahead of its next real event, so a
/// large group at start delays the confirmations of messages being sent.
const APPLY_GROUP: usize = 8;
const RECORDS_KEY: &str = "records";
const SNAPSHOTS: &str = "message_snapshots";

thread_local! {
   static RECORDS: RefCell<Records> = RefCell::new(Records::default());
   static SAVED: RefCell<Saved> = RefCell::new(Saved::default());
   /// Messages whose Hide or Show is on its way to Phoenix, with which one,
   /// so a second ask adds nothing and Discord's copies follow it meanwhile.
   static BUSY: RefCell<HashMap<u64, Pending>> = RefCell::new(HashMap::new());
   static TRIMMING: Cell<bool> = const { Cell::new(false) };
   static SAVING: Cell<bool> = const { Cell::new(false) };
   /// The record count and time of the last [`trim`].
   static TRIMMED: Cell<(usize, u64)> = const { Cell::new((0, 0)) };
   /// Set once the user was told new media stay visible for lack of room.
   static FULL_TOLD: Cell<bool> = const { Cell::new(false) };
   /// A settings change supersedes work started under the old settings.
   static CLEANSES: Cell<u64> = const { Cell::new(0) };
   /// How many [`cleanse`]s run, so messages Discord sends meanwhile are noted.
   static CLEANSING: Cell<u32> = const { Cell::new(0) };
   /// Live deliveries and successful Hides supersede even a cache lookup
   /// that starts later: SQLite can still have the previous copy.
   static TOUCHED: RefCell<HashSet<u64>> = RefCell::new(HashSet::new());
   static DRAWING: RefCell<HashSet<u64>> = RefCell::new(HashSet::new());
   /// The last record the previous [`trim`] asked about, so the next one goes
   /// on after it.
   static TRIM_AFTER: Cell<Option<u64>> = const { Cell::new(None) };
   static DECORATOR: RefCell<Option<Decorator>> = const { RefCell::new(None) };
   static HOOKS: RefCell<Vec<Subscription>> = const { RefCell::new(Vec::new()) };
   static RESPONSES: RefCell<Vec<Interceptor>> = const { RefCell::new(Vec::new()) };
   static ACTIONS: RefCell<Vec<Action>> = const { RefCell::new(Vec::new()) };
   static MEDIA_BUTTON: RefCell<Option<MediaAction>> = const { RefCell::new(None) };
   static CLICKS: RefCell<Option<Mounted>> = const { RefCell::new(None) };
   /// Clicked hidden messages, until `deferred` shows their media.
   static CLICKED: RefCell<HashMap<u64, Message>> = RefCell::new(HashMap::new());
}

/// A kind of media the plugin hides.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
   Attachments = 1,
   Previews    = 2,
   Stickers    = 4,
}

type Kinds = u8;

impl Kind {
   const ALL: [Self; 3] = [Self::Attachments, Self::Previews, Self::Stickers];

   /// The message JSON key holding it.
   const fn key(self) -> &'static str {
      match self {
         Self::Attachments => "attachments",
         Self::Previews => "embeds",
         Self::Stickers => "sticker_items",
      }
   }

   /// Its name in a remembered message.
   const fn name(self) -> &'static str {
      match self {
         Self::Attachments => "attachments",
         Self::Previews => "previews",
         Self::Stickers => "stickers",
      }
   }

   fn matching(has: impl Fn(Self) -> bool) -> Kinds {
      Self::ALL
         .into_iter()
         .filter(|kind| has(*kind))
         .fold(0, |bits, kind| bits | kind as Kinds)
   }

   fn in_set(bits: Kinds) -> impl Iterator<Item = Self> {
      Self::ALL
         .into_iter()
         .filter(move |kind| bits & *kind as Kinds != 0)
   }
}

impl Options {
   fn hidden(&self) -> Kinds {
      Kind::matching(|kind| {
         match kind {
            Kind::Attachments => self.attachments,
            Kind::Previews => self.previews,
            Kind::Stickers => self.stickers,
         }
      })
   }
}

/// What the user asked of a message.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Choice {
   Hide,
   Show,
}

/// What the plugin knows of one message.
#[derive(Clone, Copy, Default)]
struct Record {
   choice:    Option<Choice>,
   /// The kinds the plugin took off the message itself, which Phoenix holds
   /// it without as far as the plugin knows.
   taken:     Kinds,
   /// The kinds it took off the messages this one forwards.
   forwarded: Kinds,
   /// When it last changed or Discord last sent it, so an answer that
   /// took a while can tell it is out of date. Not saved.
   revision:  u64,
}

impl Record {
   const fn worth_keeping(self) -> bool {
      self.choice.is_some() || self.holds_media()
   }

   /// Whether media the plugin took off still need their way back.
   const fn holds_media(self) -> bool {
      self.taken | self.forwarded != 0
   }

   fn to_json(self, id: u64) -> String {
      let choice = match self.choice {
         Some(Choice::Hide) => "\"hide\"",
         Some(Choice::Show) => "\"show\"",
         None => "null",
      };
      let kinds = Kind::ALL
         .iter()
         .map(|kind| format!("\"{}\":{}", kind.name(), self.taken & *kind as Kinds != 0))
         .collect::<Vec<_>>()
         .join(",");
      let forwarded = Kind::in_set(self.forwarded)
         .map(|kind| format!("\"{}\"", kind.name()))
         .collect::<Vec<_>>()
         .join(",");
      format!("{{\"id\":\"{id}\",\"choice\":{choice},{kinds},\"forwarded\":[{forwarded}]}}")
   }

   fn from_json(item: &Value) -> Option<(u64, Self)> {
      let id = item.get("id")?.unsigned().filter(|id| *id != 0)?;
      let choice = match item
         .get("choice")
         .and_then(|choice| choice.text())
         .as_deref()
      {
         Some("hide") => Some(Choice::Hide),
         Some("show") => Some(Choice::Show),
         _ => None,
      };
      let taken = Kind::matching(|kind| {
         item
            .get(kind.name())
            .and_then(|taken| taken.boolean())
            .unwrap_or(false)
      });
      // Early records counted local and forwarded media together.
      let forwarded = item.get("forwarded").map_or(taken, |list| {
         let names = list
            .items()
            .iter()
            .filter_map(Value::text)
            .collect::<Vec<_>>();
         Kind::matching(|kind| names.iter().any(|name| name == kind.name()))
      });
      Some((id, Self {
         choice,
         taken,
         forwarded,
         revision: 0,
      }))
   }

   /// 1.0.0 saved the choice in bits 0 and 1, presence in bit 2 and
   /// removal in bit 3. It did not say which kinds were removed.
   fn legacy(id: u64, flags: u64) -> Option<(u64, Self)> {
      if id == 0 || flags > 15 {
         return None;
      }
      let choice = match flags & 3 {
         0 => None,
         1 => Some(Choice::Hide),
         2 => Some(Choice::Show),
         _ => return None,
      };
      let taken = Kind::matching(|_| flags & 8 != 0);
      let record = Self {
         choice,
         taken,
         forwarded: taken,
         revision: 0,
      };
      Some((id, record))
   }
}

/// The messages the plugin knows something of, saved as one value so a choice
/// and its outcome are never split, the oldest first.
#[derive(Default)]
struct Records {
   order: VecDeque<u64>,
   by_id: HashMap<u64, Record>,
   clock: u64,
}

impl Records {
   fn load(&mut self) {
      if let Some(text) = storage::get(RECORDS_KEY) {
         self.read(&text, Record::from_json);
         return;
      }
      if let Some(text) = storage::get("messages") {
         self.read(&text, |item| {
            let pair = item.items();
            let [id, flags] = pair.as_slice() else {
               return None;
            };
            Record::legacy(id.unsigned()?, flags.unsigned()?)
         });
      } else {
         // The first builds used two lists of ids instead of flag pairs.
         for (key, flags) in [("shown", 2), ("hidden", 9)] {
            if let Some(text) = storage::get(key) {
               self.read(&text, |id| Record::legacy(id.unsigned()?, flags));
            }
         }
      }
      // Keep the original keys intact, including any entries we couldn't read.
      if !self.order.is_empty() {
         self.save();
      }
   }

   fn read(&mut self, text: &str, parse: impl Fn(&Value) -> Option<(u64, Record)>) {
      let Some(list) = Value::parse(text).filter(|list| list.kind() == JsonKind::Array) else {
         write(
            Level::Warn,
            "hide-media: the remembered messages are not an array",
         );
         return;
      };
      let mut broken = 0;
      for item in list.items() {
         match parse(&item) {
            Some((_, record)) if !record.worth_keeping() => {},
            Some((id, record)) => {
               if self.by_id.insert(id, record).is_none() {
                  self.order.push_back(id);
               }
            },
            None => broken += 1,
         }
      }
      if broken > 0 {
         write(
            Level::Warn,
            &format!("hide-media: forgot {broken} remembered messages that did not parse"),
         );
      }
   }

   fn save(&self) {
      let items = self
         .order
         .iter()
         .filter_map(|id| self.by_id.get(id).map(|record| record.to_json(*id)))
         .collect::<Vec<String>>();
      if let Err(err) = storage::set(RECORDS_KEY, &format!("[{}]", items.join(","))) {
         write(
            Level::Warn,
            &format!("hide-media: saving the remembered messages: {err:?}"),
         );
      }
   }

   fn get(&self, id: u64) -> Record {
      self.by_id.get(&id).copied().unwrap_or_default()
   }

   /// Changes what is known of `id`, without saving. Every call counts as a
   /// change for answers that took a while. False when nothing saved changed.
   fn update(&mut self, id: u64, change: impl FnOnce(&mut Record)) -> bool {
      let old = self.get(id);
      let mut new = old;
      change(&mut new);
      self.clock += 1;
      new.revision = self.clock;
      let changed =
         (new.choice, new.taken, new.forwarded) != (old.choice, old.taken, old.forwarded);
      let known = self.by_id.contains_key(&id);
      if new.worth_keeping() {
         if !known {
            // A new record commits: only now does an old choice make room.
            if !self.make_room() {
               return false;
            }
         }
         if !known || changed {
            self.order.retain(|other| *other != id);
            self.order.push_back(id);
         }
         self.by_id.insert(id, new);
         if !known {
            self.trim_soon();
         }
      } else if known {
         self.order.retain(|other| *other != id);
         self.by_id.remove(&id);
      }
      changed
   }

   /// Notes that Discord sent `id` again, whatever it carried.
   fn touch(&mut self, id: u64) {
      if let Some(record) = self.by_id.get_mut(&id) {
         self.clock += 1;
         record.revision = self.clock;
      }
   }

   /// Pending operations own their slot until they finish. A choice-only
   /// record needs a slot too when it gains hidden media.
   fn room(&self, id: u64) -> bool {
      let fits = BUSY.with_borrow(|busy| {
         self.by_id.len() + busy.len() < MAX_REMEMBERED
            || self.get(id).holds_media()
            || busy.contains_key(&id)
            || busy.len()
               + self
                  .by_id
                  .iter()
                  .filter(|(id, record)| record.holds_media() && !busy.contains_key(*id))
                  .count()
               < MAX_REMEMBERED
      });
      if !fits {
         self.trim_soon();
         tell_full();
      }
      fits
   }

   fn make_room(&mut self) -> bool {
      while self.by_id.len() >= MAX_REMEMBERED {
         let oldest = BUSY.with_borrow(|busy| {
            self
               .order
               .iter()
               .copied()
               .find(|id| !self.get(*id).holds_media() && !busy.contains_key(id))
         });
         let Some(oldest) = oldest else {
            return false;
         };
         self.order.retain(|other| *other != oldest);
         self.by_id.remove(&oldest);
      }
      true
   }

   /// Asks [`trim`] to run once enough came in since the last, or a while
   /// passed.
   fn trim_soon(&self) {
      let (count, at) = TRIMMED.get();
      let len = self.by_id.len();
      if len >= TRIM_FROM
         && (len >= count + 64 || now() >= at + TRIM_EVERY_MS)
         && !TRIMMING.replace(true)
      {
         defer(TRIM, 0);
      }
   }

   fn forget(&mut self, ids: &HashSet<u64>) {
      self.order.retain(|id| !ids.contains(id));
      self.by_id.retain(|id, _| !ids.contains(id));
   }
}

/// Media taken off a message, by JSON key, as Discord sent it.
type Media = Vec<(&'static str, String)>;

/// The media of hidden messages, kept to put back without asking Discord
/// again, the oldest dropped first.
#[derive(Default)]
struct Saved {
   order: VecDeque<u64>,
   by_id: HashMap<u64, Media>,
}

impl Saved {
   /// Keeps `media` for `id`, over what was kept under the same keys.
   fn keep(&mut self, id: u64, media: Media) {
      if media.is_empty() {
         return;
      }
      if let Some(kept) = self.by_id.get_mut(&id) {
         for (key, text) in media {
            match kept.iter_mut().find(|(known, _)| *known == key) {
               Some(slot) => slot.1 = text,
               None => kept.push((key, text)),
            }
         }
         return;
      }
      self.by_id.insert(id, media);
      self.order.push_back(id);
      while self.order.len() > MAX_SAVED {
         if let Some(old) = self.order.pop_front() {
            self.by_id.remove(&old);
         }
      }
   }

   /// Drops what was kept for `id` under `keys`.
   fn drop_keys(&mut self, id: u64, keys: &[&str]) {
      let Some(kept) = self.by_id.get_mut(&id) else {
         return;
      };
      kept.retain(|(key, _)| !keys.contains(key));
      if kept.is_empty() {
         self.take(id);
      }
   }

   fn get(&self, id: u64) -> Media {
      self.by_id.get(&id).cloned().unwrap_or_default()
   }

   fn take(&mut self, id: u64) -> Option<Media> {
      let media = self.by_id.remove(&id)?;
      self.order.retain(|other| *other != id);
      Some(media)
   }
}

/// The messages `message` forwards.
fn forwards(message: &Value) -> Vec<Value> {
   message
      .get(SNAPSHOTS)
      .map_or_else(Vec::new, |snapshots| snapshot_messages(&snapshots))
}

fn snapshot_messages(snapshots: &Value) -> Vec<Value> {
   snapshots
      .items()
      .into_iter()
      .filter_map(|snapshot| snapshot.get("message"))
      .collect()
}

fn carries(message: &Value, kind: Kind) -> bool {
   message
      .get(kind.key())
      .is_some_and(|list| !list.items().is_empty())
}

/// The kinds of media `message` carries itself.
fn present_here(message: &Value) -> Kinds {
   Kind::matching(|kind| carries(message, kind))
}

/// The kinds of media the messages `message` forwards carry.
fn present_forwarded(message: &Value) -> Kinds {
   let forwards = forwards(message);
   Kind::matching(|kind| forwards.iter().any(|forward| carries(forward, kind)))
}

/// The kinds of media `message` carries, itself or in what it forwards.
fn present(message: &Value) -> Kinds {
   present_here(message) | present_forwarded(message)
}

fn keys(here: Kinds, forwarded: Kinds) -> Vec<&'static str> {
   Kind::in_set(here)
      .map(Kind::key)
      .chain((forwarded != 0).then_some(SNAPSHOTS))
      .collect()
}

/// The JSON of `keys` in `message`.
fn values(message: &Value, keys: &[&'static str]) -> Media {
   let names = keys.iter().map(|key| (*key).to_owned()).collect::<Vec<_>>();
   keys
      .iter()
      .zip(message.fields(&names))
      .filter_map(|(key, value)| value.map(|value| (*key, value.to_text())))
      .collect()
}

/// Empties `kinds` in `message` and in the messages it forwards. False when
/// one would not empty.
fn strip(message: &Value, kinds: Kinds) -> bool {
   // Child values share the writable document, including each snapshot.
   let empty = |value: &Value| {
      Kind::in_set(kinds).all(|kind| !carries(value, kind) || value.set(kind.key(), "[]"))
   };
   empty(message) && forwards(message).iter().all(empty)
}

fn invalidate(id: Option<u64>) {
   DECORATOR.with_borrow(|slot| {
      if let Some(decorator) = slot.as_ref() {
         decorator.invalidate(id);
      }
   });
}

fn own(message: &Message) -> bool {
   let me = current_user();
   me.is_some() && message.author().and_then(|author| author.id()) == me
}

/// Media the plugin took off that a copy of the message still lacks, by
/// where they came off.
#[derive(Clone, Copy, Default)]
struct Missing {
   here:      Kinds,
   forwarded: Kinds,
}

impl Missing {
   const fn any(self) -> bool {
      self.here | self.forwarded != 0
   }
}

/// What `record` says came off that `message`, Phoenix's copy, still lacks.
/// A forwarded file is back only when the forwarded message has it again:
/// one the message itself shows does not count.
fn missing_of(record: Record, message: &Value) -> Missing {
   let forwarded = if message.get(SNAPSHOTS).is_some() {
      record.forwarded & !present_forwarded(message)
   } else {
      0
   };
   Missing {
      here: record.taken & !present_here(message),
      forwarded,
   }
}

/// [`missing_of`] for message `id`.
fn missing(id: u64, message: &Value) -> Missing {
   missing_of(RECORDS.with_borrow(|records| records.get(id)), message)
}

/// Says once that new media stay visible while every remembered message
/// still needs its way back.
fn tell_full() {
   if !FULL_TOLD.replace(true) {
      write(
         Level::Warn,
         &format!(
            "hide-media: {MAX_REMEMBERED} hidden messages are remembered, new media stay visible \
             until older ones leave Discord's caches"
         ),
      );
   }
}

struct Pending {
   choice:  Choice,
   /// Discord may send newer media while a Hide waits for acknowledgement.
   updated: Missing,
}

/// One owner per id. Only its guard can release the reservation.
struct Operation(u64);

impl Operation {
   fn begin(id: u64, choice: Choice) -> Option<Self> {
      if BUSY.with_borrow(|busy| busy.contains_key(&id))
         || (choice == Choice::Hide && !RECORDS.with_borrow(|records| records.room(id)))
      {
         return None;
      }
      BUSY.with_borrow_mut(|busy| {
         busy.insert(id, Pending {
            choice,
            updated: Missing::default(),
         })
      });
      Some(Self(id))
   }
}

impl Drop for Operation {
   fn drop(&mut self) {
      BUSY.with_borrow_mut(|busy| busy.remove(&self.0));
   }
}

fn touched(id: u64) {
   if CLEANSING.get() > 0 {
      TOUCHED.with_borrow_mut(|touched| touched.insert(id));
   }
}

/// Hides the media of a message as Discord sends it, as asked or as the
/// settings say. True when what is known of it changed and wants saving.
fn conceal(message: &Message, options: &Options) -> bool {
   let Some(id) = message.id() else {
      return false;
   };
   RECORDS.with_borrow_mut(|records| records.touch(id));
   let json = message.json();
   // The kinds this copy tells about, by having their key: a copy with
   // snapshots tells about every forwarded kind.
   let local = Kind::matching(|kind| json.get(kind.key()).is_some());
   // An update without `attachments` (an embed unfurl) leaves the rest as
   // Phoenix held it, which a cache pass still has to look at.
   if local & Kind::Attachments as Kinds != 0 {
      touched(id);
   }
   let told = json.get(SNAPSHOTS).is_some();
   let snapshots = Kind::matching(|_| told);
   if local | snapshots == 0 {
      return false;
   }
   let asked = BUSY
      .with_borrow_mut(|busy| {
         let pending = busy.get_mut(&id)?;
         pending.updated.here |= local;
         pending.updated.forwarded |= snapshots;
         Some(pending.choice)
      })
      .or_else(|| RECORDS.with_borrow(|records| records.get(id).choice));
   let wanted = match asked {
      Some(Choice::Hide) => true,
      Some(Choice::Show) => false,
      None => options.automatic && !(options.ignore_own && own(message)),
   };
   let hide = if wanted { options.hidden() } else { 0 };
   let mut here = present_here(&json) & hide;
   let mut forwarded = present_forwarded(&json) & hide;
   if here | forwarded != 0 && !RECORDS.with_borrow(|records| records.room(id)) {
      here = 0;
      forwarded = 0;
   }
   let kept = values(&json, &keys(here, forwarded));
   let stale = keys(local & !here, if forwarded != 0 { 0 } else { snapshots });
   if !kept.is_empty() && !strip(&json, hide) {
      write(
         Level::Warn,
         &format!("hide-media: could not hide the media of {id}"),
      );
      return false;
   }
   SAVED.with_borrow_mut(|saved| {
      saved.drop_keys(id, &stale);
      saved.keep(id, kept);
   });
   let changed = RECORDS.with_borrow_mut(|records| {
      records.update(id, |record| {
         record.taken = (record.taken & !local) | here;
         record.forwarded = (record.forwarded & !snapshots) | forwarded;
      })
   });
   if changed {
      invalidate(Some(id));
   }
   changed
}

/// A manual Hide or a cached message awaiting the same acknowledgement.
struct Staged {
   operation: Operation,
   kept:      Media,
   here:      Kinds,
   forwarded: Kinds,
   json:      String,
}

impl Staged {
   fn new(id: u64, json: &Value, kinds: Kinds, record: Record) -> Option<Self> {
      let here = present_here(json) & kinds;
      let forwarded = present_forwarded(json) & kinds;
      if here | forwarded == 0 {
         return None;
      }
      let operation = Operation::begin(id, Choice::Hide)?;
      // Once a snapshot lost any media, only Discord has an intact copy.
      let new_forward = if record.forwarded != 0 { 0 } else { forwarded };
      let kept = values(json, &keys(here & !record.taken, new_forward));
      if !strip(json, kinds) {
         return None;
      }
      Some(Self {
         operation,
         kept,
         here,
         forwarded,
         json: json.to_text(),
      })
   }

   fn commit(mut self, manual: bool) -> u64 {
      let id = self.operation.0;
      touched(id);
      let updated = BUSY.with_borrow(|busy| busy.get(&id).map(|p| p.updated).unwrap_or_default());
      let newer = keys(updated.here, updated.forwarded);
      self.kept.retain(|(key, _)| !newer.contains(key));
      SAVED.with_borrow_mut(|saved| saved.keep(id, self.kept));
      RECORDS.with_borrow_mut(|records| {
         records.update(id, |record| {
            if manual {
               record.choice = Some(Choice::Hide);
            }
            record.taken |= self.here & !updated.here;
            record.forwarded |= self.forwarded & !updated.forwarded;
         })
      });
      id
   }
}

/// Feeds Phoenix each of `messages` as a MESSAGE_UPDATE, answering in the
/// same order whether it took it.
async fn give(messages: Vec<String>) -> Vec<Result<(), String>> {
   apply(Event::MessageUpdate.name().to_owned(), messages)
      .await
      .into_iter()
      .map(|answer| answer.map_err(|err: ApplyError| format!("{err:?}")))
      .collect()
}

/// The cache has an index only on the complete channel:message key.
/// Keep it for the second read so a batch costs one indexed query instead
/// of a full table search for each id.
async fn cached(hidden: Kinds) -> Result<Vec<String>, String> {
   let filter = Kind::in_set(hidden)
      .map(|kind| format!("json_array_length(CAST(v AS TEXT), '$.{}') > 0", kind.key()))
      .collect::<Vec<_>>()
      .join(" OR ");
   let query = format!(
      "SELECT k FROM messages WHERE CASE WHEN json_valid(CAST(v AS TEXT)) THEN {filter} OR \
       json_array_length(CAST(v AS TEXT), '$.{SNAPSHOTS}') > 0 END ORDER BY substr(k, 22) DESC \
       LIMIT 10000"
   );
   Ok(sql(query, Vec::new())
      .await?
      .rows
      .into_iter()
      .filter_map(|row| {
         let stores::Cell::Text(key) = row.into_iter().next()? else {
            return None;
         };
         let id = key.split_once(':')?.1.parse().ok()?;
         (!skip(id, RECORDS.with_borrow(|records| records.get(id)))).then_some(key)
      })
      .collect())
}

fn skip(id: u64, record: Record) -> bool {
   record.choice == Some(Choice::Show)
      || BUSY.with_borrow(|busy| busy.contains_key(&id))
      || TOUCHED.with_borrow(|touched| touched.contains(&id))
}

fn stage(id: u64, json: &Value, options: &Options, hidden: Kinds) -> Option<Staged> {
   let record = RECORDS.with_borrow(|records| records.get(id));
   if skip(id, record) || json.get("id")?.unsigned()? != id {
      return None;
   }
   if record.choice.is_none()
      && options.ignore_own
      && let Some(me) = current_user()
      && json.get("author")?.get("id")?.unsigned()? == me
   {
      return None;
   }
   Staged::new(id, json, hidden, record)
}

fn drawn(id: u64) -> Option<Value> {
   Some(drawn_message(id)?.detach().ok()?.json())
}

/// A desktop row can be newer than SQLite, or may never reach it.
async fn hide_drawn(id: u64) {
   let options = Options::load();
   if options.automatic
      && let Some(json) = drawn(id)
      && let Some(staged) = stage(id, &json, &options, options.hidden())
   {
      hide_all(vec![staged], false).await;
   }
}

async fn cleanse(after_flush: bool) {
   CLEANSING.set(CLEANSING.get() + 1);
   if after_flush {
      sleep(CACHE_FLUSH_MS).await;
   }
   let options = Options::load();
   let hidden = options.hidden();
   if options.automatic
      && hidden != 0
      && let Err(err) = stage_all(&options, hidden).await
   {
      write(
         Level::Warn,
         &format!("hide-media: reading Phoenix's messages: {err}"),
      );
   }
   CLEANSING.set(CLEANSING.get() - 1);
   if CLEANSING.get() == 0 {
      TOUCHED.with_borrow_mut(HashSet::clear);
   }
}

async fn stage_all(options: &Options, hidden: Kinds) -> Result<(), String> {
   let generation = CLEANSES.get();
   let user = current_user();
   let superseded = || CLEANSES.get() != generation || current_user() != user;
   let keys = cached(hidden).await?;
   for chunk in keys.chunks(CLEANSE_BATCH) {
      if superseded() {
         break;
      }
      let slots = vec!["?"; chunk.len()].join(",");
      let query = format!(
         "SELECT k, CAST(v AS TEXT) FROM messages WHERE k IN ({slots}) ORDER BY substr(k, 22) DESC"
      );
      let rows = sql(query, chunk.to_vec()).await?;
      if superseded() {
         break;
      }
      let mut batch = Vec::new();
      let mut full = false;
      for row in rows.rows {
         let [stores::Cell::Text(key), stores::Cell::Text(text)] = row.as_slice() else {
            continue;
         };
         let Some((channel, id)) = key.split_once(':').and_then(|(channel, id)| {
            Some((channel.parse::<u64>().ok()?, id.parse::<u64>().ok()?))
         }) else {
            continue;
         };
         let Some(json) = drawn(id).or_else(|| Value::parse(text)) else {
            continue;
         };
         if json.get("channel_id").and_then(|value| value.unsigned()) != Some(channel) {
            continue;
         }
         if let Some(staged) = stage(id, &json, options, hidden) {
            batch.push(staged);
         } else if !RECORDS.with_borrow(|records| records.room(id)) {
            full = true;
            break;
         }
      }
      while !batch.is_empty() {
         let rest = batch.split_off(batch.len().min(APPLY_GROUP));
         hide_all(batch, false).await;
         batch = rest;
      }
      if full {
         break;
      }
   }
   Ok(())
}

/// Only remember a Hide once Phoenix has accepted it.
async fn hide_all(mut batch: Vec<Staged>, manual: bool) {
   if batch.is_empty() {
      return;
   }
   let mut answers = give(
      batch
         .iter_mut()
         .map(|staged| std::mem::take(&mut staged.json))
         .collect(),
   )
   .await
   .into_iter();
   let mut failed = 0;
   let mut last = None;
   let mut hidden = Vec::new();
   for staged in batch {
      match answers
         .next()
         .unwrap_or_else(|| Err("Phoenix gave no answer".to_owned()))
      {
         Ok(()) => hidden.push(staged.commit(manual)),
         Err(why) => {
            failed += 1;
            last = Some((staged.operation.0, why));
         },
      }
   }
   if !hidden.is_empty() {
      RECORDS.with_borrow(Records::save);
      for id in hidden {
         invalidate(Some(id));
      }
   }
   if let Some((id, why)) = last {
      let what = if manual {
         id.to_string()
      } else {
         format!("{failed} cached messages")
      };
      write(
         Level::Warn,
         &format!("hide-media: could not hide the media of {what}: {why}"),
      );
   }
}

/// Forgets the oldest hidden messages that no account's cache holds any
/// more. Discord sends such a message anew when it is next drawn, and it is
/// hidden again then.
async fn trim() {
   let oldest = RECORDS.with_borrow(|records| {
      let holding = records
         .order
         .iter()
         .filter_map(|id| {
            let record = records.by_id.get(id)?;
            record.holds_media().then_some((*id, record.revision))
         })
         .collect::<Vec<_>>();
      // Each pass goes on after the last one it asked about, so records
      // Discord still holds never keep the ones after them from going.
      let start = TRIM_AFTER
         .get()
         .and_then(|after| holding.iter().position(|(id, _)| *id == after))
         .map_or(0, |at| at + 1);
      let start = if start >= holding.len() { 0 } else { start };
      holding
         .iter()
         .cycle()
         .skip(start)
         .take(TRIM_BATCH.min(holding.len()))
         .copied()
         .collect::<Vec<_>>()
   });
   TRIM_AFTER.set(oldest.last().map(|(id, _)| *id));
   let answer = held(oldest.iter().map(|(id, _)| *id).collect()).await;
   TRIMMING.set(false);
   let holding = match answer {
      Ok(ids) => ids.into_iter().collect::<HashSet<u64>>(),
      Err(err) => {
         // Else every new record past TRIM_FROM would ask again at once.
         TRIMMED.set((RECORDS.with_borrow(|records| records.by_id.len()), now()));
         write(
            Level::Warn,
            &format!("hide-media: asking which hidden messages Phoenix still holds: {err}"),
         );
         return;
      },
   };
   RECORDS.with_borrow_mut(|records| {
      // One Discord sent again while the caches were asked stays.
      let gone = oldest
         .into_iter()
         .filter(|(id, revision)| {
            !holding.contains(id)
               && !BUSY.with_borrow(|busy| busy.contains_key(id))
               && records
                  .by_id
                  .get(id)
                  .is_some_and(|record| record.revision == *revision)
         })
         .map(|(id, _)| id)
         .collect::<HashSet<u64>>();
      if !gone.is_empty() {
         records.forget(&gone);
         records.save();
      }
      TRIMMED.set((records.by_id.len(), now()));
   });
}

/// Gives Phoenix the message again with its media, kept or asked of Discord
/// anew, and remembers the Show once Phoenix took it.
async fn reveal(message: &Message) {
   let Some(id) = message.id() else {
      return;
   };
   let record = RECORDS.with_borrow(|records| records.get(id));
   let missing = missing_of(record, &message.json());
   if !missing.any() {
      return;
   }
   let Some(_operation) = Operation::begin(id, Choice::Show) else {
      return;
   };
   let shown = show(message, id, missing, record).await;
   match shown {
      Ok(()) => {
         SAVED.with_borrow_mut(|saved| saved.take(id));
         RECORDS.with_borrow_mut(|records| {
            if records.update(id, |record| {
               record.choice = Some(Choice::Show);
               record.taken = 0;
               record.forwarded = 0;
            }) {
               records.save();
            }
         });
         invalidate(Some(id));
      },
      Err(why) => {
         write(
            Level::Warn,
            &format!("hide-media: could not show the media of {id}: {why}"),
         );
      },
   }
}

/// Gives Phoenix `message` as it holds it now with the `missing` media back
/// on, so nothing else of an older copy comes back. `record` is what was
/// known of it when Show was asked.
async fn show(message: &Message, id: u64, missing: Missing, record: Record) -> Result<(), String> {
   let wanted = keys(missing.here, missing.forwarded);
   let mut media = SAVED.with_borrow(|saved| saved.get(id));
   media.retain(|(key, _)| wanted.contains(key));
   if media.len() != wanted.len() {
      let channel = message.channel().ok_or("it names no channel")?;
      media = refetch(channel, id, &wanted).await?;
      // A redraw can lag a gateway edit. Even find-message can still have
      // the old text, so never replay a copy across an intervening edit.
      let current = RECORDS.with_borrow(|records| records.get(id));
      if !current.holds_media() {
         return Ok(());
      }
      if current.revision != record.revision {
         return Err("it changed meanwhile, show it again".to_owned());
      }
   }
   let copy = message
      .detach()
      .map_err(|err| format!("copying it: {err:?}"))?;
   let json = copy.json();
   for (key, text) in &media {
      if *key == SNAPSHOTS {
         restore_forwards(&json, text, missing.forwarded)?;
      } else if !json.set(key, text) {
         return Err(format!("{key} would not go back on"));
      }
   }
   give(vec![json.to_text()])
      .await
      .pop()
      .unwrap_or_else(|| Err("Phoenix gave no answer".to_owned()))
}

/// A snapshot also contains text and any kinds left visible. Keep those
/// from Phoenix, just as for the message itself.
fn restore_forwards(message: &Value, text: &str, missing: Kinds) -> Result<(), String> {
   let snapshots = Value::parse(text).ok_or("invalid snapshots")?;
   let held = forwards(message);
   let original = snapshot_messages(&snapshots);
   if held.len() != original.len() {
      return Err("the forwarded messages changed".to_owned());
   }
   for (current, source) in held.iter().zip(original) {
      for kind in Kind::in_set(missing).filter(|kind| carries(&source, *kind)) {
         let key = kind.key();
         if !source
            .get(key)
            .is_some_and(|list| current.set(key, &list.to_text()))
         {
            return Err(format!("forwarded {key} would not go back on"));
         }
      }
   }
   Ok(())
}

/// The media Discord holds on message `id` now.
async fn refetch(channel: u64, id: u64, wanted: &[&'static str]) -> Result<Media, String> {
   let user = current_user();
   let response = discord::get(format!("/channels/{channel}/messages?around={id}&limit=1"))
      .await
      .map_err(|err| format!("{err:?}"))?;
   if !(200..300).contains(&response.status) {
      return Err(format!("Discord answered {}", response.status));
   }
   // The answer was for the account that asked.
   if current_user() != user {
      return Err("another account came to the front".to_owned());
   }
   let found = Value::parse(&response.body)
      .and_then(|list| {
         list
            .items()
            .into_iter()
            .find(|item| item.get("id").and_then(|id| id.unsigned()) == Some(id))
      })
      .ok_or("Discord did not send it")?;
   if found.get("channel_id").and_then(|value| value.unsigned()) != Some(channel) {
      return Err("Discord sent a different channel".to_owned());
   }
   let media = values(&found, wanted);
   if media.is_empty() {
      return Err("Discord did not send the media".to_owned());
   }
   Ok(media)
}

/// Hides the media of a message on request, and remembers the Hide once
/// Phoenix took it.
async fn hide(message: &Message, from_media_button: bool) {
   let Some(id) = message.id() else {
      return;
   };
   let record = RECORDS.with_borrow(|records| records.get(id));
   let Ok(copy) = message.detach() else {
      return;
   };
   if let Some(staged) = Staged::new(id, &copy.json(), Options::load().hidden(), record) {
      hide_all(vec![staged], true).await;
   } else if from_media_button {
      write(
         Level::Info,
         "hide-media: this media type is disabled in Hide Media settings",
      );
   }
}

fn action(label: &str, tag: u32) -> Result<Action, String> {
   add_message_action(tag, &MessageAction {
      row:         Row {
         label:  label.to_owned(),
         icon:   None,
         danger: false,
      },
      priority:    0,
      conditional: true,
      children:    vec![],
   })
   .map_err(|err| err.name().to_owned())
}

/// Asks about clicks only while Click to show is on, since Discord waits on
/// each ask before it handles the click. The notes say what a click does, so
/// they are drawn again when that changes.
fn sync_clicks(options: &Options) {
   let changed = CLICKS.with_borrow_mut(|clicks| {
      let before = clicks.is_some();
      if !options.click {
         *clicks = None;
      } else if clicks.is_none() {
         match add_message_click(CLICK) {
            Ok(mounted) => *clicks = Some(mounted),
            Err(err) => {
               write(
                  Level::Warn,
                  &format!("hide-media: no click to show: {}", err.name()),
               );
            },
         }
      }
      clicks.is_some() != before
   });
   if changed {
      invalidate(None);
   }
}

/// Draws the Hide media button on media only while at least one kind that
/// carries Discord's favorite star (attachments or link previews) is enabled.
fn sync_media_button(options: &Options) {
   MEDIA_BUTTON.with_borrow_mut(|button| {
      if !options.attachments && !options.previews {
         *button = None;
      } else if button.is_none() {
         // Only desktop draws it, so phones go on without.
         match add_media_action(MEDIA, &Row {
            label:  "Hide media".to_owned(),
            icon:   Some(Icon::Mana("EyeSlash".to_owned())),
            danger: false,
         }) {
            Ok(mounted) => *button = Some(mounted),
            Err(err) => {
               write(
                  Level::Warn,
                  &format!("hide-media: no button on media: {}", err.name()),
               );
            },
         }
      }
   });
}

struct HideMedia;

#[sunbird_sdk::plugin(
   settings: Options,
   // `http` lets a shown message point at the sites its link previews came
   // from, as Discord sent it.
   grants: [gateway, rewrite, discord_write, http],
   description: "Hides attachments, link previews and stickers until you show them",
   version: "1.0.6",
   min_sunbird: "2026.12.22.1140",
   author: "DarkPhilosophy",
)]
impl Plugin for HideMedia {
   async fn init() -> Result<(), String> {
      RECORDS.with_borrow_mut(Records::load);
      let all = Filter {
         channel: None,
         guild:   None,
         author:  None,
      };
      HOOKS.set(vec![
         intercept(0, Event::MessageCreate.name(), all)?,
         intercept(0, Event::MessageUpdate.name(), all)?,
      ]);
      RESPONSES.set(vec![
         intercept_responses(0, &Route {
            method:   Some(Method::Get),
            endpoint: Api::Messages.into(),
         }),
         intercept_responses(0, &Route {
            method:   Some(Method::Get),
            endpoint: Api::Pins.into(),
         }),
         intercept_responses(0, &Route {
            method:   None,
            endpoint: Api::Search.into(),
         }),
      ]);
      DECORATOR.set(Some(decorate(0, Decoration::MessageContent.name(), 0)?));
      ACTIONS.set(vec![
         action("Show media", SHOW)?,
         action("Hide media", HIDE)?,
      ]);
      let options = Options::load();
      sync_media_button(&options);
      sync_clicks(&options);
      defer(RECHECK, 0);
      cleanse(false).await;
      Ok(())
   }

   async fn setting_changed(key: OptionsKey, options: Options) {
      if matches!(key, OptionsKey::Click) {
         sync_clicks(&options);
      } else {
         if matches!(key, OptionsKey::Attachments | OptionsKey::Previews) {
            sync_media_button(&options);
         }
         CLEANSES.set(CLEANSES.get() + 1);
         TOUCHED.with_borrow_mut(HashSet::clear);
         cleanse(false).await;
      }
   }

   fn rewrite(_tag: u32, payload: &Payload) -> Verdict {
      // Saving writes every record, too slow for Discord's gateway thread
      // once thousands are remembered, so a burst of messages saves once.
      if let Some(message) = payload.message()
         && conceal(&message, &Options::load())
         && !SAVING.replace(true)
      {
         defer(SAVE, 0);
      }
      Verdict::Keep
   }

   async fn discord_rewrite_response(
      _tag: u32,
      _request: Request,
      status: u16,
      body: &Body,
   ) -> Option<Response> {
      if (200..300).contains(&status) {
         let options = Options::load();
         let mut changed = false;
         for message in body.messages() {
            changed |= conceal(&message, &options);
         }
         if changed {
            RECORDS.with_borrow(Records::save);
         }
      }
      None
   }

   fn action_visible(tag: u32, message: &Message) -> bool {
      let Some(id) = message.id() else {
         return false;
      };
      let json = message.json();
      match tag {
         SHOW => missing(id, &json).any(),
         HIDE => present(&json) & Options::load().hidden() != 0,
         _ => false,
      }
   }

   async fn message_action(tag: u32, _child: Option<u32>, message: &Message) {
      match tag {
         SHOW => reveal(message).await,
         HIDE => hide(message, false).await,
         MEDIA => hide(message, true).await,
         _ => {},
      }
   }

   fn message_clicked(_tag: u32, message: &Message) -> bool {
      // Only the note under the message shows its media, where the client
      // tells what a click landed on. A phone tells of a tap on the row.
      let phone = matches!(running_on(), Platform::Android | Platform::Ios);
      if !phone && clicked_on() != ClickSpot::Decoration {
         return false;
      }
      let Some(id) = message
         .id()
         .filter(|id| missing(*id, &message.json()).any())
      else {
         return false;
      };
      let copy = match message.detach() {
         Ok(copy) => copy,
         Err(err) => {
            write(
               Level::Warn,
               &format!("hide-media: copying clicked {id}: {err:?}"),
            );
            return false;
         },
      };
      CLICKED.with_borrow_mut(|clicked| clicked.insert(id, copy));
      defer(CLICK, id);
      true
   }

   async fn deferred(tag: u32, id: u64) {
      match tag {
         CLICK => {
            if let Some(message) = CLICKED.with_borrow_mut(|clicked| clicked.remove(&id)) {
               reveal(&message).await;
            }
         },
         TRIM => trim().await,
         RECHECK => cleanse(true).await,
         SAVE => {
            SAVING.set(false);
            RECORDS.with_borrow(Records::save);
         },
         DRAW => {
            hide_drawn(id).await;
            DRAWING.with_borrow_mut(|drawing| drawing.remove(&id));
         },
         _ => {},
      }
   }

   fn render(_tag: u32, id: u64) -> Option<Rendered> {
      let record = RECORDS.with_borrow(|records| records.get(id));
      if !record.holds_media() {
         if !matches!(running_on(), Platform::Android | Platform::Ios)
            && !skip(id, record)
            && DRAWING.with_borrow_mut(|drawing| drawing.insert(id))
         {
            defer(DRAW, id);
         }
         return None;
      }
      // What a click does depends on whether Discord let the plugin hear it.
      let text = if CLICKS.with_borrow(Option::is_some) {
         "Media hidden. Click to show."
      } else {
         "Media hidden. Show media is in the message menu."
      };
      Some(Rendered {
         pieces: vec![Piece {
            text:  text.to_owned(),
            color: None,
            icons: vec![],
         }],
         tint:   None,
      })
   }
}
