//! A platform that draws nothing, writes down every call, and refuses the
//! ones the client it stands in for lacks.

use std::{
   collections::{
      BTreeSet,
      VecDeque,
   },
   ffi::c_void,
   fmt::{
      self,
      Display,
      Formatter,
   },
   path::Path,
   str::FromStr,
   sync::{
      Mutex,
      MutexGuard,
      PoisonError,
   },
};

use phoenix_hook::image::Image;
use phoenix_runtime::{
   BannerPicture,
   ButtonSpec,
   ChoiceSpec,
   CommandRefusal,
   Face,
   Here,
   Holding,
   Look,
   LookError,
   MenuTarget,
   MountSlot,
   Notice,
   PageControl,
   PageSpec,
   PanelSpec,
   Picker,
   Platform,
   ShortcutSpec,
   ThemeInfo,
   Tweak,
   UiRefusal,
   VoiceAction,
   WasmAction,
   WasmCommand,
   WasmCompletions,
   WasmDecorator,
   WasmGifAction,
   WasmTab,
   account::FrontAccount,
   capabilities::{
      MobileSlot,
      MobileTweak,
   },
   discord::{
      Authorization,
      DiscordError,
   },
   fetch::{
      FetchError,
      Request,
      Response,
   },
   permissions::Permissions,
   store::{
      Rows,
      StoreError,
   },
};
use rquickjs::{
   Ctx,
   Object,
};

use crate::{
   app::Api,
   discord::Discord,
};

/// The signed-in user every run sees.
pub const ACCOUNT: u64 = 1;

struct State {
   trace:    Vec<String>,
   /// How many holds were handed out.
   holds:    u64,
   /// What the plugins registered and have not taken back.
   kept:     BTreeSet<String>,
   host:     Host,
   /// Menu rows by the menu they sit in, with their labels.
   actions:  Vec<(MenuTarget, String, u64)>,
   /// The status each scripted Discord request gets.
   replies:  Vec<(Api, u16)>,
   requests: Vec<Api>,
   toasts:   Vec<String>,
   /// The links the plugins opened in the browser.
   opened:   Vec<String>,
   copied:   Vec<String>,
   /// The banners the plugins showed, as title and body.
   banners:  Vec<(String, String)>,
   /// The themes and fonts the plugins have on.
   looks:    Vec<(u64, Look)>,
   /// The tweaks the plugins hold.
   tweaks:   Vec<(u64, Tweak)>,
   /// The parts of Discord the plugins keep hidden, by the host's id.
   hidden:   Vec<(u64, String)>,
   /// What sites other than Discord answer, by the start of the URL.
   web:      Vec<(String, u16, Vec<u8>)>,
   /// The panel drawn above the account's own, when one is.
   panel:    Option<PanelSpec>,
   /// The page the plugins last opened, as last drawn.
   page:     Option<(u64, PageSpec)>,
   /// The options the user takes in the pickers still to come.
   picks:    VecDeque<u32>,
   /// Mounted buttons by slot, with their labels.
   buttons:  Vec<(MountSlot, String, u64)>,
   discord:  Discord,
}

impl State {
   const fn next(&mut self) -> u64 {
      self.holds += 1;
      self.holds
   }
}

/// The client the plugins believe they run in.
#[derive(Clone, Copy, Debug)]
pub enum Host {
   Android,
   Ios,
   Linux,
   Macos,
   Windows,
}

impl Host {
   pub const ALL: [Self; 5] = [
      Self::Android,
      Self::Ios,
      Self::Linux,
      Self::Macos,
      Self::Windows,
   ];

   const fn desktop(self) -> bool {
      match self {
         Self::Linux | Self::Macos | Self::Windows => true,
         Self::Android | Self::Ios => false,
      }
   }

   fn desktop_ui(self) -> Result<(), UiRefusal> {
      self
         .desktop()
         .then_some(())
         .ok_or(UiRefusal::NotOnThisPlatform)
   }

