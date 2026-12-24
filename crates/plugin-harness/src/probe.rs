//! Checks a running client through its debug shell: that Sunbird's hooks
//! landed, that its plugins started, and that the rows of its cache the
//! plugins read still parse as the rows the harness's Discord writes.
//!
//! [`probe`] only reads. Nothing a client sends is printed or kept, beyond
//! the names of hooks, plugins and JSON fields: the console blanks every
//! string and number of a cache row before it leaves. [`canary`] installs the
//! canary plugin, reads what it logged, and takes it out again. [`buttons`]
//! presses every button every plugin holds, which acts as the account, so it
//! runs only on the harness's own.

use std::{
   collections::BTreeSet,
   io::{
      self,
      Read as _,
      Write as _,
   },
   net::TcpStream,
   thread,
   time::{
      Duration,
      Instant,
   },
};

use phoenix_runtime::{
   Chosen,
   MountSlot,
};
use serde::{
   Deserialize,
   Serialize,
};

use crate::cache::Table;

#[derive(Debug, flub::Error)]
pub enum Error {
   #[error("{path}: {source}")]
   Io { path: String, source: io::Error },
   #[error("{path}: the server answered {status}")]
   Status { path: String, status: String },
   #[error("{path}: unexpected response")]
   Shape { path: String },
   #[error(
      "buttons are pressed only on the harness's account, and this one is in {servers} real \
       servers"
   )]
   Real { servers: usize },
   #[error("{what} did not happen in {seconds} seconds")]
   Never { what: &'static str, seconds: u64 },
   #[error("{step} did not finish in {} seconds", SCRIPT.as_secs())]
   Slow { step: &'static str },
}

/// What a probe found.
#[derive(Default)]
pub struct Report {
   /// What must hold before a build is pinned.
   pub failures: Vec<String>,
   pub notes:    Vec<String>,
}

impl Report {
   pub fn take(&mut self, other: Self) {
      self.failures.extend(other.failures);
      self.notes.extend(other.notes);
   }
}

#[derive(Deserialize)]
struct Patch {
   name:  String,
   error: Option<String>,
}

#[derive(Deserialize)]
struct Health {
   patches:     Vec<Patch>,
   /// The workspace overlay hook actually ran, as reported by desktop loaders.
   window_seen: Option<bool>,
   /// Slots where Discord actually rendered a plugin button (absent on older
   /// loaders and mobile clients).
   #[serde(default)]
   drawn_slots: Option<Vec<MountSlot>>,
}

/// Slots always visible on screen (even on the Friends / Home view).
pub const ALWAYS_SLOTS: [(MountSlot, &str); 2] = [
   (MountSlot::AccountActions, "account-actions"),
   (MountSlot::ServerList, "server-list"),
];

/// Slots visible while a guild text channel is open (`GifPicker` only draws
/// while its popout is open).
pub const CHANNEL_SLOTS: [(MountSlot, &str); 2] = [
   (MountSlot::ComposerActions, "composer-actions"),
   (MountSlot::HeaderActions, "header-actions"),
];

/// Slots the client at `shell` reports as drawn, or `None` when the loader
/// does not report `drawn_slots`.
///
/// # Errors
///
/// When `/health` cannot be read or parsed.
pub fn drawn_slots(shell: &str, token: &str) -> Result<Option<Vec<MountSlot>>, Error> {
   Ok(health(shell, token)?.drawn_slots)
}

fn health(shell: &str, token: &str) -> Result<Health, Error> {
   let reply = ask(shell, token, "GET", "/health", &[])?;
   serde_json::from_str(&reply).map_err(|_| Error::Shape {
      path: "/health".to_owned(),
   })
}

#[derive(Deserialize)]
pub struct Plugin {
   pub name:      String,
   pub enabled:   bool,
   pub supported: bool,
   pub error:     Option<String>,
}

/// The most fields of a table the harness does not write that a report names.
const CROWD: usize = 12;

/// How long an answer of the debug shell may take.
const WAIT: Duration = Duration::from_secs(40);

/// One request to the debug shell at `shell`, and the body of its answer.
pub fn ask(shell: &str, token: &str, method: &str, path: &str, body: &[u8]) -> Result<String, Error> {
   request(shell, Auth::Shell(token), method, path, body)
}

#[derive(Clone, Copy)]
pub enum Auth<'a> {
   Shell(&'a str),
   Microcord(&'a str),
}

pub fn request(
   address: &str,
   auth: Auth<'_>,
   method: &str,
   path: &str,
   body: &[u8],
) -> Result<String, Error> {
   let failed = |source| {
      Error::Io {
         path: path.to_owned(),
         source,
      }
   };
   let (header, token) = match auth {
      Auth::Shell(token) => ("X-Sunbird-Token", token),
      Auth::Microcord(token) => ("Content-Type: application/json\r\nAuthorization", token),
   };
   let mut stream = TcpStream::connect(address).map_err(failed)?;
   stream.set_read_timeout(Some(WAIT)).map_err(failed)?;
   write!(
      stream,
      "{method} {path} HTTP/1.1\r\nHost: {address}\r\n{header}: {token}\r\nContent-Length: \
       {}\r\nConnection: close\r\n\r\n",
      body.len()
   )
   .map_err(failed)?;
   stream.write_all(body).map_err(failed)?;
   let mut answer = Vec::new();
   stream.read_to_end(&mut answer).map_err(failed)?;

   let answer = String::from_utf8_lossy(&answer);
   let (head, body) = answer.split_once("\r\n\r\n").unwrap_or((&answer, ""));
   let status = head.lines().next().unwrap_or_default();
   if !matches!(status.split(' ').nth(1), Some("200" | "201" | "204")) {
      return Err(Error::Status {
         path:   path.to_owned(),
         status: status.to_owned(),
      });
   }
   Ok(body.to_owned())
}

/// Probes the client whose debug shell listens at `shell` (`host:port`) and
/// takes `token`.
///
/// # Errors
///
/// When the debug shell cannot be asked, which says nothing about Discord.
pub fn probe(shell: &str, token: &str) -> Result<Report, Error> {
   let mut report = Report::default();
   let shape = |path: &str| {
      Error::Shape {
         path: path.to_owned(),
      }
   };

   let health = health(shell, token)?;
   report
      .notes
      .push(format!("{} hooks recorded", health.patches.len()));
   for patch in health.patches {
      if let Some(error) = patch.error {
         report
            .failures
            .push(format!("hook {} did not land: {error}", patch.name));
      }
   }

   let plugins = ask(shell, token, "GET", "/plugins", &[])?;
   let plugins = serde_json::from_str::<Vec<Plugin>>(&plugins).map_err(|_| shape("/plugins"))?;
   for plugin in plugins.iter().filter(|plugin| plugin.enabled) {
      if let Some(error) = &plugin.error {
         report
            .failures
            .push(format!("plugin {} did not start: {error}", plugin.name));
      }
   }

   if count(shell, token, "SELECT k FROM guilds")? == 0 {
      report
         .failures
         .push("the cache holds no server, so the client is signed out".to_owned());
   }
   if count(shell, token, PRELOADED)? == 0 {
      report
         .failures
         .push("the cache holds no PreloadedUserSettings".to_owned());
   }
   for table in Table::CHECKED {
      let name = table.name();
      let mut extra = BTreeSet::new();
      for row in blank_rows(shell, token, table)? {
         match table.check(&row) {
            Ok(fields) => extra.extend(fields),
            Err(drift) => {
               report
                  .failures
                  .push(format!("{name} no longer fits: {drift}"));
               break;
            },
         }
      }
      if extra.len() > CROWD {
         report
            .notes
            .push(format!("{name} also keeps {} other fields", extra.len()));
      } else {
         for field in extra {
            report.notes.push(format!("{name} also keeps {field}"));
         }
      }
   }
   Ok(report)
}

const PRELOADED: &str = "SELECT k FROM user_settings_proto WHERE k = 'settings.preloaded'";

const SCRIPT: Duration = Duration::from_secs(20);
/// How long the client gets to take in a message or an ack.
pub const SETTLE: Duration = Duration::from_secs(4);

/// How many rows `query` finds in the client's cache.
pub fn count(shell: &str, token: &str, query: &str) -> Result<usize, Error> {
   let found = script(
      shell,
      token,
      "counting cache rows",
      &format!("return (await phoenix.stores.sql({query:?})).length;"),
   )?;
   found.parse().map_err(|_| {
      Error::Shape {
         path: "/eval".to_owned(),
      }
   })
}

/// Up to 50 of `table`'s values in the client's cache, as JSON. The console
/// blanks every string and zeroes every number before they leave it, which
/// keeps a field's type and drops the account's data.
fn blank_rows(shell: &str, token: &str, table: Table) -> Result<Vec<String>, Error> {
   let query = format!("SELECT CAST(v AS TEXT) AS v FROM {} LIMIT 50", table.name());
   let found = script(
      shell,
      token,
      "reading the cache",
      &format!(
         r#"const blank = value => value === null ? null
               : Array.isArray(value) ? value.slice(0, 3).map(blank)
               : typeof value === "object"
                  ? Object.fromEntries(Object.entries(value).map(([key, inner]) => [key, blank(inner)]))
               : typeof value === "string" ? ""
               : typeof value === "number" ? 0
               : value;
            const rows = await phoenix.stores.sql({query:?});
            return JSON.stringify(rows.map(row => JSON.stringify(blank(JSON.parse(row.v)))));"#
      ),
   )?;
   serde_json::from_str::<Vec<String>>(&found).map_err(|_| {
      Error::Shape {
         path: format!("the cache's {}", table.name()),
      }
   })
}

/// Runs `body`, the body of an async function, in the client's console and
/// returns what it returns. The console logs what it is sent and what it
/// answers, so `body` and its result must hold no secret.
fn script(shell: &str, token: &str, step: &'static str, body: &str) -> Result<String, Error> {
   let run = format!(
      "globalThis.__probed = undefined; (async () => {{{body}}})().then(done => {{ \
       globalThis.__probed = String(done); }}, failed => {{ globalThis.__probed = 'ERR ' + \
       failed; }}); 'started'"
   );
   ask(shell, token, "POST", "/eval", run.as_bytes())?;
   let start = Instant::now();
   let mut poll = Duration::from_millis(25);

   while start.elapsed() < SCRIPT {
      thread::sleep(poll.min(SCRIPT.saturating_sub(start.elapsed())));
      poll = (poll * 2).min(Duration::from_millis(500));
      let done = ask(shell, token, "POST", "/eval", b"globalThis.__probed")?;
      if done != "undefined" {
         return Ok(done);
      }
   }

   Err(Error::Slow { step })
}

#[derive(Serialize)]
pub struct Press {
   pub slot: MountSlot,
}

#[derive(Serialize)]
pub struct Set<'a> {
   pub key:   &'a str,
   pub value: Chosen,
}

/// How long the canary gets to start and Discord to draw a frame with it.
pub const DRAW: Duration = Duration::from_secs(6);

/// Installs `wasm`, the built `plugins/canary`, on the client at `shell` and
/// reads from the log which places it got and which Discord drew.
///
/// Keep a text message and its header visible. Each message decoration must
/// draw, even if Discord also drew decorations elsewhere. A refusal fails
/// unless the client's platform has no such place.
///
/// # Errors
///
/// When the debug shell cannot be asked or does not take the plugin.
pub fn canary(shell: &str, token: &str, wasm: &[u8]) -> Result<Report, Error> {
   check_canary(shell, token, wasm, || {
      thread::sleep(DRAW);
      ask(shell, token, "GET", "/logs", &[])
   })
}

pub fn check_canary(
   shell: &str,
   token: &str,
   wasm: &[u8],
   read: impl FnOnce() -> Result<String, Error>,
) -> Result<Report, Error> {
   let before = ask(shell, token, "GET", "/logs", &[])?;
   ask(shell, token, "PUT", "/plugins/canary", wasm)?;

   let result = ask(shell, token, "POST", "/plugins/canary/enable", &[]).and_then(|_| read());
   let frame = health(shell, token);

   ask(shell, token, "DELETE", "/plugins/canary", &[])?;
   let log = result?;
   let frame = frame?;
   let mut report = Report::default();

   let Some((start, run)) = log
      .rsplit_once("[canary] canary: start ")
      .and_then(|(_, rest)| rest.split_once('\n'))
      .filter(|(start, _)| !before.contains(*start))
   else {
      report
         .failures
         .push("no fresh canary start in the log".to_owned());
      return Ok(report);
   };

   let mut missing = vec![
      "message-content",
      "message-content-markup",
      "message-header",
   ];

   match start.split_once(' ') {
      Some(("desktop", _)) => missing.push("message-text"),
      Some(("mobile", _)) => {},
      _ => {
         report.failures.push("unknown canary client".to_owned());
         return Ok(report);
      },
   }

   let said = run
      .lines()
      .filter_map(|line| line.split_once("[canary] canary: ").map(|(_, text)| text))
      .collect::<Vec<_>>();

   for &line in &said {
      if let Some(place) = line.strip_prefix("drew ") {
         missing.retain(|name| *name != place);
      } else if line.starts_with("refused ") && !line.ends_with(": not-on-this-platform") {
         report.failures.push(line.to_owned());
         continue;
      }

      report.notes.push(line.to_owned());
   }

   if !missing.is_empty() {
      report.failures.push(format!(
         "missing draws for {}, keep a text message and its header visible",
         missing.join(", ")
      ));
   }

   // A hook on the call popout alone also reports a successful install.
   // Check after the canary has given the workspace time to render.
   if frame.window_seen == Some(false) {
      report
         .failures
         .push("the workspace overlay hook never ran".to_owned());
   }
   if let Some(drawn) = frame.drawn_slots {
      let in_channel = said.iter().any(|line| line.starts_with("drew message-"));
      for (slot, name) in ALWAYS_SLOTS.into_iter().chain(CHANNEL_SLOTS) {
         if drawn.contains(&slot) {
            report.notes.push(format!("drew {name}"));
         } else if said.iter().any(|line| *line == format!("got {name}"))
            && (ALWAYS_SLOTS.contains(&(slot, name)) || in_channel)
         {
            report.failures.push(format!(
               "slot {name} was accepted by mount() but Discord never drew it"
            ));
         }
      }
   }

   Ok(report)
}

#[derive(Serialize)]
struct Record {
   record: bool,
   reset:  bool,
}

#[derive(Deserialize)]
struct Recorded {
   supported: bool,
   elements:  Vec<Seen>,
}

#[derive(Deserialize)]
struct Seen {
   path: Vec<String>,
}

/// Has the client record the ID path of each container it lays out, or stop.
pub fn record_elements(shell: &str, token: &str, record: bool) -> Result<(), Error> {
   const PATH: &str = "/themes/elements";
   let body = serde_json::to_vec(&Record {
      record,
      reset: record,
   })
   .map_err(|_| {
      Error::Shape {
         path: PATH.to_owned(),
      }
   })?;
   ask(shell, token, "POST", PATH, &body).map(drop)
}

/// A slot whose buttons Sunbird names.
struct Place {
   slot:   &'static str,
   /// The hook that draws them.
   hook:   &'static str,
   /// Of their element IDs.
   prefix: &'static str,
   /// The ID of Discord's element they are drawn inside.
   anchor: &'static str,
}

const PLACES: [Place; 3] = [
   Place {
      slot:   "composer-actions",
      hook:   "composer_buttons",
      prefix: "sunbird-composer-",
      anchor: "emoji-tooltip",
   },
   Place {
      slot:   "account-actions",
      hook:   "user_panel",
      prefix: "sunbird-account-",
      anchor: "account-row",
   },
   Place {
      slot:   "header-actions",
      hook:   "toolbar",
      prefix: "sunbird-header-",
      anchor: "channel-header",
   },
];

/// Fails where a slot the canary got, by its `log`, laid out none of its
/// buttons, or one outside the element that slot's buttons go in. Reads what
/// [`record_elements`] recorded.
pub fn placed(shell: &str, token: &str, log: &str, row: bool) -> Result<Report, Error> {
   const PATH: &str = "/themes/elements";
   let got = PLACES
      .into_iter()
      .filter(|place| log.contains(&format!("canary: got {}", place.slot)))
      .collect::<Vec<_>>();
   let mut report = Report::default();
   let start = Instant::now();

   let row_drawn = |recorded: &Recorded| {
      !row
         || recorded.elements.iter().any(|seen| {
            seen
               .path
               .last()
               .is_some_and(|id| id == "sunbird-server-row")
         })
   };
   let recorded = loop {
      let answer = ask(shell, token, "GET", PATH, &[])?;
      let recorded = serde_json::from_str::<Recorded>(&answer).map_err(|_| {
         Error::Shape {
            path: PATH.to_owned(),
         }
      })?;
      let all = got.iter().all(|place| {
         recorded.elements.iter().any(|seen| {
            seen
               .path
               .last()
               .is_some_and(|id| id.starts_with(place.prefix))
         })
      });
      if !recorded.supported || (all && row_drawn(&recorded)) || start.elapsed() >= DRAW {
         break recorded;
      }
      thread::sleep(Duration::from_millis(250));
   };
   if !recorded.supported {
      report
         .notes
         .push("this client records no element paths, so button places are unchecked".to_owned());
      return Ok(report);
   }

   if !row_drawn(&recorded) {
      report
         .failures
         .push("horizontal-server-list never laid out its row".to_owned());
   }
   for Place {
      slot,
      hook,
      prefix,
      anchor,
   } in got
   {
      let paths = recorded
         .elements
         .iter()
         .filter(|seen| seen.path.last().is_some_and(|id| id.starts_with(prefix)))
         .map(|seen| &seen.path)
         .collect::<Vec<_>>();
      match paths
         .iter()
         .find(|path| !path.iter().any(|id| id == anchor))
      {
         _ if paths.is_empty() => {
            report.failures.push(format!(
               "{hook}: Discord laid out none of the {slot} buttons, which go in {anchor}"
            ));
         },
         Some(path) => {
            report.failures.push(format!(
               "{hook}: a {slot} button was laid out outside {anchor}, at {}",
               path.join(" > ")
            ));
         },
         None => {
            report.notes.push(format!(
               "{slot}: {} buttons laid out inside {anchor}",
               paths.len()
            ));
         },
      }
   }
   Ok(report)
}

/// A real id holds the millisecond it was made in above its low 22 bits, and
/// Discord made its first server months after its 2015 epoch, so every real
/// one sits past 1 << 52 (12 days in). The harness counts its ids up from
/// 1 << 50.
const MADE: u32 = 52;

/// Check before enabling plugins or changing any settings on a live client.
pub fn check_test_guilds(shell: &str, token: &str) -> Result<(), Error> {
   let real = count(
      shell,
      token,
      &format!("SELECT k FROM guilds WHERE CAST(k AS INTEGER) >> {MADE} != 0"),
   )?;
   if real > 0 {
      return Err(Error::Real { servers: real });
   }
   Ok(())
}

/// Presses every button of every plugin that is on, and fails where a plugin
/// then holds an error or a hook no longer stands.
///
/// # Errors
///
/// When the debug shell cannot be asked, or the account is not the harness's.
pub fn buttons(shell: &str, token: &str) -> Result<Report, Error> {
   let shape = |path: &str| {
      Error::Shape {
         path: path.to_owned(),
      }
   };
   check_test_guilds(shell, token)?;

   let plugins = ask(shell, token, "GET", "/plugins", &[])?;
   let plugins = serde_json::from_str::<Vec<Plugin>>(&plugins).map_err(|_| shape("/plugins"))?;
   let mut report = Report::default();
   let mut pressed = 0_usize;
   for plugin in plugins.iter().filter(|plugin| plugin.enabled) {
      let path = format!("/plugins/{}/buttons", plugin.name);
      let slots = ask(shell, token, "GET", &path, &[])?;
      let slots = serde_json::from_str::<Vec<MountSlot>>(&slots).map_err(|_| shape(&path))?;
      for slot in slots {
         let press = serde_json::to_vec(&Press { slot }).map_err(|_| shape(&path))?;
         if let Err(error) = ask(shell, token, "POST", &path, &press) {
            report
               .failures
               .push(format!("{} did not take a press: {error}", plugin.name));
         }
         pressed += 1;
      }
   }
   report.notes.push(format!("{pressed} buttons pressed"));
   thread::sleep(SETTLE);

   let after = probe(shell, token)?;
   report.failures.extend(after.failures);
   Ok(report)
}
