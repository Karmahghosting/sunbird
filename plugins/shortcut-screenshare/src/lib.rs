use std::cell::{Cell, RefCell};

use exports::sunbird::plugin::ui_handler;
use sunbird::plugin::{
   discord::{Share, ShareSource, last_share, share_sources},
   discord_write::{set_account_switch, share_screen, stop_stream},
   gateway::{Filter, Payload, Subscription, subscribe},
   global_shortcuts::{add_shortcut, record_shortcut},
   host::{current_user, now, sleep},
   json,
   settings::{self, Choice, Kind, Select, Spec, SwitchSpec, Value, define},
   storage, stores,
   types::Place,
   ui::{Mounted, Shortcut, toast},
};
use sunbird_sdk::{AccountSwitch, Event, FromJson, ToJson, USER_SETTINGS, UserSettings};

#[derive(Clone, Copy, PartialEq, Eq, sunbird_sdk::Tag)]
enum Hook {
   Screen,
   Device,
   Game,
   Stop,
   NextScreen,
   SwitchSource,
   Audio,
   Preview,
   /// The account's voice state from the gateway.
   Voice,
}

struct Binding {
   tag: Hook,
   key: &'static str,
   label: &'static str,
}

impl Binding {
   fn title(&self) -> &str {
      self.label.split_once('\n').map_or(self.label, |(title, _)| title)
   }
}

const fn bind(tag: Hook, key: &'static str, label: &'static str) -> Binding {
   Binding { tag, key, label }
}

const SHORTCUTS: &[Binding] = &[
   bind(Hook::Screen, "bind:screen", "Toggle Stream Screen\nShare the default display"),
   bind(Hook::Device, "bind:device", "Toggle Stream Device\nShare the camera or capture card"),
   bind(Hook::Game, "bind:game", "Toggle Stream Game\nShare the foreground window"),
   bind(Hook::Stop, "bind:stop", "Stop Stream\nEnd the current stream"),
   bind(Hook::NextScreen, "bind:next-screen", "Next Screen\nCycle through displays"),
   bind(Hook::SwitchSource, "bind:switch-source",
      "Toggle Switch Source\nSwitch between the foreground window and the default display"),
   bind(Hook::Audio, "bind:audio", "Toggle Audio\nTurn stream audio on or off"),
   bind(Hook::Preview, "bind:preview", "Toggle Preview\nRestart the stream with previews on or off"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
   Screen,
   Device,
   Game,
}

impl Source {
   const fn name(self) -> &'static str {
      match self {
         Self::Screen => "screen",
         Self::Device => "device",
         Self::Game => "game",
      }
   }

   /// Where Toggle Switch Source goes from here.
   const fn next(self) -> Self {
      match self {
         Self::Screen => Self::Game,
         Self::Device | Self::Game => Self::Screen,
      }
   }

   /// What a share of `id` captures. A window is taken for the game, the
   /// only window this plugin shares.
   fn of(id: &str) -> Option<Self> {
      if id.starts_with("screen-handle:") {
         Some(Self::Screen)
      } else if id.starts_with("camera:") {
         Some(Self::Device)
      } else if id.starts_with("window:") {
         Some(Self::Game)
      } else {
         None
      }
   }
}

const AUDIO: &str = "audio";
const PREVIEW: &str = "preview";
const DISPLAY: &str = "display";
const DEVICE: &str = "device";
const IF_STREAMING: &str = "if-streaming";
const TOASTS: &str = "toasts";
const RESTART_GAP_MS: u32 = 1_000;
const RESTART_CHECK_MS: u32 = 1_500;
/// Discord writes its cache every 2.5 s or so (3.8 s at the 90th
/// percentile), so a read sooner than this after a setting change can still
/// hold the old value.
const CACHE_LAG_MS: u64 = 5_000;

/// The account's voice call, as this client's gateway events tell it.
#[derive(Clone, Default, PartialEq, Eq)]
struct Voice {
   guild:     Option<String>,
   channel:   Option<String>,
   streaming: bool,
}

#[derive(Default)]
struct Account {
   me:      Option<String>,
   session: Option<String>,
   voice:   Voice,
}