   fn desktop_look(self) -> Result<(), LookError> {
      self
         .desktop()
         .then_some(())
         .ok_or(LookError::NotOnThisPlatform)
   }

   fn android_fonts(self) -> Result<(), LookError> {
      matches!(self, Self::Android)
         .then_some(())
         .ok_or(LookError::NotOnThisPlatform)
   }

   /// The OS and CPU as `std::env::consts` names them.
   #[must_use]
   pub const fn names(self) -> (&'static str, &'static str) {
      match self {
         Self::Android => ("android", "aarch64"),
         Self::Ios => ("ios", "aarch64"),
         Self::Linux => ("linux", "x86_64"),
         Self::Macos => ("macos", "aarch64"),
         Self::Windows => ("windows", "x86_64"),
      }
   }
}

impl FromStr for Host {
   type Err = ();

   fn from_str(name: &str) -> Result<Self, ()> {
      Self::ALL
         .into_iter()
         .find(|host| host.names().0 == name)
         .ok_or(())
   }
}

impl Display for Host {
   fn fmt(&self, out: &mut Formatter<'_>) -> fmt::Result {
      out.write_str(self.names().0)
   }
}

/// The font families installed where the plugins run.
pub const FONTS: [&str; 3] = ["Inter", "Inter Display", "JetBrains Mono"];

pub struct Recorder(Mutex<Option<State>>);

pub static RECORDER: Recorder = Recorder(Mutex::new(None));

pub fn record(line: String) {
   RECORDER.with(|state| state.trace.push(line));
}

impl Recorder {
   fn with<R>(&self, run: impl FnOnce(&mut State) -> R) -> R {
      let mut state: MutexGuard<'_, Option<State>> =
         self.0.lock().unwrap_or_else(PoisonError::into_inner);
      run(state.get_or_insert_with(|| {
         State {
            trace:    Vec::new(),
            holds:    0,
            kept:     BTreeSet::new(),
            host:     Host::Linux,
            actions:  Vec::new(),
            replies:  Vec::new(),
            requests: Vec::new(),
            toasts:   Vec::new(),
            opened:   Vec::new(),
            copied:   Vec::new(),
            banners:  Vec::new(),
            looks:    Vec::new(),
            tweaks:   Vec::new(),
            hidden:   Vec::new(),
            web:      Vec::new(),
            panel:    None,
            page:     None,
            picks:    VecDeque::new(),
            buttons:  Vec::new(),
            discord:  Discord::default(),
         }
      }))
   }

   /// Answers as `host`'s client from here on, refusing the calls it lacks.
   pub fn run_as(&self, host: Host) {
      self.with(|state| state.host = host);
   }

   pub fn reply(&self, request: Api, status: u16) {
      self.with(|state| state.replies.push((request, status)));
   }

   /// The id and label of the row the plugins last added to `menu`.
   pub fn action(&self, menu: MenuTarget) -> Option<(u64, String)> {
      self.with(|state| {
         state
            .actions
            .iter()
            .rev()
            .find(|(known, ..)| *known == menu)
            .map(|(_, label, id)| (*id, label.clone()))
      })
   }

   /// The id and label of every row the plugins added to `menu`, oldest first.
   pub fn actions(&self, menu: MenuTarget) -> Vec<(u64, String)> {
      self.with(|state| {
         state
            .actions
            .iter()
            .filter(|(known, ..)| *known == menu)
            .map(|(_, label, id)| (*id, label.clone()))
            .collect()
      })
   }

   /// The id and label of the button the plugins last mounted in `slot`.
   pub fn button(&self, slot: MountSlot) -> Option<(u64, String)> {
      self.with(|state| {
         state
            .buttons
            .iter()
            .rev()
            .find(|(known, ..)| *known == slot)
            .map(|(_, label, id)| (*id, label.clone()))
      })
   }

