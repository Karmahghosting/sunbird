mod post;
mod preview;

use std::{
   cell::{
      Cell,
      RefCell,
   },
   collections::VecDeque,
   ops::Range,
   rc::Rc,
};

use exports::sunbird::plugin::messages_handler;
use post::{
   Post,
   Site,
};
use preview::{
   Page,
   Preview,
};
use sunbird::plugin::{
   discord::{
      Interceptor,
      Method,
      Request,
      Response,
      Route,
   },
   discord_write::intercept_responses,
   entities::Body,
   gateway::{
      Filter,
      GatewayError,
      Payload,
      Subscription,
      subscribe,
   },
   host::{
      current_user,
      defer,
      now,
      sleep,
   },
   json::Value,
   log::{
      Level,
      write,
   },
   messages::{
      SendHook,
      hook_send,
   },
   rewrite::{
      Destination,
      destination_for,
      enqueue_for,
   },
   types::Place,
};
use sunbird_sdk::{
   Api,
   Event,
};

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "twitter",
      title = "X / Twitter",
      description = "Rewrite x.com and twitter.com links",
      default = true
   )]
   twitter:                 bool,
   #[setting(
      key = "twitterDomain",
      title = "X / Twitter mirror",
      description = "Preset replacement domain",
      default = TwitterMirror::Fixupx
   )]
   twitter_domain:          TwitterMirror,
   #[setting(
      key = "customTwitterDomain",
      title = "Custom X / Twitter domain",
      description = "Overrides preset when non-empty (e.g. goyimx.com)",
      default = ""
   )]
   custom_twitter_domain:   String,
   #[setting(
      key = "instagram",
      title = "Instagram",
      description = "Rewrite instagram.com links",
      default = true
   )]
   instagram:               bool,
   #[setting(
      key = "instagramDomain",
      title = "Instagram mirror",
      description = "Preset replacement domain",
      default = InstagramMirror::Kkinstagram
   )]
   instagram_domain:        InstagramMirror,
   #[setting(
      key = "customInstagramDomain",
      title = "Custom Instagram domain",
      description = "Overrides preset when non-empty",
      default = ""
   )]
   custom_instagram_domain: String,
   #[setting(
      key = "tiktok",
      title = "TikTok",
      description = "Rewrite tiktok.com links",
      default = true
   )]
   tiktok:                  bool,
   #[setting(
      key = "tiktokDomain",
      title = "TikTok mirror",
      description = "Preset replacement domain",
      default = TiktokMirror::Tnktok
   )]
   tiktok_domain:           TiktokMirror,
   #[setting(
      key = "customTiktokDomain",
      title = "Custom TikTok domain",
      description = "Overrides preset when non-empty",
      default = ""
   )]
   custom_tiktok_domain:    String,
   #[setting(
      key = "customRules",
      title = "Custom domain rewrites",
      description = "Comma-separated from=to pairs (e.g. reddit.com=rxddit.com, bsky.app=bskx.app)",
      default = ""
   )]
   custom_rules:            String,
   #[setting(
      key = "received",
      title = "Fix links you receive",
      description = "Preview other people's links, including history (not on iOS, and history only \
                     with one account signed in). Mirrors, sites, media hosts and redirect \
                     destinations can see your IP address",
      default = false
   )]
   received:                bool,
}

#[derive(Clone, Copy, sunbird_sdk::Choice)]
enum TwitterMirror {
   #[choice(value = "fixupx.com", label = "fixupx.com")]
   Fixupx,
   #[choice(value = "goyimx.com", label = "goyimx.com")]
   Goyimx,
   #[choice(value = "fxtwitter.com", label = "fxtwitter.com")]
   Fxtwitter,
   #[choice(value = "vxtwitter.com", label = "vxtwitter.com")]
   VxTwitter,
   #[choice(value = "custom", label = "custom")]
   Custom,
}

#[derive(Clone, Copy, sunbird_sdk::Choice)]
enum InstagramMirror {
   #[choice(value = "kkinstagram.com", label = "kkinstagram.com")]
   Kkinstagram,
   #[choice(value = "kirkstagram.com", label = "kirkstagram.com")]
   Kirkstagram,
   #[choice(value = "eeinstagram.com", label = "eeinstagram.com")]
   Eeinstagram,
   #[choice(value = "vxinstagram.com", label = "vxinstagram.com")]
   Vxinstagram,
   #[choice(value = "instagramez.com", label = "instagramez.com")]
   Instagramez,
   #[choice(value = "custom", label = "custom")]
   Custom,
}