thread_local! {
   static BINDS: RefCell<Vec<Mounted>> = const { RefCell::new(Vec::new()) };
   static HOOKS: RefCell<Vec<Subscription>> = const { RefCell::new(Vec::new()) };
   static ACCOUNT: RefCell<Account> = RefCell::new(Account::default());
   static RECORDING: Cell<Option<Hook>> = const { Cell::new(None) };
   /// Counts recordings started, so only the latest one saves what it got.
   static RECORDINGS: Cell<u32> = const { Cell::new(0) };
   static CANCEL_RESTART: Cell<bool> = const { Cell::new(false) };
   static BUSY: Cell<bool> = const { Cell::new(false) };
   /// The preview setting this plugin wrote last and when, which the cache
   /// may not hold yet.
   static PREVIEWS_WRITTEN: Cell<Option<(bool, u64)>> = const { Cell::new(None) };
}

#[derive(PartialEq, Eq, FromJson, ToJson)]
struct Keys {
   key:   String,
   ctrl:  bool,
   shift: bool,
   alt:   bool,
}

fn notice(text: &str) {
   if !matches!(settings::get(TOASTS), Value::Switch(false)) {
      toast(text);
   }
}

fn stored_keys(bind: &Binding) -> Option<Keys> {
   storage::get(bind.key).and_then(|text| Keys::parse(&text))
}

fn shown(keys: &Keys) -> String {
   let ctrl = if keys.ctrl { "Ctrl+" } else { "" };
   let shift = if keys.shift { "Shift+" } else { "" };
   let alt = if keys.alt { "Alt+" } else { "" };
   let mut chars = keys.key.chars();
   let Some(first) = chars.next() else {
      return String::new();
   };
   format!(
      "{ctrl}{shift}{alt}{}{}",
      first.to_uppercase(),
      chars.as_str()
   )
}

fn audio_on() -> bool {
   storage::get(AUDIO).is_none_or(|text| text != "false")
}

/// The account's call, or None outside one.
fn call() -> Option<Voice> {
   let voice = ACCOUNT.with_borrow(|account| account.voice.clone());
   voice.channel.is_some().then_some(voice)
}

async fn previews_disabled() -> Option<bool> {
   if let Some((written, at)) = PREVIEWS_WRITTEN.get()
      && now().saturating_sub(at) < CACHE_LAG_MS
   {
      return Some(written);
   }
   let rows = stores::sql(USER_SETTINGS.to_owned(), Vec::new())
      .await
      .ok()?;
   match rows.rows.first().and_then(|row| row.first()) {
      Some(stores::Cell::Blob(proto)) => Some(UserSettings::new(proto).disables_stream_previews()),
      _ => None,
   }
}

fn selected(key: &str) -> String {
   match settings::get(key) {
      Value::Text(text) => text,
      _ => String::new(),
   }
}

/// The Default Display or Default Device choice. Storage keeps it too, since
/// a select whose option is gone, as an unplugged camera's is when the plugin
/// starts, reads as Default.
fn chosen(key: &str) -> String {
   storage::get(&format!("chosen:{key}"))
      .and_then(|text| String::parse(&text))
      .unwrap_or_else(|| selected(key))
}

// A missing selection must never silently share a different monitor or webcam.
fn chosen_index(list: &[ShareSource], key: &str) -> Result<usize, String> {
   let wanted = chosen(key);
   if wanted.is_empty() && !list.is_empty() {
      return Ok(0);
   }
   list
      .iter()
      .position(|source| source.id == wanted)
      .ok_or_else(|| {
         if key == DISPLAY {
            "The chosen display isn't connected".to_owned()
         } else {
            "The chosen camera isn't connected".to_owned()
         }
      })
}

const UNKNOWN_SHARE: &str = "Discord didn't say what the stream shares, so it wasn't switched";

fn running() -> Option<Voice> {
   call().filter(|voice| voice.streaming)
}