   /// Runs `run` on the Discord the plugins talk to.
   pub fn discord<R>(&self, run: impl FnOnce(&mut Discord) -> R) -> R {
      self.with(|state| run(&mut state.discord))
   }

   pub fn requests(&self) -> Vec<Api> {
      self.with(|state| state.requests.clone())
   }

   pub fn page(&self) -> Option<(u64, PageSpec)> {
      self.with(|state| state.page.clone())
   }

   pub fn panel(&self) -> Option<PanelSpec> {
      self.with(|state| state.panel.clone())
   }

   pub fn web(&self, url: &str, status: u16, body: Vec<u8>) {
      self.with(|state| state.web.push((url.to_owned(), status, body)));
   }

   pub fn tweaks(&self) -> Vec<Tweak> {
      self.with(|state| state.tweaks.iter().map(|(_, tweak)| *tweak).collect())
   }

   pub fn hidden(&self) -> Vec<String> {
      self.with(|state| state.hidden.iter().map(|(_, id)| id.clone()).collect())
   }

   pub fn looks(&self) -> Vec<Look> {
      self.with(|state| state.looks.iter().map(|(_, look)| look.clone()).collect())
   }

   pub fn banners(&self) -> Vec<(String, String)> {
      self.with(|state| state.banners.clone())
   }

   pub fn opened(&self) -> Vec<String> {
      self.with(|state| state.opened.clone())
   }

   pub fn copied(&self) -> Vec<String> {
      self.with(|state| state.copied.clone())
   }

   pub fn picks_waiting(&self) -> bool {
      self.with(|state| !state.picks.is_empty())
   }

   pub fn pick(&self, option: u32) {
      self.with(|state| state.picks.push_back(option));
   }

   pub fn toasts(&self) -> Vec<String> {
      self.with(|state| state.toasts.clone())
   }

   fn keep(&self, what: String) {
      self.with(|state| state.kept.insert(what));
   }

   fn free(&self, what: &str) {
      self.with(|state| state.kept.remove(what));
   }

   fn set(&self, what: String, on: bool) {
      if on {
         self.keep(what);
      } else {
         self.free(&what);
      }
   }

   /// What the plugins registered with the platform and have not taken back.
   pub fn kept(&self) -> BTreeSet<String> {
      self.with(|state| state.kept.clone())
   }

   /// Records `line` for an optional call, including refusals in the trace.
   fn asked<Error>(
      &self,
      line: String,
      check: impl FnOnce(Host) -> Result<(), Error>,
   ) -> Result<(), Error> {
      self.with(|state| {
         let result = check(state.host);
         state.trace.push(if result.is_ok() {
            line
         } else {
            format!("{line} refused")
         });
         result
      })
   }

   pub fn trace(&self) -> Vec<String> {
      self.with(|state| state.trace.clone())
   }
}

impl Platform for Recorder {
   fn send(&self, request: &Request) -> Result<Response, FetchError> {
      record(format!("http {} {}", request.method, request.url));
      let answer = self.with(|state| {
         state
            .web
            .iter()
            .rev()
            .find(|(url, ..)| request.url.starts_with(url))
            .map(|(_, status, body)| (*status, body.clone()))
      });
      let (status, body) = answer.ok_or_else(|| {
         FetchError::Platform {
            url:     request.url.clone(),
            message: "the scenario has no answer".to_owned(),
         }
      })?;
      Ok(Response {
         status: i32::from(status),
         headers: Vec::new(),
         body,
      })
   }

   fn query(&self, database: &Path, sql: &str, args: &[String]) -> Result<Rows, StoreError> {
      record(format!("query {sql}"));
      self.with(|state| state.discord.save(database))?;
      phoenix_runtime::store::sqlite(database, sql, args)
   }