#[derive(Clone, Copy, sunbird_sdk::Choice)]
enum TiktokMirror {
   #[choice(value = "tnktok.com", label = "tnktok.com")]
   Tnktok,
   #[choice(value = "vxtiktok.com", label = "vxtiktok.com")]
   Vxtiktok,
   #[choice(value = "tfxktok.com", label = "tfxktok.com")]
   Tfxktok,
   #[choice(value = "custom", label = "custom")]
   Custom,
}

fn clean_host(value: &str) -> &str {
   let value = value.trim();
   let rest = match value.split_once("://") {
      Some((scheme, rest))
         if scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http") =>
      {
         rest
      },
      _ => value,
   };
   rest.split_once('/').map_or(rest, |(host, _)| host)
}

fn bare_host(host: &str) -> &str {
   match host.split_once('.') {
      Some(("www" | "mobile" | "m", bare)) => bare,
      _ => host,
   }
}

fn pick_domain(custom: &str, preset: &str, fallback: &str) -> String {
   let cleaned = clean_host(custom);
   if !cleaned.is_empty() {
      return cleaned.to_owned();
   }
   if preset == "custom" {
      fallback.to_owned()
   } else {
      preset.to_owned()
   }
}

struct Rules(Vec<(String, String)>);

impl Rules {
   fn parse(raw: &str) -> Self {
      let mut rules = Vec::new();
      for part in raw.split(',') {
         let Some((from, to)) = part.split_once('=') else {
            continue;
         };
         let from = clean_host(from).to_ascii_lowercase();
         let to = clean_host(to);
         if !from.is_empty() && !to.is_empty() {
            rules.push((from, to.to_owned()));
         }
      }
      Self(rules)
   }
}

fn rewrite_host(host: &str, options: &Options, rules: &Rules) -> Option<(Site, String)> {
   let bare = bare_host(host);
   if options.twitter && !host.starts_with("m.") && matches!(bare, "twitter.com" | "x.com") {
      return Some((
         Site::Twitter,
         pick_domain(
            &options.custom_twitter_domain,
            options.twitter_domain.as_str(),
            TwitterMirror::Fixupx.as_str(),
         ),
      ));
   }
   if options.instagram && !host.starts_with("mobile.") && bare == "instagram.com" {
      return Some((
         Site::Instagram,
         pick_domain(
            &options.custom_instagram_domain,
            options.instagram_domain.as_str(),
            InstagramMirror::Kkinstagram.as_str(),
         ),
      ));
   }
   if options.tiktok
      && let Some(prefix @ ("" | "www." | "m." | "vm." | "vt.")) = host.strip_suffix("tiktok.com")
   {
      let target = pick_domain(
         &options.custom_tiktok_domain,
         options.tiktok_domain.as_str(),
         TiktokMirror::Tnktok.as_str(),
      );
      return Some((Site::Tiktok, format!("{prefix}{target}")));
   }
   rules
      .0
      .iter()
      .find(|(from, _)| host == from || bare == from)
      .map(|(_, to)| (Site::Custom, to.clone()))
}

fn fix_text(text: &str, options: &Options) -> Option<String> {
   let rules = Rules::parse(&options.custom_rules);
   let mut out = String::with_capacity(text.len());
   let mut rest = text;
   let mut changed = false;
   loop {
      let lower = rest.to_ascii_lowercase();
      let start = [lower.find("http://"), lower.find("https://")]
         .into_iter()
         .flatten()
         .min();
      let Some(start) = start else {
         out.push_str(rest);
         return if changed { Some(out) } else { None };
      };
      out.push_str(&rest[..start]);
      let bytes = rest.as_bytes();
      let mut at = start;
      while at < bytes.len() {
         let byte = bytes[at];
         if byte.is_ascii_whitespace() || matches!(byte, b'<' | b'>' | b'(' | b')') {
            break;
         }
         at += 1;
      }
      let url = &rest[start..at];
      let new_url = mirrored(url, options, &rules).unwrap_or_else(|| url.to_owned());
      if new_url != url {
         changed = true;
      }
      out.push_str(&new_url);
      rest = &rest[at..];
   }
}