async fn start(source: Source) {
   let Some(voice) = call() else {
      return notice("No active call to start screenshare!");
   };
   if !voice.streaming {
      return share(source, false).await;
   }
   if selected(IF_STREAMING) != "switch" {
      return stop().await;
   }
   let Some(current) = last_share().and_then(|share| Source::of(&share.source)) else {
      return notice(UNKNOWN_SHARE);
   };
   let target = if current == source { current.next() } else { source };
   share(target, true).await;
}

async fn source_id(source: Source) -> Result<String, String> {
   let list = share_sources().await?;
   match source {
      Source::Screen => Ok(list.screens[chosen_index(&list.screens, DISPLAY)?].id.clone()),
      Source::Device => Ok(list.cameras[chosen_index(&list.cameras, DEVICE)?].id.clone()),
      Source::Game => Ok(list.front_window.ok_or("No available sources for type game!")?.id),
   }
}

async fn share(source: Source, switching: bool) {
   let result = match source_id(source).await {
      Ok(id) => share_screen(id, Some(audio_on())).await,
      Err(err) => Err(err),
   };
   match result {
      Ok(()) if switching => notice(&format!("Screenshare source switched to {}!", source.name())),
      Ok(()) => notice("Screenshare started!"),
      Err(err) => notice(&format!("Screenshare failed: {err}")),
   }
}

/// The key Discord gives the account's stream in `voice`'s call.
fn stream_key(voice: &Voice) -> Option<String> {
   let user = ACCOUNT
      .with_borrow(|account| account.me.clone())
      .or_else(|| current_user().map(|id| id.to_string()))?;
   let channel = voice.channel.as_ref()?;
   Some(match &voice.guild {
      Some(guild) => format!("guild:{guild}:{channel}:{user}"),
      None => format!("call:{channel}:{user}"),
   })
}

async fn stop() {
   CANCEL_RESTART.set(true);
   let Some(key) = running().as_ref().and_then(stream_key) else {
      return notice("No active screenshare to stop!");
   };
   match stop_stream(key).await {
      Ok(()) => notice("Screenshare stopped!"),
      Err(err) => notice(&format!("Couldn't stop the screenshare: {err}")),
   }
}

async fn switch_source(next_display: bool) {
   if running().is_none() {
      return notice(if next_display {
         "No active screenshare to switch display on!"
      } else {
         "No active screenshare to switch source on!"
      });
   }
   let Some(share_now) = last_share() else {
      return notice(UNKNOWN_SHARE);
   };
   let Some(current) = Source::of(&share_now.source) else {
      return notice(UNKNOWN_SHARE);
   };
   if !next_display {
      return share(current.next(), true).await;
   }
   let Ok(listed) = share_sources().await else {
      return notice("Screenshare failed: Couldn't list the displays");
   };
   let screens = listed.screens;
   let at = if current == Source::Screen {
      if screens.len() < 2 {
         return notice("No other display to switch to!");
      }
      let Some(at) = screens.iter().position(|s| s.id == share_now.source) else {
         return notice(UNKNOWN_SHARE);
      };
      (at + 1) % screens.len()
   } else {
      match chosen_index(&screens, DISPLAY) {
         Ok(at) => at,
         Err(err) => return notice(&format!("Screenshare failed: {err}")),
      }
   };
   match share_screen(screens[at].id.clone(), Some(audio_on())).await {
      Ok(()) => notice(&format!("Screenshare switched to Display {}!", at + 1)),
      Err(err) => notice(&format!("Screenshare failed: {err}")),
   }
}

async fn toggle_audio() {
   let voice = running();
   let live = voice.as_ref().and_then(|_| last_share());
   // A running share flips the sound it has, which a share from Discord's
   // picker didn't take from Share Audio.
   let on = !live.as_ref().map_or_else(audio_on, |share| share.sound);
   if let Err(err) = storage::set(AUDIO, if on { "true" } else { "false" }) {
      return notice(&format!("Couldn't save Share Audio: {}", err.name()));
   }
   let toggled = format!(
      "Stream Audio sharing {}!",
      if on { "enabled" } else { "disabled" }
   );
   match live {
      // Sharing the same source again changes the stream's sound in place.
      Some(share) => {
         if let Err(err) = share_screen(share.source, Some(on)).await {
            notice(&format!("{toggled} Couldn't update the screenshare: {err}"));
         } else {
            notice(&toggled);
         }
      },
      None if voice.is_some() => {
         notice(&format!(
            "{toggled} Discord didn't say what the stream shares, so it kept its sound"
         ));
      },
      None => notice(&toggled),
   }
   define_page().await;
}

