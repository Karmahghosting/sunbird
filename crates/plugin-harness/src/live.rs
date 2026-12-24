//! Live Phoenix tests use Microcord's REST API to drive the client's gateway.
//! The caller starts the isolated server, keyring, TLS proxy and display.

use std::{
   fs,
   net::SocketAddr,
   path::Path,
   process::{
      Command,
      Stdio,
   },
   thread,
   time::{
      Duration,
      Instant,
   },
};

use base64::{
   Engine as _,
   engine::general_purpose::STANDARD,
};
use phoenix_runtime::{
   Chosen,
   MountSlot,
   store,
};
use serde::{
   Deserialize,
   Serialize,
};

use crate::{
   discord::shown_in,
   probe::{
      self,
      Auth,
      Error,
      Plugin,
      Press,
      Report,
      Set,
      ask,
   },
};

/// How long a client gets from its start to having the account signed in. Windows under QEMU
/// took 150 seconds to its first window, most of it the loader's first locator scan.
const START: Duration = Duration::from_secs(if cfg!(windows) { 360 } else { 180 });
/// How long the client gets to take in an event or a link.
const TAKEN: Duration = Duration::from_secs(20);
/// How long the client gets to draw a channel a link opened.
const DRAWN: Duration = Duration::from_secs(10);

/// What a message the other member says holds, picked for what plugins that
/// rewrite, colour or hide messages have to take without an error.
const SAID: [&str; 5] = [
   "",
   "pushed by the harness",
   "**bold** ||spoiler|| `code` <@1> @everyone <#1> <:name:1>",
   "https://example.com/a.gif\nhttps://example.com/b.png",
   "\u{202e}\u{1f600} \u{627}\u{644}\u{639}\u{631}\u{628}\u{64a}\u{629}",
];
const LONGEST: &str = match str::from_utf8(&[b'x'; 4000]) {
   Ok(longest) => longest,
   Err(_) => "",
};

/// The unit action that toggles Discord's keyboard shortcuts dialog.
const SHORTCUTS: &str = "nav::ToggleShortcuts";
/// The keyboard shortcuts dialog's container.
const DIALOG: &str = "keyboard-shortcuts";
/// Far fewer unit actions than 2.0.101321 registers, and more than a registry
/// read wrong gives.
const FEWEST: usize = 100;

/// The pieces a random message is put together from.
const PIECES: [&str; 20] = [
   "hello",
   "**",
   "||",
   "`",
   "```rs\nfn main() {}\n```",
   "> ",
   "# ",
   "<@1>",
   "<@&1>",
   "<#1>",
   "@everyone",
   "<:name:1>",
   "<a:name:1>",
   "<t:0:R>",
   "https://example.com/post?utm_source=mail&id=3",
   "[text](https://example.com)",
   "\u{1f600}",
   "\u{202e}",
   "\u{200b}",
   "\u{627}\u{644}\u{639}\u{631}\u{628}\u{64a}\u{629}",
];
const JOINS: [&str; 3] = ["", " ", "\n"];
/// How many random messages the other member says.
const RANDOM: usize = 24;

/// Xorshift64, which repeats a run from its seed.
struct Random(u64);

impl Random {
   fn below(&mut self, limit: usize) -> usize {
      self.0 ^= self.0 << 13;
      self.0 ^= self.0 >> 7;
      self.0 ^= self.0 << 17;
      usize::try_from(self.0 % limit as u64).unwrap_or_default()
   }

   fn message(&mut self) -> String {
      let mut message = String::new();
      for _ in 0..=self.below(8) {
         message.push_str(PIECES[self.below(PIECES.len())]);
         message.push_str(JOINS[self.below(JOINS.len())]);
      }
      message
   }
}

/// The disposable users and test channel created with the client's profile.
#[derive(Deserialize)]
pub struct Microcord {
   #[serde(skip)]
   api:      String,
   account:  u64,
   server:   u64,
   channel:  u64,
   visitor:  u64,
   me:       String,
   friend:   String,
   stranger: String,
}