/// `url` on the mirror set for its site. `None` too for one with a name or
/// password before its host, which leads elsewhere than it seems.
fn mirrored(url: &str, options: &Options, rules: &Rules) -> Option<String> {
   let scheme_end = url.find("://")? + 3;
   let after = &url[scheme_end..];
   let authority = &after[..after.find(['/', '?', '#', '\\']).unwrap_or(after.len())];
   if authority.contains('@') {
      return None;
   }
   let host = authority.split(':').next().unwrap_or_default();
   let (_, next) = rewrite_host(&host.to_ascii_lowercase(), options, rules)?;
   Some(format!(
      "{}{next}{}",
      &url[..scheme_end],
      &after[host.len()..]
   ))
}

fn escaped(before: &str) -> bool {
   (before.len() - before.trim_end_matches('\\').len()) % 2 == 1
}

// Unclosed marks are ordinary text.
fn hidden(text: &str) -> Vec<Range<usize>> {
   let mut found = Vec::new();
   let mut at = 0;
   while let Some(next) = text[at..].find(['`', '|']) {
      let start = at + next;
      if escaped(&text[..start]) {
         at = start + 1;
         continue;
      }
      let mark = &text[start..=start];
      let run = run_of(&text[start..], mark);
      let length = match (mark, run) {
         ("|", 1) => {
            at = start + 1;
            continue;
         },
         ("|", _) => 2,
         _ => run.min(3),
      };
      let inside = start + length;
      let end = if mark == "|" {
         text[inside..]
            .match_indices("||")
            .find(|(at, _)| !escaped(&text[..inside + at]))
            .map(|(at, _)| inside + at + 2)
      } else if length == 3 {
         text[inside..].find("```").map(|at| inside + at + 3)
      } else {
         let mut pos = inside;
         loop {
            let Some(next) = text[pos..].find('`') else {
               break None;
            };
            pos += next;
            let count = run_of(&text[pos..], "`");
            pos += count;
            if count == length {
               break Some(pos);
            }
         }
      };
      if let Some(end) = end {
         found.push(start..end);
      }
      at = end.unwrap_or(start + run);
   }
   found
}

fn run_of(text: &str, mark: &str) -> usize {
   (text.len() - text.trim_start_matches(mark).len()) / mark.len()
}

fn links(text: &str) -> Vec<&str> {
   let lower = text.to_ascii_lowercase();
   if !lower.contains("http") {
      return Vec::new();
   }
   let hidden = hidden(text);
   let mut found = Vec::new();
   let mut at = 0;
   while let Some(next) = lower[at..].find("http") {
      let start = at + next;
      let rest = &text[start..];
      let end = rest
         .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '(' | ')' | '|' | '`' | '"'))
         .unwrap_or(rest.len());
      at = start + end.max("http".len());
      if !text[..start].ends_with(|c: char| c == '<' || c.is_ascii_alphanumeric())
         && !hidden.iter().any(|part| part.contains(&start))
      {
         found.push(
            rest[..end].trim_end_matches(['.', ',', '!', '?', ';', ':', ']', '\'', '*', '~']),
         );
      }
   }
   found
}

struct Bare {
   link:  String,
   post:  Post,
   embed: Option<usize>,
}

const PER_MESSAGE: usize = 4;
/// Discord's `SUPPRESS_EMBEDS` message flag.
const SUPPRESS_EMBEDS: u64 = 1 << 2;

fn bare_links(message: &Value, options: &Options) -> Vec<Bare> {
   let flags = message.get("flags").and_then(|flags| flags.unsigned());
   let content = message.get("content").and_then(|content| content.text());
   let (0, Some(content)) = (flags.unwrap_or(0) & SUPPRESS_EMBEDS, content) else {
      return Vec::new();
   };
   let links = links(&content);
   if links.is_empty() {
      return Vec::new();
   }
   let rules = Rules::parse(&options.custom_rules);
   let embeds = message
      .get("embeds")
      .map_or_else(Vec::new, |embeds| embeds.items());
   let text = |embed: &Value, key| embed.get(key).and_then(|text| text.text());
   let mut found = Vec::<Bare>::new();
   for link in links {
      if found.len() == PER_MESSAGE {
         break;
      }
      let Some(post) = Post::of(link, options, &rules) else {
         continue;
      };
      if found.iter().any(|known| post.same(&known.post)) {
         continue;
      }
      let mut embed = None;
      let kept = embeds.iter().enumerate().any(|(at, item)| {
         if !text(item, "url")
            .and_then(|url| Post::of(&url, options, &rules))
            .is_some_and(|other| post.same(&other))
         {
            return false;
         }
         embed.get_or_insert(at);
         item.get("video").is_some()
            || text(item, "description").is_some_and(|text| !text.trim().is_empty())
      });
      if !kept {
         found.push(Bare {
            link: link.to_owned(),
            post,
            embed,
         });
      }
   }
   found
}