   fn discord(
      &self,
      method: &str,
      path: &str,
      _headers: Vec<(String, String)>,
      body: Vec<u8>,
   ) -> Result<Response, DiscordError> {
      record(format!(
         "discord {method} {path} {}",
         String::from_utf8_lossy(&body)
      ));
      let request = Api::parse(method, path, &body).ok_or(DiscordError::Unsupported)?;
      let read = match request {
         Api::FavoriteGifs => Some(self.with(|state| state.discord.favorites_reply())),
         Api::ServerCounts => Some(self.with(|state| state.discord.counted_reply())),
         Api::Sessions => Some(self.with(|state| state.discord.sessions_reply())),
         _ => None,
      };
      if let Some(body) = read {
         return Ok(Response {
            status: 200,
            headers: Vec::new(),
            body,
         });
      }

      let answer = request.answer();
      let status = self.with(|state| {
         let status = state
            .replies
            .iter()
            .rev()
            .find(|(known, _)| *known == request)
            .map(|(_, status)| *status);
         state.requests.push(request);
         status
      });
      let status = status.ok_or(DiscordError::NoSession)?;
      Ok(Response {
         status:  i32::from(status),
         headers: Vec::new(),
         body:    if status == 200 { answer } else { Vec::new() },
      })
   }

   fn authorize(&self, _request: &Authorization) -> Result<String, DiscordError> {
      Err(DiscordError::Unsupported)
   }

   fn mark_read(&self, guilds: &[u64]) -> Result<(), DiscordError> {
      self.asked(format!("mark_read {guilds:?}"), |host| {
         host.desktop().then_some(()).ok_or(DiscordError::NotOnThisPlatform)
      })?;

      self.with(|state| state.discord.ack(guilds));
      Ok(())
   }

   fn set_game_activity(&self, shown: bool) -> Result<(), DiscordError> {
      self.asked(format!("set_game_activity {shown}"), |host| {
         host.desktop().then_some(()).ok_or(DiscordError::NotOnThisPlatform)
      })?;

      self.with(|state| state.discord.set_shows_game(shown));
      Ok(())
   }

   fn set_account_switch(&self, key: &str, on: bool) -> Result<(), DiscordError> {
      self.asked(format!("set_account_switch {key} {on}"), |host| {
         host.desktop().then_some(()).ok_or(DiscordError::NotOnThisPlatform)
      })?;

      self.with(|state| state.discord.set_switch(key, on))
   }

   fn voice(&self, action: VoiceAction) -> Result<(), DiscordError> {
      self.asked(format!("voice {action:?}"), |host| {
         host.desktop().then_some(()).ok_or(DiscordError::NotOnThisPlatform)
      })
   }

   fn front_account(&self) -> FrontAccount {
      FrontAccount::User(ACCOUNT)
   }

   fn foreground_user(&self) -> Option<u64> {
      matches!(self.host().0, "linux" | "macos" | "windows").then_some(ACCOUNT)
   }

   fn init(&self, _ctx: &Ctx<'_>) -> rquickjs::Result<()> {
      Ok(())
   }