async fn toggle_preview() {
   CANCEL_RESTART.set(false);
   let Some(disabled) = previews_disabled().await else {
      return notice("Couldn't read Discord's stream preview setting");
   };
   if let Err(err) = set_account_switch(
      AccountSwitch::DisableStreamPreviews.name().to_owned(),
      !disabled,
   )
   .await
   {
      return notice(&format!("Couldn't change the stream preview: {err}"));
   }
   PREVIEWS_WRITTEN.set(Some((!disabled, now())));
   define_page().await;
   let toggled = format!(
      "Stream Preview {}!",
      if disabled { "enabled" } else { "disabled" }
   );
   let Some(voice) = running().filter(|_| !CANCEL_RESTART.get()) else {
      return notice(&toggled);
   };
   // Discord reads the preview setting only when a stream starts, so a running
   // one starts again with the source and sound it has. Without them it
   // couldn't start again, so it is left running.
   let (Some(was), Some(key)) = (last_share(), stream_key(&voice)) else {
      return notice(&format!(
         "{toggled} It applies when the screenshare starts again"
      ));
   };
   if let Err(err) = stop_stream(key).await {
      return notice(&format!("Couldn't update the screenshare: {err}"));
   }
   // A start under the same stream key before Discord's server has the stop
   // gets deleted with the old stream (measured on 2.0.100825).
   sleep(RESTART_GAP_MS).await;
   // The stream belongs to the call it was stopped in, and a share started
   // meanwhile is the user's.
   if CANCEL_RESTART.get() || running().is_some() || !same_call(&voice) || !same_share(&was) {
      return notice(&format!(
         "{toggled} The call or stream changed, so it wasn't restarted"
      ));
   }
   if let Err(err) = share_screen(was.source.clone(), Some(was.sound)).await {
      return notice(&format!("Couldn't update the screenshare: {err}"));
   }
   sleep(RESTART_CHECK_MS).await;
   // Never retry a missing stream: the user may have stopped it.
   if running().is_none() || !same_call(&voice) {
      notice(&format!("{toggled} The screenshare isn't running, so the restart wasn't confirmed"));
   } else if !same_share(&was) {
      notice(&format!("{toggled} The screenshare changed, so the restart wasn't confirmed"));
   } else {
      notice(&toggled);
   }
}

fn same_call(then: &Voice) -> bool {
   call().is_some_and(|now| now.guild == then.guild && now.channel == then.channel)
}

fn same_share(then: &Share) -> bool {
   last_share().is_some_and(|now| now.source == then.source && now.sound == then.sound)
}

async fn act(tag: Hook) {
   // Stop must also be able to cancel a pending preview restart.
   if tag == Hook::Stop {
      return stop().await;
   }
   if BUSY.replace(true) {
      return;
   }
   match tag {
      Hook::Screen => start(Source::Screen).await,
      Hook::Device => start(Source::Device).await,
      Hook::Game => start(Source::Game).await,
      Hook::SwitchSource | Hook::NextScreen => switch_source(tag == Hook::NextScreen).await,
      Hook::Audio => toggle_audio().await,
      Hook::Preview => toggle_preview().await,
      Hook::Stop | Hook::Voice => {},
   }
   BUSY.set(false);
}

/// Holds every recorded shortcut again.
fn hold_binds() {
   let mut held = Vec::new();
   for bind in SHORTCUTS {
      let Some(keys) = stored_keys(bind) else {
         continue;
      };
      let shortcut = Shortcut {
         key:   keys.key,
         ctrl:  keys.ctrl,
         shift: keys.shift,
         alt:   keys.alt,
      };
      match add_shortcut(bind.tag.into(), &shortcut) {
         Ok(mounted) => held.push(mounted),
         Err(err) => {
            toast(&format!(
               "Couldn't hold the {} shortcut: {}",
               bind.title(),
               err.name()
            ))
         },
      }
   }
   BINDS.set(held);
}