fn put(message: &Value, previews: Vec<(Option<usize>, String)>) -> bool {
   if previews.is_empty() {
      return false;
   }
   let mut embeds = message.get("embeds").map_or_else(Vec::new, |embeds| {
      embeds.items().iter().map(Value::to_text).collect()
   });
   for (at, json) in previews {
      if let Some(item) = at.and_then(|at| embeds.get_mut(at)) {
         *item = json;
      } else {
         embeds.push(json);
      }
   }
   message.set("embeds", &format!("[{}]", embeds.join(",")))
}

const REMEMBERED: usize = 512;
// Media URLs can expire even when the post hasn't changed.
const FRESH: u64 = 60 * 60 * 1000;

#[derive(Clone)]
enum Answer {
   Preview(Preview),
   Nothing,
}

struct Remembered {
   target: Destination,
   site:   Site,
   page:   String,
   answer: Answer,
   at:     u64,
}

fn same(a: Destination, b: Destination) -> bool {
   a.front == b.front && a.store == b.store
}

fn remembered(post: &Post, target: Destination) -> Option<Answer> {
   ANSWERS.with_borrow(|answers| {
      // A custom rule can point at the same page under a different media policy.
      let known = answers.iter().rev().find(|entry| {
         same(entry.target, target) && entry.site == post.site && entry.page == post.page
      })?;
      (now().saturating_sub(known.at) < FRESH).then(|| known.answer.clone())
   })
}

async fn look_up(post: &Post, work: &Work) -> Option<Preview> {
   match remembered(post, work.target) {
      Some(Answer::Preview(preview)) => return Some(preview),
      Some(Answer::Nothing) => return None,
      None => {},
   }
   let mut page = Page::default();
   let mut settled = true;
   for url in std::iter::once(&post.page).chain(&post.fallback) {
      if page.complete() {
         break;
      }
      if !work.wanted() {
         return None;
      }
      if let Err(err) = page.ask(url, post).await {
         settled = false;
         write(Level::Warn, &format!("fix-embeds: {err}"));
      }
   }
   if !work.wanted() {
      return None;
   }
   let preview = page.preview(post, &mut settled).await;
   if settled && work.wanted() {
      let answer = preview.clone().map_or(Answer::Nothing, Answer::Preview);
      ANSWERS.with_borrow_mut(|answers| {
         if answers.len() >= REMEMBERED {
            answers.pop_front();
         }
         answers.push_back(Remembered {
            target: work.target,
            site: post.site,
            page: post.page.clone(),
            answer,
            at: now(),
         });
      });
   }
   preview
}

// A slow mirror must not leave an unbounded backlog while scrolling.
const PENDING: usize = 128;

struct Work {
   target:  Destination,
   id:      u64,
   message: Value,
   links:   Vec<Bare>,
   after:   u64,
}

impl Work {
   fn wanted(&self) -> bool {
      WAITING.with_borrow(|queue| queue.iter().any(|job| std::ptr::eq(self, job.as_ref())))
         && current_user() == Some(self.target.front)
   }

   fn queue(target: Destination, id: u64, message: Value, links: Vec<Bare>, after: u64) {
      if links.is_empty() {
         return;
      }
      WAITING.with_borrow_mut(|queue| {
         if queue.len() >= PENDING {
            // The oldest page loaded is the one least likely still on screen.
            let at = queue
               .iter()
               .position(|job| job.after != 0)
               .unwrap_or(queue.len() - 1);
            queue.remove(at);
         }
         let work = Rc::new(Self {
            target,
            id,
            message,
            links,
            after,
         });
         if after == 0 {
            queue.push_front(work);
         } else {
            queue.push_back(work);
         }
      });
   }
}

fn cancel(target: Destination, id: u64) -> Option<Rc<Work>> {
   WAITING.with_borrow_mut(|queue| {
      let at = queue
         .iter()
         .position(|job| job.id == id && same(job.target, target))?;
      queue.remove(at)
   })
}

// A partial update inherits only the fields the preview depends on.
fn snapshot(update: &Value, older: Option<&Work>) -> Option<Value> {
   let message = Value::parse("{}")?;
   for key in ["id", "channel_id", "guild_id", "content", "flags", "embeds"] {
      if let Some(value) = update.get(key).or_else(|| older?.message.get(key)) {
         message.set(key, &value.to_text());
      }
   }
   Some(message)
}