   fn api<'js>(
      &self,
      _ctx: &Ctx<'js>,
      _plugin: &str,
      _permissions: &Permissions,
      _api: &Object<'js>,
      _messages: &Object<'js>,
   ) -> rquickjs::Result<()> {
      Ok(())
   }

   fn unload(&self, _ctx: &Ctx<'_>, _plugin: &str) {}

   fn staff(&self, _image: &'static Image<'static>) {}

   fn gateway(&self, _store: *mut c_void) {}

   fn started(&self, _first_run: bool, _plugins: &[String]) {}

   fn here(&self) -> Here {
      Here {
         channel: self.with(|state| state.discord.open().map(|channel| channel.to_string())),
         ..Here::default()
      }
   }

   fn refresh(&self) {}

   fn toast(&self, message: &str) {
      record(format!("toast {message:?}"));
      self.with(|state| state.toasts.push(message.to_owned()));
   }

   fn notify(&self, _notice: Notice<'_>) {
      record("notify".to_owned());
   }

   fn banner(
      &self,
      plugin: &str,
      title: &str,
      body: Option<&str>,
      _sticky: bool,
      _picture: Option<BannerPicture<'_>>,
   ) {
      record(format!("banner {plugin:?} {title:?} {body:?}"));
      let banner = (title.to_owned(), body.unwrap_or_default().to_owned());
      self.with(|state| state.banners.push(banner));
   }

   fn action_added(&self, action: &WasmAction) -> Result<(), UiRefusal> {
      let line = format!(
         "action_added {} {:?} {:?} conditional={}",
         action.plugin, action.target, action.row.label, action.conditional
      );

      self.asked(line, |host| {
         if host.desktop() {
            Ok(())
         } else {
            action.target.on_mobile()
         }
      })?;

      self.keep(format!("action {}", action.id));
      self.with(|state| {
         state
            .actions
            .push((action.target, action.row.label.clone(), action.id));
      });
      Ok(())
   }

   fn decorator_added(&self, decorator: &WasmDecorator) {
      record(format!(
         "decorator_added {} {:?} priority={}",
         decorator.plugin, decorator.decoration, decorator.priority
      ));
      self.keep(format!("decorator {}", decorator.id));
   }

   fn redecorate(&self, decorator: &WasmDecorator, id: Option<u64>) {
      record(format!(
         "redecorate {} {:?} priority={} {id:?}",
         decorator.plugin, decorator.decoration, decorator.priority
      ));
   }

   fn update_button(&self, id: u64, button: &ButtonSpec) {
      record(format!("update_button {id:?} {button:?}"));
      self.with(|state| {
         for (_, label, known) in &mut state.buttons {
            if *known == id {
               label.clone_from(&button.label);
            }
         }
      });
   }

   fn unmount(&self, id: u64) {
      record(format!("unmount {id:?}"));
      self.free(&format!("button {id}"));
   }

   fn remove_shortcut(&self, id: u64) {
      record(format!("remove_shortcut {id:?}"));
      self.free(&format!("shortcut {id}"));
   }

   fn show_user_panel(&self, id: u64, panel: Option<&PanelSpec>) {
      record(format!("show_user_panel {id:?} {panel:?}"));
      match panel {
         Some(_) => self.keep(format!("panel {id}")),
         None => self.free(&format!("panel {id}")),
      }
      self.with(|state| state.panel = panel.cloned());
   }

   fn remove_user_panel(&self, id: u64) {
      record(format!("remove_user_panel {id:?}"));
      self.free(&format!("panel {id}"));
      self.with(|state| state.panel = None);
   }

   fn update_page(&self, id: u64, page: &PageSpec) {
      record(format!("update_page {id:?} {page:?}"));
      self.with(|state| state.page = Some((id, page.clone())));
   }

   fn close_page(&self, id: u64) {
      record(format!("close_page {id:?}"));
      self.free(&format!("page {id}"));
      self.with(|state| state.page.take_if(|(open, _)| *open == id));
   }

   fn command_removed(&self, id: u64) {
      record(format!("command_removed {id:?}"));
      self.free(&format!("command {id}"));
   }

   fn let_go(&self, holding: Holding) {
      record(format!("let_go {holding:?}"));
      self.free(&format!("{holding:?}"));
      self.with(|state| {
         match holding {
            Holding::StreamCodecs(id) => phoenix_runtime::codecs::release(id),
            Holding::Tweak(held) => state.tweaks.retain(|(id, _)| *id != held),
            Holding::Hidden(held) => state.hidden.retain(|(id, _)| *id != held),
         }
      });
   }

   fn pickers(&self, picker: Picker, on: bool) {
      record(format!("pickers {picker:?} {on:?}"));
      self.set(format!("picker {picker:?}"), on);
   }

   fn drop_look(&self, id: u64) {
      record(format!("drop_look {id:?}"));
      self.free(&format!("look {id}"));
      self.with(|state| state.looks.retain(|(known, _)| *known != id));
   }

   fn action_removed(&self, action: &WasmAction) {
      record(format!("action_removed {action:?}"));
      self.free(&format!("action {}", action.id));
   }

   fn gif_action_removed(&self, action: &WasmGifAction) {
      record(format!("gif_action_removed {action:?}"));
      self.free(&format!("gif action {}", action.id));
   }

   fn completions_removed(&self, id: u64) {
      record(format!("completions_removed {id:?}"));
      self.free(&format!("completions {id}"));
   }

   fn decorator_removed(&self, decorator: &WasmDecorator) {
      record(format!("decorator_removed {decorator:?}"));
      self.free(&format!("decorator {}", decorator.id));
   }

   fn tab_removed(&self, tab: &WasmTab) {
      record(format!("tab_removed {tab:?}"));
      self.free(&format!("tab {}", tab.id));
   }

   fn mount_button(
      &self,
      plugin: &str,
      slot: MountSlot,
      id: u64,
      button: &ButtonSpec,
   ) -> Result<(), UiRefusal> {
      self.asked(
         format!("mount_button {plugin:?} {slot:?} {id:?} {button:?}"),
         |host| {
            if !host.desktop() {
               MobileSlot::try_from(slot)?;
            }

            Ok(())
         },
      )?;

      self.keep(format!("button {id}"));
      self.with(|state| state.buttons.push((slot, button.label.clone(), id)));
      Ok(())
   }

   fn set_folder_icon(&self, id: u64, folder: u64, url: &str) -> Result<(), UiRefusal> {
      self.asked(
         format!("set_folder_icon {id:?} {folder:?} {url:?}"),
         Host::desktop_ui,
      )
   }

   fn add_shortcut(&self, id: u64, shortcut: ShortcutSpec) -> Result<(), UiRefusal> {
      self.asked(
         format!("add_shortcut {id:?} {shortcut:?}"),
         Host::desktop_ui,
      )?;

      self.keep(format!("shortcut {id}"));
      Ok(())
   }

   fn user_panels(&self) -> Result<(), UiRefusal> {
      self.asked("user_panels".to_owned(), Host::desktop_ui)
   }

   fn open_page(&self, id: u64, page: &PageSpec) -> Result<(), UiRefusal> {
      record(format!("open_page {id:?} {page:?}"));
      self.keep(format!("page {id}"));
      self.with(|state| state.page = Some((id, page.clone())));
      Ok(())
   }

   fn insert_composer(&self, text: &str) -> Result<(), UiRefusal> {
      record(format!("insert_composer {text:?}"));
      Ok(())
   }

   fn command_added(&self, command: &WasmCommand) -> Result<(), CommandRefusal> {
      record(format!("command_added {command:?}"));
      self.keep(format!("command {}", command.id));
      Ok(())
   }

   fn copy(&self, text: &str) -> Result<(), UiRefusal> {
      record(format!("copy {text:?}"));
      self.with(|state| state.copied.push(text.to_owned()));
      Ok(())
   }

   fn open_url(&self, url: &str) -> Result<(), UiRefusal> {
      record(format!("open_url {url:?}"));
      self.with(|state| state.opened.push(url.to_owned()));
      Ok(())
   }

   fn double_taps(&self, on: bool) -> Result<(), UiRefusal> {
      record(format!("double_taps {on:?}"));
      self.set("double taps".to_owned(), on);
      Ok(())
   }

   fn voice_joins(&self, on: bool) -> Result<(), UiRefusal> {
      self.asked(format!("voice_joins {on:?}"), Host::desktop_ui)?;
      self.set("voice joins".to_owned(), on);
      Ok(())
   }

   fn themes(&self) -> Result<Vec<ThemeInfo>, LookError> {
      self.asked("themes".to_owned(), Host::desktop_look)?;
      Ok(Vec::new())
   }

   fn set_look(&self, id: u64, look: &Look) -> Result<(), LookError> {
      self.asked(format!("set_look {id:?} {look:?}"), Host::desktop_look)?;
      self.keep(format!("look {id}"));
      self.with(|state| state.looks.push((id, look.clone())));
      Ok(())
   }

   fn open_themes_folder(&self) -> Result<(), LookError> {
      self.asked("open_themes_folder".to_owned(), Host::desktop_look)
   }

   fn font_families(&self) -> Result<Vec<String>, LookError> {
      self.asked("font_families".to_owned(), Host::desktop_look)?;
      Ok(FONTS.map(str::to_owned).into())
   }

   fn import_font(&self, plugin: &str) -> Result<bool, LookError> {
      self.asked(format!("import_font {plugin:?}"), Host::android_fonts)?;
      Ok(false)
   }

   fn set_face(&self, plugin: &str, face: Face) -> Result<(), LookError> {
      self.asked(format!("set_face {plugin:?} {face:?}"), Host::android_fonts)
   }

   fn restart(&self) -> Result<(), LookError> {
      self.asked("restart".to_owned(), |host| {
         if matches!(host, Host::Ios) {
            Err(LookError::NotOnThisPlatform)
         } else {
            Ok(())
         }
      })
   }

   fn choose(
      &self,
      title: Option<&str>,
      message: Option<&str>,
      options: &[ChoiceSpec],
   ) -> Result<Option<u32>, UiRefusal> {
      record(format!("choose {title:?} {message:?} {options:?}"));
      Ok(self.with(|state| state.picks.pop_front()))
   }

   fn page_control(&self, control: PageControl) -> Result<(), UiRefusal> {
      self.asked(format!("page_control {control:?}"), |host| {
         if host.desktop() {
            Ok(())
         } else {
            control.on_mobile()
         }
      })
   }

   fn gif_action_added(&self, action: &WasmGifAction) -> Result<(), UiRefusal> {
      self.asked(format!("gif_action_added {action:?}"), Host::desktop_ui)?;
      self.keep(format!("gif action {}", action.id));
      Ok(())
   }

   fn completions_added(&self, completions: WasmCompletions) -> Result<(), UiRefusal> {
      self.asked(
         format!("completions_added {completions:?}"),
         Host::desktop_ui,
      )?;

      self.keep(format!("completions {}", completions.id));
      Ok(())
   }

   fn tab_added(&self, tab: &WasmTab) -> Result<(), UiRefusal> {
      record(format!("tab_added {tab:?}"));
      self.keep(format!("tab {}", tab.id));
      Ok(())
   }

   fn show_tab(&self, tab: &WasmTab, user: u64, id: u64, page: &PageSpec) -> Result<(), UiRefusal> {
      record(format!("show_tab {tab:?} {user:?} {id:?} {page:?}"));
      Ok(())
   }

   fn take(&self, plugin: &str, tweak: Tweak) -> Result<Holding, UiRefusal> {
      self.asked(format!("take {plugin:?} {tweak:?}"), |host| {
         if host.desktop() {
            return tweak.check_desktop(host.names());
         }

         MobileTweak::try_from(tweak).map(drop)
      })?;

      if let Tweak::StreamCodecs(options) = tweak {
         phoenix_runtime::codecs::ready();
         let holding = phoenix_runtime::codecs::take(options)?;
         self.keep(format!("{holding:?}"));
         return Ok(holding);
      }

      let held = self.with(|state| {
         let held = state.next();
         state.tweaks.push((held, tweak));
         held
      });
      let holding = Holding::Tweak(held);
      self.keep(format!("{holding:?}"));
      Ok(holding)
   }

   fn hide(&self, plugin: &str, id: &str) -> Result<Holding, UiRefusal> {
      record(format!("hide {plugin:?} {id:?}"));
      let held = self.with(|state| {
         let held = state.next();
         state.hidden.push((held, id.to_owned()));
         held
      });
      let holding = Holding::Hidden(held);
      self.keep(format!("{holding:?}"));
      Ok(holding)
   }

   fn host(&self) -> (&'static str, &'static str) {
      self.with(|state| state.host.names())
   }
}