async fn record(bind: &Binding) {
   // Pressing another shortcut's button takes the recording over, and the
   // host answers the older wait with nothing.
   let this = RECORDINGS.get().wrapping_add(1);
   RECORDINGS.set(this);
   RECORDING.set(Some(bind.tag));
   define_page().await;
   // A later button press took over while the page redrew, and its own
   // recording must not be replaced.
   if RECORDINGS.get() != this {
      return;
   }
   let recorded = record_shortcut().await;
   if RECORDINGS.get() != this {
      return;
   }
   match recorded {
      Ok(Some(shortcut))
         if shortcut.key == "backspace" && !shortcut.ctrl && !shortcut.shift && !shortcut.alt =>
      {
         storage::delete(bind.key);
      },
      Ok(Some(shortcut)) => {
         let keys = Keys {
            key:   shortcut.key,
            ctrl:  shortcut.ctrl,
            shift: shortcut.shift,
            alt:   shortcut.alt,
         };
         // One shortcut runs one action, so it leaves the bind that had it.
         if let Err(err) = storage::set(bind.key, &keys.to_json()) {
            toast(&format!("Couldn't save the shortcut: {}", err.name()));
         } else {
            for other in SHORTCUTS {
               if other.tag != bind.tag && stored_keys(other).as_ref() == Some(&keys) {
                  storage::delete(other.key);
                  toast(&format!(
                     "{} moved from {} to {}",
                     shown(&keys),
                     other.title(),
                     bind.title()
                  ));
               }
            }
         }
      },
      Ok(None) => {},
      Err(err) => toast(&format!("Couldn't record a shortcut: {}", err.name())),
   }
   RECORDING.set(None);
   hold_binds();
   define_page().await;
}

fn spec(key: &str, title: &str, description: &str, kind: Kind) -> Spec {
   Spec {
      key: key.to_owned(),
      title: title.to_owned(),
      description: Some(description.to_owned()),
      kind,
   }
}

fn source_select(key: &str, title: &str, note: &str, items: Vec<ShareSource>) -> Spec {
   let mut options = vec![Choice {
      value: String::new(),
      label: "Default".to_owned(),
   }];
   for (i, item) in items.into_iter().enumerate() {
      let label = if key == DISPLAY {
         format!("Display {} - {}", i + 1, item.name)
      } else {
         item.name
      };
      options.push(Choice {
         value: item.id,
         label,
      });
   }
   let value = chosen(key);
   if !options.iter().any(|item| item.value == value) {
      options.push(Choice {
         value,
         label: format!("{title} (not connected)"),
      });
   }
   spec(
      key,
      title,
      note,
      Kind::Select(Select {
         options,
         default: String::new(),
      }),
   )
}

async fn define_page() {
   let (screens, cameras) = share_sources().await
      .map(|list| (list.screens, list.cameras)).unwrap_or_default();
   let on_off = |on| if on { "On" } else { "Off" };
   let preview = previews_disabled().await.map_or("Unknown", on_off);
   // A recording may change during the two queries above.
   let mut specs = Vec::new();
   for bind in SHORTCUTS {
      let label = if RECORDING.get() == Some(bind.tag) {
         "Press keys... (Esc cancels, Backspace clears)".to_owned()
      } else {
         stored_keys(bind).map_or_else(|| "Set shortcut".to_owned(), |keys| shown(&keys))
      };
      specs.push(spec(bind.key, &label, bind.label, Kind::Button(None)));
   }
   let options = [("stop", "Stop Stream"), ("switch", "Toggle Source")].into_iter()
      .map(|(value, label)| Choice { value: value.to_owned(), label: label.to_owned() })
      .collect();
   specs.extend([
      source_select(DISPLAY, "Default Display", "Screen to share", screens),
      source_select(DEVICE, "Default Device", "Camera or capture card to share", cameras),
      spec(PREVIEW, "Disable Preview", &format!("Restarts an active stream. {preview}"),
         Kind::Button(None)),
      spec(AUDIO, "Share Audio", &format!("Share stream sound. {}", on_off(audio_on())),
         Kind::Button(None)),
      spec(IF_STREAMING, "Keybind Behavior If Already Streaming", "Action during a stream",
         Kind::Select(Select { options, default: "stop".to_owned() })),
      spec(TOASTS, "Show Toasts", "Say what each shortcut did",
         Kind::Switch(SwitchSpec { default: true, holds: None })),
   ]);
   define(&specs);
}