enum Revision {
   Edit(String),
   Hidden,
   Deleted,
}

fn note(id: u64, revision: Revision) {
   REVISIONS.with_borrow_mut(|revisions| {
      // Hiding embeds keeps the edit time, so showing them again cannot let an
      // older copy of the message through.
      revisions.retain(|(known, old)| {
         *known != id || matches!((&revision, old), (Revision::Hidden, Revision::Edit(_)))
      });
      if revisions.len() >= REMEMBERED {
         revisions.pop_front();
      }
      revisions.push_back((id, revision));
   });
}

fn outdated(id: u64, message: &Value) -> bool {
   REVISIONS.with_borrow(|revisions| {
      revisions.iter().rev().any(|(known, revision)| {
         *known == id
            && match revision {
               Revision::Deleted | Revision::Hidden => true,
               Revision::Edit(newest) => {
                  message
                     .get("edited_timestamp")
                     .and_then(|v| v.text())
                     .is_none_or(|time| time < *newest)
               },
            }
      })
   })
}

// One worker across history and live events lets duplicate links share the
// first answer. A live event can supersede a waiting history entry.
async fn drain() {
   if BUSY.replace(true) {
      return;
   }
   while let Some(work) = WAITING.with_borrow(|queue| queue.front().cloned()) {
      if work.after > now() {
         break;
      }
      let mut previews = Vec::new();
      for bare in &work.links {
         if !work.wanted() {
            break;
         }
         if let Some(preview) = look_up(&bare.post, &work).await {
            previews.push((bare.embed, preview.json_for(&bare.link)));
         }
      }
      let pending = WAITING.with_borrow_mut(|queue| {
         let at = queue.iter().position(|job| Rc::ptr_eq(job, &work))?;
         queue.remove(at)
      });
      if pending.is_some() && current_user() == Some(work.target.front) {
         // Never replay text, author or flags with a delayed update.
         let message = &work.message;
         if put(message, previews) {
            for key in ["content", "flags"] {
               message.remove(key);
            }
            if let Err(err) =
               enqueue_for(work.target, Event::MessageUpdate.name(), &message.to_text())
            {
               write(Level::Warn, &format!("fix-embeds: {}", err.name()));
            }
         }
      }
   }
   BUSY.set(false);
}

fn receive(on: bool) -> Result<(), GatewayError> {
   if !on {
      RECEIVED.set(None);
      ANSWERS.take();
      REVISIONS.take();
      return Ok(());
   }
   let all = Filter {
      channel: None,
      guild:   None,
      author:  None,
   };
   RECEIVED.set(Some(Received {
      _messages: [
         subscribe(0, Event::MessageCreate.name(), all)?,
         subscribe(0, Event::MessageUpdate.name(), all)?,
         subscribe(0, Event::MessageDelete.name(), all)?,
         subscribe(0, Event::MessageDeleteBulk.name(), all)?,
      ],
      _history:  intercept_responses(0, &Route {
         method:   Some(Method::Get),
         endpoint: Api::Messages.into(),
      }),
   }));
   Ok(())
}

struct Received {
   _messages: [Subscription; 4],
   _history:  Interceptor,
}

thread_local! {
   static SEND: RefCell<Option<SendHook>> = const { RefCell::new(None) };
   static RECEIVED: RefCell<Option<Received>> = const { RefCell::new(None) };
   static ANSWERS: RefCell<VecDeque<Remembered>> = const { RefCell::new(VecDeque::new()) };
   static REVISIONS: RefCell<VecDeque<(u64, Revision)>> = const { RefCell::new(VecDeque::new()) };
   static WAITING: RefCell<VecDeque<Rc<Work>>> = const { RefCell::new(VecDeque::new()) };
   static BUSY: Cell<bool> = const { Cell::new(false) };
}

struct FixEmbeds;

#[sunbird_sdk::plugin(
   settings: Options,
   grants: [messages, http, rewrite, discord_write],
   description: "Rewrites X/Twitter, Instagram, TikTok, and custom links for working embeds",
   version: "1.4.3",
   author: "cmdr-chara",
   min_sunbird: "2026.12.19.1858",
)]
impl Plugin for FixEmbeds {
   async fn init() -> Result<(), String> {
      SEND.set(Some(hook_send(0)));
      receive(Options::load().received).map_err(|err| err.name().to_owned())
   }