impl Microcord {
   /// Live tests run on loopback or through QEMU's guest forward.
   ///
   /// # Errors
   ///
   /// For invalid test profiles or nonlocal endpoints.
   pub fn load(data: &Path, api: &str) -> Result<Self, Error> {
      let shape = || {
         Error::Shape {
            path: "microcord.json".to_owned(),
         }
      };
      let address = api.parse::<SocketAddr>().map_err(|_| shape())?;
      if !address.ip().is_loopback() && api != "10.0.2.100:8080" {
         return Err(Error::Shape {
            path: "local Microcord address".to_owned(),
         });
      }
      let bytes = fs::read(data.join("microcord.json")).map_err(|source| {
         Error::Io {
            path: "microcord.json".to_owned(),
            source,
         }
      })?;
      let mut fixture: Self = serde_json::from_slice(&bytes).map_err(|_| shape())?;
      if fixture.server != 1 << 50 {
         return Err(shape());
      }
      api.clone_into(&mut fixture.api);
      Ok(fixture)
   }
}

enum Push<'push> {
   Say(&'push str),
   Edit(u64, &'push str),
   Delete(u64),
   Block,
   Intrude(&'push str),
}

impl Push<'_> {
   const fn event(&self) -> &'static str {
      match self {
         Self::Say(_) | Self::Intrude(_) => "MESSAGE_CREATE",
         Self::Edit(..) => "MESSAGE_UPDATE",
         Self::Delete(_) => "MESSAGE_DELETE",
         Self::Block => "RELATIONSHIP_ADD",
      }
   }
}

/// A client signed into a disposable Microcord instance.
pub struct Live<'live> {
   /// The client's debug shell, `host:port`.
   pub shell:     &'live str,
   /// The client's `LIBDISCORD_DATA_DIR`.
   pub data:      &'live Path,
   /// Local API and users from the disposable test profile.
   pub microcord: Microcord,
   /// The command that starts the client, which a second run of hands a link
   /// to the first.
   pub client:    &'live str,
   /// The built canary plugin.
   pub canary:    &'live [u8],
   /// What the random messages are made from, to say the same ones again.
   pub seed:      u64,
}

/// Tries `step` until it gives something or `limit` passes.
fn wait<T>(
   what: &'static str,
   limit: Duration,
   mut step: impl FnMut() -> Option<T>,
) -> Result<T, Error> {
   println!("wait  {what}");
   let start = Instant::now();
   let mut poll = Duration::from_millis(25);

   loop {
      if let Some(found) = step() {
         return Ok(found);
      }
      if start.elapsed() >= limit {
         return Err(Error::Never {
            what,
            seconds: limit.as_secs(),
         });
      }
      thread::sleep(poll.min(limit.saturating_sub(start.elapsed())));
      poll = (poll * 2).min(Duration::from_millis(250));
   }
}