fn text(value: Option<json::Value>) -> Option<String> {
   value.and_then(|value| value.text())
}

fn voice(state: &json::Value, guild: Option<String>) -> Voice {
   Voice {
      guild,
      channel: text(state.get("channel_id")),
      streaming: state.get("self_stream").and_then(|value| value.boolean()) == Some(true),
   }
}

fn follow(payload: &Payload) {
   let json = payload.json();
   ACCOUNT.with_borrow_mut(|account| {
      if payload.event() == Event::Ready.name() {
         CANCEL_RESTART.set(true);
         PREVIEWS_WRITTEN.set(None);
         account.me = text(json.get("user").and_then(|user| user.get("id"))).or(account.me.take());
         account.session = text(json.get("session_id"));
         account.voice = json.get("guilds").into_iter().flat_map(|guilds| guilds.items())
            .find_map(|guild| {
               let state = guild.get("voice_states")?.items().into_iter().find(|state| {
                  account.me.is_some() && text(state.get("user_id")) == account.me
                     && text(state.get("session_id")) == account.session
               })?;
               Some(voice(&state, text(guild.get("id"))))
            }).unwrap_or_default();
      } else if account.me.is_some() && text(json.get("user_id")) == account.me {
         // Another device taking the call ends this session's stream.
         account.voice = if account.session.is_some() && text(json.get("session_id")) != account.session {
            Voice::default()
         } else {
            voice(&json, text(json.get("guild_id")))
         };
      }
   });
}

struct ShortcutScreenshare;

#[sunbird_sdk::plugin(
   grants: [discord_write, gateway, global_shortcuts],
   description: "Starts, stops and switches a screen share from global shortcuts: a screen, a camera or the window in front (Windows x86-64)",
   version: "1.0.0",
   min_sunbird: "2026.12.20.1856",
   author: "andruhan123YT, port of ShortcutScreenshareScreen by nicola02nb",
   platform: "windows-x86_64",
   tags: Hook,
)]
impl Plugin for ShortcutScreenshare {
   async fn init() -> Result<(), String> {
      let all = Filter {
         channel: None,
         guild:   None,
         author:  None,
      };
      let hooks = [Event::Ready, Event::VoiceStateUpdate]
         .into_iter()
         .map(|event| subscribe(Hook::Voice.into(), event.name(), all))
         .collect::<Result<Vec<_>, _>>()?;
      HOOKS.set(hooks);
      ACCOUNT.with_borrow_mut(|account| account.me = current_user().map(|id| id.to_string()));
      hold_binds();
      define_page().await;
      Ok(())
   }

   async fn account_switched(user: u64) {
      CANCEL_RESTART.set(true);
      PREVIEWS_WRITTEN.set(None);
      ACCOUNT.set(Account {
         me: Some(user.to_string()),
         ..Account::default()
      });
      define_page().await;
   }

   async fn setting_changed(key: String, value: Value) {
      if let (DISPLAY | DEVICE, Value::Text(value)) = (key.as_str(), value)
         && let Err(err) = storage::set(&format!("chosen:{key}"), &value.to_json())
      {
         toast(&format!("Couldn't save the choice: {}", err.name()));
      }
   }

   async fn setting_pressed(key: String) {
      match key.as_str() {
         AUDIO => act(Hook::Audio).await,
         PREVIEW => act(Hook::Preview).await,
         _ => {
            if let Some(bind) = SHORTCUTS.iter().find(|bind| bind.key == key) {
               record(bind).await;
            }
         },
      }
   }

   async fn gateway_event(_tag: Hook, payload: &Payload) {
      follow(payload);
   }

   async fn ui_event(tag: Hook, event: ui_handler::Event, _place: Place) {
      if matches!(event, ui_handler::Event::Press) {
         act(tag).await;
      }
   }
}