   async fn setting_changed(key: OptionsKey, options: Options) {
      WAITING.take();
      if key == OptionsKey::Received
         && let Err(err) = receive(options.received)
      {
         write(Level::Warn, &format!("fix-embeds: {}", err.name()));
      }
   }

   async fn account_switched(_user: u64) {
      WAITING.take();
      ANSWERS.take();
      REVISIONS.take();
   }

   async fn gateway_event(_tag: u32, payload: &Payload) {
      if RECEIVED.with_borrow(Option::is_none) {
         return;
      }
      let Some(target) = destination_for(Some(payload)) else {
         return;
      };
      let name = payload.event();
      if name == Event::MessageDeleteBulk.name() {
         let ids = payload
            .json()
            .get("ids")
            .map_or_else(Vec::new, |ids| ids.items());
         for id in ids.iter().filter_map(Value::unsigned) {
            cancel(target, id);
            note(id, Revision::Deleted);
         }
         return;
      }
      let Some(id) = payload.id() else {
         return;
      };
      if name == Event::MessageDelete.name() {
         cancel(target, id);
         note(id, Revision::Deleted);
         return;
      }
      let json = payload.json();
      if let Some(flags) = json.get("flags").and_then(|v| v.unsigned()) {
         if flags & SUPPRESS_EMBEDS != 0 {
            cancel(target, id);
            note(id, Revision::Hidden);
            return;
         }
         REVISIONS.with_borrow_mut(|entries| {
            entries.retain(|(known, state)| *known != id || !matches!(state, Revision::Hidden))
         });
      }
      if let Some(time) = json.get("edited_timestamp").and_then(|v| v.text()) {
         if outdated(id, &json) {
            return;
         }
         note(id, Revision::Edit(time));
      }
      let older = cancel(target, id);
      let author = payload.author();
      if older.is_none()
         && (author.is_none()
            || !payload
               .content()
               .is_some_and(|text| text.to_ascii_lowercase().contains("http")))
      {
         return;
      }
      if author == Some(target.front) {
         return;
      }
      if let Some(message) = snapshot(&json, older.as_deref()) {
         let links = bare_links(&message, &Options::load());
         Work::queue(target, id, message, links, 0);
         drain().await;
      }
   }

   async fn discord_rewrite_response(
      _tag: u32,
      _request: Request,
      status: u16,
      body: &Body,
   ) -> Option<Response> {
      if status != 200 || RECEIVED.with_borrow(Option::is_none) {
         return None;
      }
      let options = Options::load();
      // History has no gateway store to target when clients run in parallel.
      let target = destination_for(None)?;
      let me = target.front;
      // Discord drops an update to a message it hasn't loaded yet.
      let after = now() + 500;
      let mut queued = false;
      for message in body.messages() {
         let Some(id) = message.id() else { continue };
         if message
            .author()
            .and_then(|author| author.id())
            .is_none_or(|user| user == me)
         {
            continue;
         }
         let json = message.json();
         if outdated(id, &json) {
            continue;
         }
         let links = bare_links(&json, &options);
         let mut previews = Vec::new();
         let mut missing = Vec::new();
         for bare in links {
            match remembered(&bare.post, target) {
               Some(Answer::Preview(preview)) => {
                  previews.push((bare.embed, preview.json_for(&bare.link)))
               },
               Some(Answer::Nothing) => {},
               None => missing.push(bare),
            }
         }
         put(&json, previews);
         if !missing.is_empty()
            && !WAITING.with_borrow(|queue| {
               queue
                  .iter()
                  .any(|job| job.id == id && same(job.target, target))
            })
            && let Some(copy) = snapshot(&json, None)
         {
            Work::queue(target, id, copy, missing, after);
            queued = true;
         }
      }
      if queued {
         defer(0, after);
      }
      None
   }

   async fn deferred(_tag: u32, after: u64) {
      sleep(after.saturating_sub(now()).min(500) as u32).await;
      drain().await;
   }

   fn send(_tag: u32, text: String, _place: Place) -> messages_handler::Verdict {
      if !text.to_ascii_lowercase().contains("http") {
         return messages_handler::Verdict::Keep;
      }
      let options = Options::load();
      match fix_text(&text, &options) {
         Some(fixed) => messages_handler::Verdict::Replace(fixed),
         None => messages_handler::Verdict::Keep,
      }
   }
}