impl Live<'_> {
   /// What message `id` says in Discord's cache, once it is there.
   fn content(&self, id: u64) -> Option<String> {
      #[derive(Deserialize)]
      struct Kept {
         content: String,
      }

      let cache = self
         .data
         .join("store")
         .join(self.microcord.account.to_string())
         .join("cache.sqlite");
      let rows = store::sqlite(&cache, "SELECT v FROM messages WHERE k LIKE ?", &[format!(
         "%:{id:020}"
      )])
      .ok()?;
      serde_json::from_str::<Kept>(rows.first("v")?.text()?)
         .ok()
         .map(|kept| kept.content)
   }

   /// Wait for the gateway after each REST mutation.
   fn taken(&self, token: &str, push: &Push<'_>) -> Result<u64, Error> {
      ask(self.shell, token, "POST", "/clear", &[])?;
      let id = self.push(push)?;
      let events = format!("/events?match={}", push.event());
      wait(push.event(), TAKEN, || {
         ask(self.shell, token, "GET", &events, &[])
            .ok()
            .filter(|seen| seen.contains(push.event()))
      })
      .map(|_| id)
   }

   /// clear-urls rewrites the event, so Discord stores the link without its
   /// tracker.
   fn clear_urls(&self, report: &mut Report) -> Result<(), Error> {
      let id = self.push(&Push::Say("https://example.com/post?utm_source=mail&id=3"))?;
      let kept = wait("Discord storing a message", TAKEN, || self.content(id))?;
      if kept != "https://example.com/post?id=3" {
         report
            .failures
            .push("clear-urls left the tracker on a link Discord stored".to_owned());
      }
      Ok(())
   }

   /// no-blocked-messages drops what a blocked user says, so Discord never
   /// stores it.
   fn no_blocked_messages(&self, token: &str, report: &mut Report) -> Result<(), Error> {
      self.taken(token, &Push::Block)?;
      let blocked = self.push(&Push::Intrude("from someone blocked"))?;
      let kept = self.push(&Push::Say("after the blocked one"))?;
      wait("Discord storing a message", TAKEN, || {
         self.content(kept).map(drop)
      })?;
      if self.content(blocked).is_some() {
         report
            .failures
            .push("no-blocked-messages let a blocked user's message into Discord".to_owned());
      }

      // Discord keeps what a blocked user says, so the row missing above is the
      // plugin's doing.
      ask(
         self.shell,
         token,
         "POST",
         "/plugins/no-blocked-messages/disable",
         &[],
      )?;
      let shown = self.push(&Push::Intrude("with the plugin off"))?;
      let stored = wait("Discord storing a message", TAKEN, || self.content(shown));
      ask(
         self.shell,
         token,
         "POST",
         "/plugins/no-blocked-messages/enable",
         &[],
      )?;
      if stored.is_err() {
         report.failures.push(
            "Discord stored no message from a blocked user with no-blocked-messages off".to_owned(),
         );
      }
      Ok(())
   }

   fn push(&self, push: &Push<'_>) -> Result<u64, Error> {
      #[derive(Serialize)]
      struct Message<'a> {
         content: &'a str,
      }
      #[derive(Deserialize)]
      struct Created {
         id: String,
      }

      let mc = &self.microcord;
      let messages = format!("/api/v9/channels/{}/messages", mc.channel);
      let shape = || {
         Error::Shape {
            path: messages.clone(),
         }
      };
      let body = |content| serde_json::to_vec(&Message { content }).map_err(|_| shape());
      let send = |token, method, path: &str, data: &[u8]| {
         probe::request(&mc.api, Auth::Microcord(token), method, path, data)
      };
      match *push {
         Push::Say(text) | Push::Intrude(text) => {
            let author = if matches!(push, Push::Intrude(_)) {
               &mc.stranger
            } else {
               &mc.friend
            };
            // Microcord needs an attachment or embed for a message with no text.
            let data = if text.is_empty() {
               br#"{"embeds":[{"description":"Empty body"}]}"#.to_vec()
            } else {
               body(text)?
            };
            let reply = send(author, "POST", &messages, &data)?;
            serde_json::from_str::<Created>(&reply)
               .ok()
               .and_then(|created| created.id.parse().ok())
               .ok_or_else(shape)
         },
         Push::Edit(id, text) => {
            send(
               &mc.friend,
               "PATCH",
               &format!("{messages}/{id}"),
               &body(text)?,
            )?;
            Ok(id)
         },
         Push::Delete(id) => {
            send(&mc.friend, "DELETE", &format!("{messages}/{id}"), &[])?;
            Ok(id)
         },
         Push::Block => {
            let path = format!("/api/v9/users/@me/relationships/{}", mc.visitor);
            send(&mc.me, "PUT", &path, br#"{"type":2}"#)?;
            Ok(mc.visitor)
         },
      }
   }

   /// Microcord returns each saved settings protobuf in the PATCH response.
   /// A later partial write can replace it before a separate GET sees it.
   fn game_activity_toggle(&self, token: &str, report: &mut Report) -> Result<(), Error> {
      const BUTTONS: &str = "/plugins/game-activity-toggle/buttons";
      #[derive(Deserialize)]
      struct Request {
         id:     u64,
         method: String,
         path:   String,
         status: Option<i32>,
      }
      #[derive(Deserialize)]
      struct Exchange {
         response: Answer,
      }
      #[derive(Deserialize)]
      struct Answer {
         body: Body,
      }
      #[derive(Deserialize)]
      struct Body {
         text: String,
      }
      #[derive(Deserialize)]
      struct Settings {
         settings: String,
      }

      let requests = || {
         let traffic = ask(self.shell, token, "GET", "/http", &[])?;
         serde_json::from_str::<Vec<Request>>(&traffic).map_err(|_| {
            Error::Shape {
               path: "/http".to_owned(),
            }
         })
      };
      let press = serde_json::to_vec(&Press {
         slot: MountSlot::AccountActions,
      })
      .map_err(|_| {
         Error::Shape {
            path: BUTTONS.to_owned(),
         }
      })?;

      // The fixture starts with activity visible. Wait for each save before
      // pressing again, since Phoenix batches nearby changes.
      for expected in [false, true] {
         let before = requests()?.first().map_or(0, |r| r.id);
         ask(self.shell, token, "POST", BUTTONS, &press)?;
         let saved = wait("Discord writing the account's settings", TAKEN, || {
            let writes = requests().ok()?;
            writes.iter().take_while(|r| r.id > before).find_map(|r| {
               if r.method != "PATCH"
                  || r.path != "/users/@me/settings-proto/1"
                  || r.status != Some(200)
               {
                  return None;
               }
               let path = format!("/http/{}", r.id);
               let reply = ask(self.shell, token, "GET", &path, &[]).ok()?;
               let exchange = serde_json::from_str::<Exchange>(&reply).ok()?;
               let value = serde_json::from_str::<Settings>(&exchange.response.body.text).ok()?;
               let proto = STANDARD.decode(value.settings).ok()?;
               shown_in(&proto).filter(|&on| on == expected)
            })
         });
         if saved.is_err() {
            report.failures.push(format!(
               "game-activity-toggle: Microcord never confirmed show_current_game={expected}"
            ));
            break;
         }
      }
      Ok(())
   }

   /// Discord's action registry lists its unit actions, and
   /// [`SHORTCUTS`] dispatched through its own `Window::dispatch_action`
   /// opens the keyboard shortcuts dialog, as its keybind does, and closes it
   /// again. The debug shell's element recording tells whether the containers
   /// Discord laid out since the last reset hold [`DIALOG`], or nothing when
   /// it laid none out.
   fn gpui_action(&self, token: &str, report: &mut Report) -> Result<(), Error> {
      const ACTIONS: &str = "/gpui/actions";
      const ELEMENTS: &str = "/themes/elements";

      #[derive(Serialize)]
      struct Dispatch {
         name: &'static str,
      }
      #[derive(Serialize)]
      struct Record {
         record: bool,
         reset:  bool,
      }
      #[derive(Deserialize)]
      struct Recorded {
         elements: Vec<Seen>,
      }
      #[derive(Deserialize)]
      struct Seen {
         path: Vec<String>,
      }

      let shape = |path: &str| {
         Error::Shape {
            path: path.to_owned(),
         }
      };
      let units = ask(self.shell, token, "GET", ACTIONS, &[])?;
      let units = serde_json::from_str::<Vec<String>>(&units).map_err(|_| shape(ACTIONS))?;
      report.notes.push(format!(
         "{} GPUI unit actions in Discord's registry",
         units.len()
      ));
      if units.len() < FEWEST || !units.iter().any(|name| name == SHORTCUTS) {
         report.failures.push(format!(
            "Discord's action registry read as {} unit actions without {SHORTCUTS}",
            units.len()
         ));
         return Ok(());
      }

      let dispatch =
         serde_json::to_vec(&Dispatch { name: SHORTCUTS }).map_err(|_| shape(ACTIONS))?;
      let record = |on: bool| {
         let body = serde_json::to_vec(&Record {
            record: on,
            reset:  true,
         })
         .map_err(|_| shape(ELEMENTS))?;
         ask(self.shell, token, "POST", ELEMENTS, &body).map(drop)
      };
      let drawn = || -> Result<Option<bool>, Error> {
         let recorded = ask(self.shell, token, "GET", ELEMENTS, &[])?;
         let recorded = serde_json::from_str::<Recorded>(&recorded).map_err(|_| shape(ELEMENTS))?;
         Ok((!recorded.elements.is_empty()).then(|| {
            recorded
               .elements
               .iter()
               .any(|seen| seen.path.iter().any(|id| id == DIALOG))
         }))
      };

      record(true)?;
      ask(self.shell, token, "POST", ACTIONS, &dispatch)?;
      let opened = wait("Discord drawing its keyboard shortcuts", DRAWN, || {
         drawn().ok().flatten().filter(|&shown| shown)
      });
      if opened.is_err() {
         report.failures.push(format!(
            "dispatching {SHORTCUTS} drew no keyboard shortcuts dialog"
         ));
      } else {
         ask(self.shell, token, "POST", ACTIONS, &dispatch)?;
         let closed = wait("Discord closing its keyboard shortcuts", DRAWN, || {
            let shown = drawn().ok().flatten();
            let _ = record(true);
            shown.filter(|&shown| !shown)
         });
         if closed.is_err() {
            report.failures.push(format!(
               "dispatching {SHORTCUTS} again left the keyboard shortcuts dialog open"
            ));
         }
      }
      record(false)
   }

   /// block-keywords drops the event, so Discord never stores the message.
   fn block_keywords(&self, token: &str, report: &mut Report) -> Result<(), Error> {
      const SETTING: &str = "/plugins/block-keywords/setting";
      let set = serde_json::to_vec(&Set {
         key:   "blockedWords",
         value: Chosen::Text("spoiler".to_owned()),
      })
      .map_err(|_| {
         Error::Shape {
            path: SETTING.to_owned(),
         }
      })?;
      ask(self.shell, token, "POST", SETTING, &set)?;

      let blocked = self.push(&Push::Say("a huge SPOILER"))?;
      let kept = self.push(&Push::Say("nothing to see"))?;
      wait("Discord storing a message", TAKEN, || {
         self.content(kept).map(drop)
      })?;
      if self.content(blocked).is_some() {
         report
            .failures
            .push("block-keywords let a message with a blocked word into Discord".to_owned());
      }
      Ok(())
   }

   /// Turns on every plugin that is off and supported here, and fails where
   /// one then stays off.
   fn plugins(&self, token: &str) -> Result<Report, Error> {
      let shell = self.shell;
      let mut report = Report::default();
      let list = || {
         ask(shell, token, "GET", "/plugins", &[]).and_then(|plugins| {
            serde_json::from_str::<Vec<Plugin>>(&plugins).map_err(|_| {
               Error::Shape {
                  path: "/plugins".to_owned(),
               }
            })
         })
      };

      let off = list()?
         .into_iter()
         .filter(|plugin| plugin.supported && !plugin.enabled)
         .collect::<Vec<_>>();
      for plugin in &off {
         let path = format!("/plugins/{}/enable", plugin.name);
         if let Err(error) = ask(shell, token, "POST", &path, &[]) {
            report
               .failures
               .push(format!("plugin {} did not turn on: {error}", plugin.name));
         }
      }
      if !off.is_empty() {
         thread::sleep(probe::SETTLE);
      }

      let listed = list()?;
      let built = fs::read_dir(self.data.join("sunbird").join("plugins"))
         .into_iter()
         .flatten()
         .filter_map(Result::ok)
         .filter(|entry| entry.path().extension().is_some_and(|kind| kind == "wasm"))
         .count();
      let started = listed
         .iter()
         .filter(|plugin| plugin.enabled && plugin.error.is_none())
         .count();
      let unsupported = listed.iter().filter(|plugin| !plugin.supported).count();
      report.notes.push(format!(
         "{started} of {} supported plugins started ({} turned on here), {unsupported} not \
          supported on this client",
         listed.len() - unsupported,
         off.len()
      ));
      for plugin in listed
         .iter()
         .filter(|plugin| plugin.supported && !plugin.enabled)
      {
         report.failures.push(format!(
            "plugin {} stayed off after it was turned on",
            plugin.name
         ));
      }
      if listed.len() < built {
         report.failures.push(format!(
            "the client lists {} plugins of the {built} in its folder",
            listed.len()
         ));
      }
      Ok(report)
   }

   /// Runs every step, and reports what did not hold.
   ///
   /// # Errors
   ///
   /// When the client never comes up, or the debug shell or Microcord cannot
   /// be asked.
   pub fn run(&self) -> Result<Report, Error> {
      let shell = self.shell;
      let home = self.data.join("sunbird");
      let token = wait("the debug shell's token", START, || {
         fs::read_to_string(home.join("debug-shell-token"))
            .ok()
            .filter(|token| !token.trim().is_empty())
      })?;
      let token = token.trim();
      wait("the account signing in", START, || {
         probe::count(shell, token, "SELECT k FROM guilds")
            .ok()
            .filter(|&servers| servers > 0)
      })?;
      probe::check_test_guilds(shell, token)?;
      // Plugins start once the account is in.
      thread::sleep(probe::SETTLE);

      let mut report = self.plugins(token)?;
      report.take(probe::probe(shell, token)?);

      let spot = &self.microcord;
      let link = format!("discord://-/channels/{}/{}", spot.server, spot.channel);
      let mut second = Command::new(self.client)
         .arg(&link)
         .stdout(Stdio::null())
         .stderr(Stdio::null())
         .spawn()
         .map_err(|source| {
            Error::Io {
               path: self.client.to_owned(),
               source,
            }
         })?;
      // A second start hands its link to the running client and ends, on
      // some builds only when that client does.
      thread::spawn(move || second.wait());

      probe::record_elements(shell, token, true)?;
      let mut drawn = Report::default();
      report.take(probe::check_canary(shell, token, self.canary, || {
         let start = Instant::now();

         loop {
            let log = ask(shell, token, "GET", "/logs", &[])?;
            let remaining = (DRAWN + probe::DRAW).saturating_sub(start.elapsed());
            let initialized = log.contains("canary: got cache");
            let drew_message = log.contains("canary: drew message-");
            if remaining.is_zero() || (initialized && drew_message) {
               let drew_slots = probe::drawn_slots(shell, token)?.is_none_or(|drawn| {
                  probe::ALWAYS_SLOTS
                     .iter()
                     .chain(&probe::CHANNEL_SLOTS)
                     .all(|(slot, name)| {
                        !log.contains(&format!("canary: got {name}")) || drawn.contains(slot)
                     })
               });
               if remaining.is_zero() || drew_slots {
                  let row = home.join("plugins/horizontal-server-list.wasm").is_file();
                  drawn = probe::placed(shell, token, &log, row)?;
                  return Ok(log);
               }
            }

            thread::sleep(remaining.min(Duration::from_millis(250)));
         }
      })?);
      probe::record_elements(shell, token, false)?;
      report.take(drawn);

      self.game_activity_toggle(token, &mut report)?;
      self.gpui_action(token, &mut report)?;
      report.take(probe::buttons(shell, token)?);

      for text in SAID {
         self.taken(token, &Push::Say(text))?;
      }
      let last = self.taken(token, &Push::Say(LONGEST))?;
      self.taken(token, &Push::Edit(last, "edited by the harness"))?;
      self.taken(token, &Push::Delete(last))?;
      let mut random = Random(self.seed.max(1));
      for _ in 0..RANDOM {
         self.taken(token, &Push::Say(&random.message()))?;
      }
      report.notes.push(format!("{RANDOM} random messages taken"));

      self.clear_urls(&mut report)?;
      self.block_keywords(token, &mut report)?;
      self.no_blocked_messages(token, &mut report)?;

      report.take(probe::probe(shell, token)?);
      Ok(report)
   }
}
