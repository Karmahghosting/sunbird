//! Offline smoke test of a built coordinator and its real WASM provider.
//!
//! Run the exact ignored test in a dedicated Windows x64 PowerShell process
//! with the SDK build tools configured. Use the existing Midnightcord assembly.
//!
//! ```powershell
//! $assembly = (Resolve-Path -LiteralPath 'PATH_TO_MIDNIGHTCORD_DIST_SUNBIRD').Path
//! $root = Join-Path $env:TEMP ('sunbird-sync-fixture-' + [Guid]::NewGuid().ToString('N'))
//! $scratch = Join-Path $root 'temp'
//! $roaming = Join-Path $root 'discord-roaming'
//! New-Item -ItemType Directory -Path $root, $scratch, $roaming | Out-Null
//! $env:MIDNIGHTCORD_SDK_E2E_ROOT = $root
//! $env:MIDNIGHTCORD_SDK_E2E_COORDINATOR = Join-Path $assembly 'Midnightcord-DesktopSuite.js'
//! $env:MIDNIGHTCORD_SDK_E2E_PROVIDER = Join-Path $assembly 'Midnightcord-NotificationVolume.wasm'
//! $env:PHOENIX_HOME = $root
//! $env:TEMP = $env:TMP = $env:LOCALAPPDATA = $scratch
//! $env:LIBDISCORD_ROAMING_DIR = $env:APPDATA = $roaming
//! cargo test --locked --offline -p phoenix-runtime --lib -- --ignored --exact js::sidecar_read::artifact_fixture::built_coordinator_and_wasm_complete_scoped_sync --nocapture
//! ```
//!
//! The test loads only these two input artifacts. It creates all account and
//! plugin state under the fresh root and uses neither a network nor a window.
//! To exercise manually approved enum writes, use an assembly built with choice
//! settings enabled, set the provider path to `Midnightcord-MessageClickActions.wasm`,
//! and run the exact test `js::sidecar_read::artifact_fixture::built_coordinator_and_wasm_complete_manual_choice`
//! in a fresh fixture process. Synthetic message dispatch only observes the gesture returned by the WASM.
//! The profile test uses the same isolated directories, requires no bundle,
//! and runs separately as `js::sidecar_read::artifact_fixture::scoped_profile_patch_revokes_old_account`.
//! The guild test is `js::sidecar_read::artifact_fixture::scoped_guild_profile_checks_selected_channel`.
//! The emoji test is `js::sidecar_read::artifact_fixture::guild_emoji_does_not_confirm_after_channel_change`.
//! The sticker test is `js::sidecar_read::artifact_fixture::guild_sticker_does_not_confirm_after_lease_expiry`.

use std::{
   env, fs,
   os::windows::fs::MetadataExt as _,
   path::{Path, PathBuf},
   sync::{Arc, Condvar, Mutex, atomic::{AtomicBool, Ordering}},
   time::{Duration, Instant},
};

use phoenix_hook::image::Image;
use phoenix_sigs::registry::GatewayRegistry;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rquickjs::{Ctx, Exception, FromJs, Function, JsLifetime, Object};
use serde_json::{Value, json};

use crate::{
   Code, DiscordBuild, Gesture, Here, Holding, Notice, Plugin, Platform, PluginState, TapModifiers, Tweak, UiRefusal,
   account::FrontAccount,
   discord::{self, Authorization, DiscordError, ForegroundSession, SessionId},
   fetch::{FetchError, Request, Response},
   guild_emoji::{GuildEmoji, Refusal as EmojiRefusal, Result as EmojiResult},
   guild_sticker::{GuildSticker, Result as StickerResult, tests::png_sticker},
   permissions::Permissions,
   profile_images::{GuildPlace, GuildProfile, ProfileImages},
   sidecar_read::{ConsentChoice, ConsentPrompt},
   store::{Rows, StoreError},
};

use super::lock;

const COORDINATOR: &str = "Midnightcord-DesktopSuite";
const PROVIDER: &str = "Midnightcord-NotificationVolume";
const CHOICE_PROVIDER: &str = "Midnightcord-MessageClickActions";
const CHOICE_CHANNEL: &str = "100000000000000070";
const ACCOUNT: &str = "100000000000000010";
const OTHER_ACCOUNT: &str = "100000000000000011";
const PROFILE_IMAGE: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aNS0AAAAASUVORK5CYII=";
const PROFILE_HASH: &str = "0123456789abcdef0123456789abcdef";

#[derive(Default)]
struct Choice {
   result: Mutex<Option<bool>>,
   ready: Condvar,
}

impl Choice {
   fn answer(&self, accepted: bool) {
      let mut result = lock(&self.result);
      if result.is_none() { *result = Some(accepted); }
      self.ready.notify_all();
   }
}

impl ConsentChoice for Choice {
   fn wait(&self, timeout: Duration) -> bool {
      let result = self.ready.wait_timeout_while(lock(&self.result), timeout, |value| value.is_none()).unwrap().0;
      *result == Some(true)
   }

   fn dismiss(&self) { self.answer(false); }
}

struct Recorder {
   prompts: Mutex<Vec<(ConsentPrompt, Arc<Choice>)>>,
   volumes: Mutex<Vec<u8>>,
   profile: Option<ProfileFixture>,
   manual: Option<Mutex<Vec<ManualPrompt>>>,
}

struct ManualPrompt {
   identity: ConsentPrompt,
   key: String,
   previous: String,
   next: String,
   choice: Arc<Choice>,
}

struct ProfileFixture {
   transport: SessionId,
   writes: Mutex<Vec<(u64, Value, Arc<Choice>)>>,
   place: Mutex<Option<GuildPlace>>,
}

impl ProfileFixture {
   fn reply(&self, account: u64, body: &[u8], result: Value) -> Result<Response, DiscordError> {
      let body = serde_json::from_slice(body).unwrap();
      self.reply_recorded(account, body, result)
   }

   fn reply_recorded(&self, account: u64, body: Value, result: Value) -> Result<Response, DiscordError> {
      let reply = Arc::new(Choice::default());
      lock(&self.writes).push((account, body, Arc::clone(&reply)));
      if !reply.wait(Duration::from_secs(8)) {
         return Err(DiscordError::NoSession);
      }
      // Return the previous context's success regardless of its scope. The JS adapter must discard it.
      Ok(Response {
         status: 200,
         headers: vec![("set-cookie".to_owned(), "offline fixture".to_owned())],
         body: serde_json::to_vec(&result).unwrap(),
      })
   }
}

struct FixtureJs<'js>(Object<'js>);

// SAFETY: the only field is an object tied to exactly the runtime lifetime.
unsafe impl<'js> JsLifetime<'js> for FixtureJs<'js> {
   type Changed<'to> = FixtureJs<'to>;
}

impl Platform for Recorder {
   fn open_sidecar_read_consent(&self, prompt: ConsentPrompt) -> Option<Arc<dyn ConsentChoice>> {
      self.manual.as_ref()?;
      let choice = Arc::new(Choice::default());
      lock(&self.prompts).push((prompt, Arc::clone(&choice)));
      Some(choice)
   }

   fn open_sidecar_write_consent(
      &self, identity: ConsentPrompt, key: &str, previous: &str, next: &str,
   ) -> Option<Arc<dyn ConsentChoice>> {
      let prompts = self.manual.as_ref()?;
      let choice = Arc::new(Choice::default());
      lock(prompts).push(ManualPrompt {
         identity, key: key.to_owned(), previous: previous.to_owned(), next: next.to_owned(), choice: Arc::clone(&choice),
      });
      Some(choice)
   }

   fn open_sidecar_sync_consent(&self, prompt: ConsentPrompt) -> Option<Arc<dyn ConsentChoice>> {
      let choice = Arc::new(Choice::default());
      lock(&self.prompts).push((prompt, Arc::clone(&choice)));
      Some(choice)
   }

   fn send(&self, request: &Request) -> Result<Response, FetchError> {
      Err(FetchError::Platform { url: request.url.clone(), message: "offline fixture".to_owned() })
   }

   fn query(&self, _db: &Path, _sql: &str, _args: &[String]) -> Result<Rows, StoreError> {
      Err(StoreError::NotStarted)
   }

   fn discord(&self, _method: &str, _path: &str, _headers: Vec<(String, String)>, _body: Vec<u8>) -> Result<Response, DiscordError> {
      Err(DiscordError::NoSession)
   }

   fn discord_foreground_session(&self, account: u64) -> Option<ForegroundSession> {
      let profile = self.profile.as_ref()?;
      let selection = crate::store::session_selection(&crate::state()?.files_dir())?;
      (selection.account == account).then_some(ForegroundSession { selection, transport: profile.transport })
   }

   fn discord_patch_profile_images(
      &self, scope: &ForegroundSession, request: &ProfileImages, live: Arc<AtomicBool>,
   ) -> Result<Response, DiscordError> {
      let fixture = self.profile.as_ref().ok_or(DiscordError::NoSession)?;
      let account = scope.selection.account;
      if !live.load(Ordering::Acquire) || self.discord_foreground_session(account).as_ref() != Some(scope) {
         return Err(DiscordError::NoSession);
      }
      fixture.reply(account, request.body(), json!({
         "id":account.to_string(), "avatar":PROFILE_HASH, "email":"fixture@example.invalid",
      }))
   }

   fn discord_guild_profile_is_current(&self, scope: &ForegroundSession, place: GuildPlace) -> bool {
      self.profile.as_ref().is_some_and(|fixture| *lock(&fixture.place) == Some(place))
         && self.discord_foreground_session(scope.selection.account).as_ref() == Some(scope)
   }

   fn discord_patch_guild_profile(
      &self, scope: &ForegroundSession, request: &GuildProfile, live: Arc<AtomicBool>,
   ) -> Result<Response, DiscordError> {
      let fixture = self.profile.as_ref().ok_or(DiscordError::NoSession)?;
      let place = request.place();
      if !live.load(Ordering::Acquire) || !self.discord_guild_profile_is_current(scope, place) {
         return Err(DiscordError::NoSession);
      }
      let account = scope.selection.account;
      fixture.reply(account, request.body(), json!({
         "user":{"id":account.to_string()}, "guild_id":place.guild.to_string(), "nick":"Test", "roles":["1"],
      }))
   }

   fn discord_create_guild_emoji(
      &self, scope: &ForegroundSession, request: &GuildEmoji, live: Arc<AtomicBool>,
   ) -> EmojiResult {
      let Some(fixture) = self.profile.as_ref() else { return EmojiResult::refused(EmojiRefusal::Unavailable) };
      let place = request.place();
      if !live.load(Ordering::Acquire) || !self.discord_guild_profile_is_current(scope, place) {
         return EmojiResult::refused(EmojiRefusal::Stale);
      }
      let account = scope.selection.account;
      fixture.reply(account, request.body(), json!({
         "id":"55", "name":"fixture_emoji", "animated":false, "guild_id":place.guild.to_string(), "roles":["1"],
      })).map_or(EmojiResult::Unconfirmed, |response| request.confirm(account, response))
   }

   fn discord_create_guild_sticker(
      &self, scope: &ForegroundSession, request: &GuildSticker, live: Arc<AtomicBool>,
   ) -> StickerResult {
      let Some(fixture) = self.profile.as_ref() else { return StickerResult::refused(EmojiRefusal::Unavailable) };
      let place = request.place();
      if Instant::now() >= request.deadline() || !live.load(Ordering::Acquire) || !self.discord_guild_profile_is_current(scope, place) {
         return StickerResult::refused(EmojiRefusal::Stale);
      }
      let account = scope.selection.account;
      let content_type = request.content_type();
      let boundary = content_type.strip_prefix("multipart/form-data; boundary=").unwrap();
      let ending = format!("\r\n--{boundary}--\r\n");
      assert!(request.body().ends_with(ending.as_bytes()));
      let captures = json!({"path":request.path(), "body":String::from_utf8_lossy(request.body())});
      fixture.reply_recorded(account, captures, json!({
         "id":"55", "name":"Sticker Noël", "format_type":1, "type":2, "guild_id":place.guild.to_string(), "user":{"id":account.to_string()},
      })).map_or(StickerResult::Unconfirmed, |response| request.confirm(account, response))
   }

   fn authorize(&self, _request: &Authorization) -> Result<String, DiscordError> { Err(DiscordError::NoSession) }
   fn init(&self, _ctx: &Ctx<'_>) -> rquickjs::Result<()> { Ok(()) }

   fn api<'js>(
      &self, ctx: &Ctx<'js>, plugin: &str, _permissions: &Permissions, api: &Object<'js>, _messages: &Object<'js>,
   ) -> rquickjs::Result<()> {
      let ui = Object::new(ctx.clone())?;
      for key in ["addComposerButton", "addMessageAction", "addMenuAction"] {
         ui.set(key, Function::new(ctx.clone(), |ctx: Ctx<'js>| Function::new(ctx, || ()))?)?;
      }
      for key in ["openPage", "copy", "toast"] {
         ui.set(key, Function::new(ctx.clone(), || ())?)?;
      }
      ui.set("showSheet", Function::new(ctx.clone(), || -1)?)?;
      ui.set("currentPlace", Function::new(ctx.clone(), |ctx: Ctx<'js>| {
         let place = Object::new(ctx)?;
         if let Some(user) = crate::state().and_then(|state| crate::store::session_account(&state.files_dir())) {
            place.set("currentUserId", user.to_string())?;
         }
         Ok::<_, rquickjs::Error>(place)
      })?)?;
      api.set("ui", ui)?;
      if plugin == COORDINATOR {
         // Keep the exact API object injected into the real coordinator so
         // the test can invoke it without modifying the coordinator's bytes.
         let fixture = Object::new(ctx.clone())?;
         fixture.set("phoenix", api.clone())?;
         ctx.store_userdata(FixtureJs(fixture)).map_err(|_| Exception::throw_internal(ctx, "cannot store fixture API"))?;
      }
      Ok(())
   }

   fn unload(&self, _ctx: &Ctx<'_>, _plugin: &str) {}
   fn staff(&self, _image: &'static Image<'static>) {}
   fn gateway(&self, _store: *mut std::ffi::c_void) {}
   fn started(&self, _first: bool, _plugins: &[String]) {}
   fn refresh(&self) {}
   fn toast(&self, _message: &str) {}
   fn notify(&self, _notice: Notice<'_>) {}
   fn discord_build(&self) -> Option<DiscordBuild> {
      Some(DiscordBuild { build: "2.0.101321".to_owned(), distro: "windows-x86_64" })
   }

   fn front_account(&self) -> FrontAccount {
      if self.manual.is_none() { return FrontAccount::Untracked; }
      crate::state().and_then(|state| crate::store::session_account(&state.files_dir()))
         .map_or(FrontAccount::NotReady, FrontAccount::User)
   }

   fn here(&self) -> Here {
      let channel = self.manual.is_some().then(|| CHOICE_CHANNEL.to_owned());
      Here { channel, ..Here::default() }
   }

   fn double_taps(&self, _on: bool) -> Result<(), UiRefusal> {
      self.manual.as_ref().map(|_| ()).ok_or(UiRefusal::NotOnThisPlatform)
   }

   fn take(&self, plugin: &str, tweak: Tweak) -> Result<Holding, UiRefusal> {
      if plugin == PROVIDER && let Tweak::SoundVolume(value) = tweak {
         let mut volumes = lock(&self.volumes);
         volumes.push(value);
         return Ok(Holding::Tweak(volumes.len() as u64));
      }
      Err(UiRefusal::NotOnThisPlatform)
   }
}

fn js<T: for<'js> FromJs<'js>>(text: &str) -> T {
   use rquickjs::CatchResultExt as _;
   crate::engine().unwrap().with(|ctx| {
      let callback: Function = ctx.eval(format!("fixture => ({text})")).catch(&ctx).unwrap();
      let fixture = ctx.userdata::<FixtureJs<'_>>().unwrap().0.clone();
      callback.call((fixture,)).catch(&ctx).unwrap()
   })
}

fn wait(test: impl Fn() -> bool) {
   let started = Instant::now();
   while !test() {
      assert!(started.elapsed() < Duration::from_secs(8), "fixture operation timed out");
      std::thread::sleep(Duration::from_millis(10));
   }
}

fn present(name: &str) -> PathBuf { env::var_os(name).map(PathBuf::from).unwrap() }

fn ordinary_directory(path: &Path) -> PathBuf {
   const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
   assert!(path.is_absolute(), "an absolute fixture directory is required");
   let metadata = fs::symlink_metadata(path).expect("fixture directory must exist");
   assert!(metadata.is_dir() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
      "fixture directory cannot be redirected");
   path.canonicalize().unwrap()
}

fn isolated_root() -> PathBuf {
   let root = ordinary_directory(&present("MIDNIGHTCORD_SDK_E2E_ROOT"));
   assert_eq!(ordinary_directory(&present("PHOENIX_HOME")), root);
   let temporary = ordinary_directory(&present("TEMP"));
   let roaming = ordinary_directory(&present("LIBDISCORD_ROAMING_DIR"));
   assert_ne!(temporary, roaming);
   for child in [&temporary, &roaming] {
      assert_eq!(child.parent(), Some(root.as_path()), "fixture paths must be direct children");
      assert!(fs::read_dir(child).unwrap().next().is_none(), "fixture children must both be empty");
   }
   let mut present_children = fs::read_dir(&root).unwrap().map(|entry| ordinary_directory(&entry.unwrap().path())).collect::<Vec<_>>();
   present_children.sort();
   let mut expected = [temporary.clone(), roaming.clone()];
   expected.sort();
   assert_eq!(present_children, expected, "fixture root must contain exactly the two empty directories");
   assert_eq!(ordinary_directory(&env::temp_dir()), temporary);
   for name in ["TMP", "APPDATA", "LOCALAPPDATA"] {
      let location = ordinary_directory(&present(name));
      assert!([&temporary, &roaming].contains(&&location), "{name} must stay inside the fixture");
   }
   root
}

#[test]
#[ignore = "requires an isolated test process and the built Midnightcord bundle and WASM"]
fn built_coordinator_and_wasm_complete_scoped_sync() {
   let root = isolated_root();
   let source = fs::read_to_string(present("MIDNIGHTCORD_SDK_E2E_COORDINATOR")).unwrap();
   let bytes = fs::read(present("MIDNIGHTCORD_SDK_E2E_PROVIDER")).unwrap();
   let js_sha = crate::repos::sha256(source.as_bytes());
   let wasm_sha = crate::repos::sha256(&bytes);
   let home = root.join("fixture-state");
   fs::create_dir(&home).unwrap();
   let session_file = root.join("session.json");
   assert!(!session_file.exists());
   fs::write(&session_file, json!({ "user_id": ACCOUNT }).to_string()).unwrap();
   let choices_path = home.join("plugins.json");
   fs::write(&choices_path, json!({ "enabled": [COORDINATOR] }).to_string()).unwrap();
   let recorder = Box::leak(Box::new(Recorder { prompts: Mutex::default(), volumes: Mutex::default(), profile: None, manual: None }));

   // The test executable supplies its own image. It has no installed Discord
   // code and no gateway to hook. The fixture uses no native DLLs or network.
   let image = crate::target().unwrap();
   let registry = Box::leak(Box::new(GatewayRegistry::default()));
   let started = crate::start_hooked(recorder, image, registry, home, vec![
      Plugin { name: COORDINATOR.to_owned(), code: Code::Js(source) },
      Plugin { name: PROVIDER.to_owned(), code: Code::Wasm(bytes) },
   ]).unwrap();
   assert_eq!(crate::code_sha256(COORDINATOR).as_deref(), Some(js_sha.as_str()));
   assert_eq!(crate::code_sha256(PROVIDER).as_deref(), Some(wasm_sha.as_str()));
   for name in [COORDINATOR, PROVIDER] {
      let plugin = crate::plugins().into_iter().find(|plugin| plugin.name == name).unwrap();
      assert!(started.plugins.iter().any(|loaded| loaded == name) && matches!(plugin.state, PluginState::On),
         "{name} did not start: {:?}", plugin.state);
   }
   assert!(crate::wasm::session::settle(Duration::from_secs(5)));
   assert!(js::<bool>(r#"(() => {
      const modules = fixture.phoenix.ui.companionPluginStates();
      return Object.getPrototypeOf(modules) === null &&
         Object.keys(modules).join() === "Midnightcord-NotificationVolume" &&
         modules["Midnightcord-NotificationVolume"] === "enabled";
   })()"#));
   js::<()>(r#"(() => {
      fixture.lease = fixture.phoenix.settings.requestSidecarSync("Midnightcord-NotificationVolume");
      fixture.accepted = null;
      fixture.writeStatus = "";
      fixture.lease.approved.then(result => { fixture.accepted = result; });
      fixture.lease.compareAndSet("notificationVolume", 100, 25.4).then(result => { fixture.writeStatus = result; });
   })()"#);
   assert!(js::<bool>("fixture.lease.read() === null && fixture.accepted === null"));
   wait(|| js::<String>("fixture.writeStatus") == "unavailable");
   wait(|| !lock(&recorder.prompts).is_empty());
   assert!(lock(&recorder.volumes).is_empty());
   {
      let prompts = lock(&recorder.prompts);
      let (prompt, choice) = &prompts[0];
      assert_eq!(prompt.coordinator, COORDINATOR);
      assert_eq!(prompt.provider, PROVIDER);
      assert_eq!(prompt.coordinator_sha256, js_sha);
      assert_eq!(prompt.provider_sha256, wasm_sha);
      assert_eq!(prompt.keys, ["notificationVolume"]);
      choice.answer(true);
   }
   wait(|| js::<bool>("fixture.accepted === true"));
   assert!(js::<bool>("Object.keys(fixture.lease.read()).join() === 'notificationVolume' && fixture.lease.read().notificationVolume === 100"));
   js::<()>(r#"(() => {
      fixture.writeStatus = "";
      fixture.lease.compareAndSet("notificationVolume", 100, 25.4).then(result => { fixture.writeStatus = result; });
   })()"#);
   wait(|| !js::<String>("fixture.writeStatus").is_empty());
   assert_eq!(js::<String>("fixture.writeStatus"), "applied");
   assert_eq!(lock(&recorder.volumes).as_slice(), [25]);
   assert!(js::<bool>("fixture.lease.read().notificationVolume === 25.4"));
   let saved: Value = serde_json::from_slice(&fs::read(&choices_path).unwrap()).unwrap();
   assert_eq!(saved["settings"][PROVIDER]["notificationVolume"], 25.4);

   fs::write(&session_file, json!({ "user_id": OTHER_ACCOUNT }).to_string()).unwrap();
   assert!(js::<bool>("fixture.lease.read() === null"));
   js::<()>(r#"(() => {
      fixture.writeStatus = "";
      fixture.lease.compareAndSet("notificationVolume", 25.4, 80).then(result => { fixture.writeStatus = result; });
   })()"#);
   wait(|| js::<String>("fixture.writeStatus") == "unavailable");
   assert_eq!(lock(&recorder.volumes).as_slice(), [25]);
   let final_saved: Value = serde_json::from_slice(&fs::read(choices_path).unwrap()).unwrap();
   assert_eq!(final_saved, saved);
   eprintln!("Verified loaded coordinator {js_sha} provider {wasm_sha}, consent, real callback and account-switch revocation");
}

#[test]
#[ignore = "requires an isolated test process and the choice-enabled Midnightcord bundle and WASM"]
fn built_coordinator_and_wasm_complete_manual_choice() {
   let root = isolated_root();
   let source = fs::read_to_string(present("MIDNIGHTCORD_SDK_E2E_COORDINATOR")).unwrap();
   let bytes = fs::read(present("MIDNIGHTCORD_SDK_E2E_PROVIDER")).unwrap();
   let js_sha = crate::repos::sha256(source.as_bytes());
   let wasm_sha = crate::repos::sha256(&bytes);
   let home = root.join("fixture-state");
   fs::create_dir(&home).unwrap();
   let session_file = root.join("session.json");
   fs::write(&session_file, json!({ "user_id": ACCOUNT }).to_string()).unwrap();
   let choices_path = home.join("plugins.json");
   fs::write(&choices_path, json!({ "enabled": [COORDINATOR, CHOICE_PROVIDER] }).to_string()).unwrap();
   let recorder = Box::leak(Box::new(Recorder { prompts: Mutex::default(), volumes: Mutex::default(), profile: None,
      manual: Some(Mutex::default()) }));
   let writes = recorder.manual.as_ref().unwrap();

   // The empty registry and recorded platform calls use only the test process.
   let image = crate::target().unwrap();
   let registry = Box::leak(Box::new(GatewayRegistry::default()));
   let started = crate::start_hooked(recorder, image, registry, home, vec![
      Plugin { name: COORDINATOR.to_owned(), code: Code::Js(source) },
      Plugin { name: CHOICE_PROVIDER.to_owned(), code: Code::Wasm(bytes) },
   ]).unwrap();
   assert_eq!(crate::code_sha256(COORDINATOR).as_deref(), Some(js_sha.as_str()));
   assert_eq!(crate::code_sha256(CHOICE_PROVIDER).as_deref(), Some(wasm_sha.as_str()));
   for name in [COORDINATOR, CHOICE_PROVIDER] {
      let plugin = crate::plugins().into_iter().find(|plugin| plugin.name == name).unwrap();
      assert!(started.plugins.iter().any(|loaded| loaded == name) && matches!(plugin.state, PluginState::On),
         "{name} did not start: {:?}", plugin.state);
   }
   assert!(crate::wasm::session::settle(Duration::from_secs(5)));
   js::<()>(r#"(() => { fixture.provider = "Midnightcord-MessageClickActions"; })()"#);
   assert!(js::<bool>(r#"(() => {
      const visible = fixture.phoenix.ui.companionPluginStates();
      return Object.keys(visible).join() === fixture.provider && visible[fixture.provider] === "enabled";
   })()"#), "the exact active gesture provider must appear in the catalogue");
   assert!(js::<bool>("fixture.phoenix.settings.requestSidecarSync?.(fixture.provider) == null"));
   assert!(js::<bool>(r#"fixture.phoenix.settings.requestSidecarWrite(fixture.provider, "doubleClickModifier", "NONE", "CTRL") == null"#));

   js::<()>(r#"(() => {
      fixture.lease = fixture.phoenix.settings.requestSidecarRead(fixture.provider);
      fixture.accepted = null;
      fixture.lease.approved.then(result => { fixture.accepted = result; });
   })()"#);
   assert!(js::<bool>("fixture.lease.read() === null && fixture.accepted === null"));
   wait(|| !lock(&recorder.prompts).is_empty());
   {
      let prompts = lock(&recorder.prompts);
      let (prompt, choice) = &prompts[0];
      assert_eq!(prompt.coordinator, COORDINATOR);
      assert_eq!(prompt.provider, CHOICE_PROVIDER);
      assert_eq!(prompt.coordinator_sha256, js_sha);
      assert_eq!(prompt.provider_sha256, wasm_sha);
      assert_eq!(prompt.keys, ["doubleClickAction", "doubleClickOthersAction", "doubleClickModifier"]);
      choice.answer(true);
   }
   wait(|| js::<bool>("fixture.accepted === true"));
   assert!(js::<bool>(r#"(() => {
      const state = fixture.lease.read();
      return Object.getPrototypeOf(state) === null && Object.keys(state).length === 3 &&
         state.doubleClickAction === "EDIT" && state.doubleClickOthersAction === "REPLY" && state.doubleClickModifier === "NONE";
   })()"#));
   assert!(js::<bool>(r#"(() => {
      const settings = fixture.phoenix.settings;
      fixture.rejected = [];
      for (const [key, expected, next] of [
         ["doubleClickAction", "EDIT", "DELETE"],
         ["doubleClickOthersAction", "REPLY", "EDIT"],
         ["doubleClickModifier", "NONE", "ALT"],
      ]) settings.requestSidecarWrite(fixture.provider, key, expected, next).result.then(result => fixture.rejected.push(result));
      return settings.requestSidecarWrite(fixture.provider, "doubleClickModifier", "NONE", new String("CTRL")) == null;
   })()"#));
   wait(|| js::<bool>("fixture.rejected.length === 3 && fixture.rejected.every(value => value === 'unavailable')"));
   assert!(lock(writes).is_empty());

   let gesture = json!({"id":"100000000000000071","channel_id":CHOICE_CHANNEL,"author":{"id":ACCOUNT},"content":"Fixture"}).to_string();
   let tap = |ctrl| crate::wasm_double_tap(&gesture, Some(TapModifiers { ctrl, shift: false }));
   assert_eq!(tap(false), Some(Gesture::Edit));
   let begin = |expected: &str, next: &str| js::<()>(&format!(r#"(() => {{
      fixture.result = "";
      fixture.write = fixture.phoenix.settings.requestSidecarWrite(fixture.provider, "doubleClickModifier", "{expected}", "{next}");
      fixture.write.result.then(result => {{ fixture.result = result; }});
   }})()"#));
   let answer = |index: usize, previous: &str, next: &str, accepted: bool| {
      let prompts = lock(writes);
      let prompt = &prompts[index];
      assert_eq!(prompt.identity.coordinator_sha256, js_sha);
      assert_eq!(prompt.identity.provider_sha256, wasm_sha);
      assert_eq!(prompt.identity.keys, ["doubleClickModifier"]);
      assert_eq!(prompt.key, "doubleClickModifier");
      assert_eq!(prompt.previous, previous);
      assert_eq!(prompt.next, next);
      prompt.choice.answer(accepted);
   };

   let original = fs::read(&choices_path).unwrap();
   begin("NONE", "CTRL");
   wait(|| lock(writes).len() == 1);
   answer(0, "NONE", "CTRL", false);
   wait(|| js::<String>("fixture.result") == "denied");
   assert_eq!(fs::read(&choices_path).unwrap(), original);

   begin("NONE", "CTRL");
   wait(|| lock(writes).len() == 2);
   js::<()>("fixture.write.close()");
   answer(1, "NONE", "CTRL", true);
   wait(|| js::<String>("fixture.result") == "denied");
   assert_eq!(fs::read(&choices_path).unwrap(), original);
   assert_eq!(tap(false), Some(Gesture::Edit));

   begin("NONE", "CTRL");
   wait(|| lock(writes).len() == 3);
   answer(2, "NONE", "CTRL", true);
   wait(|| !js::<String>("fixture.result").is_empty());
   assert_eq!(js::<String>("fixture.result"), "applied");
   assert!(js::<bool>("fixture.lease.read().doubleClickModifier === 'CTRL'"));
   let saved: Value = serde_json::from_slice(&fs::read(&choices_path).unwrap()).unwrap();
   assert_eq!(saved["settings"][CHOICE_PROVIDER], json!({"doubleClickModifier":"CTRL"}));
   // Only the real WASM callback can replace the active gesture's modifier.
   assert_eq!(tap(false), None);
   assert_eq!(tap(true), Some(Gesture::Edit));

   begin("CTRL", "SHIFT");
   wait(|| lock(writes).len() == 4);
   fs::write(&session_file, json!({ "user_id": OTHER_ACCOUNT }).to_string()).unwrap();
   assert!(js::<bool>("fixture.lease.read() === null"));
   answer(3, "CTRL", "SHIFT", true);
   wait(|| js::<String>("fixture.result") == "denied");
   assert_eq!(serde_json::from_slice::<Value>(&fs::read(choices_path).unwrap()).unwrap(), saved);
   eprintln!("Verified loaded coordinator {js_sha} provider {wasm_sha}, enum approval, real modifier callback and account-switch revocation");
}

#[test]
#[ignore = "requires an isolated test process and empty test directories"]
fn scoped_profile_patch_revokes_old_account() {
   let root = isolated_root();
   let recorder = start_profile_fixture(&root, None);
   assert!(js::<bool>(r#"fixture.phoenix.discord.canPatchForForeground("/users/@me")"#));

   let writes = &recorder.profile.as_ref().unwrap().writes;
   let script = format!(r#"(() => {{
      fixture.status = 0;
      fixture.result = '';
      fixture.error = '';
      fixture.phoenix.discord.patchForForeground('{ACCOUNT}', '/users/@me', {{ avatar: '{PROFILE_IMAGE}' }})
         .then(async response => {{ fixture.status = response.status; fixture.result = await response.text(); }},
            error => {{ fixture.error = error.message; }});
   }})()"#);

   js::<()>(&script);
   wait(|| lock(writes).len() == 1);
   {
      let recorded = lock(writes);
      assert_eq!(recorded[0].0.to_string(), ACCOUNT);
      assert_eq!(recorded[0].1, json!({"avatar":PROFILE_IMAGE}));
      recorded[0].2.answer(true);
   }
   wait(|| !js::<String>("fixture.result").is_empty());
   assert_eq!(js::<i32>("fixture.status"), 200);
   let projected: Value = serde_json::from_str(&js::<String>("fixture.result")).unwrap();
   assert_eq!(projected, json!({"id":ACCOUNT, "avatar":PROFILE_HASH}));

   js::<()>(&script);
   wait(|| lock(writes).len() == 2);
   fs::write(root.join("session.json"), json!({"user_id":OTHER_ACCOUNT}).to_string()).unwrap();
   lock(writes)[1].2.answer(true);
   wait(|| !js::<String>("fixture.error").is_empty());
   assert!(js::<String>("fixture.error").contains("active account"));
   assert!(js::<bool>("fixture.status === 0 && fixture.result === ''"));
}

fn start_profile_fixture(root: &Path, place: Option<GuildPlace>) -> &'static Recorder {
   let home = root.join("fixture-state");
   fs::create_dir(&home).unwrap();
   fs::write(root.join("session.json"), json!({"user_id":ACCOUNT}).to_string()).unwrap();
   fs::write(home.join("plugins.json"), json!({"enabled":[COORDINATOR]}).to_string()).unwrap();

   // Seed an opaque in-memory transport ID without dispatching a request.
   const OFFLINE_MARKER: &str = "synthetic-offline-profile-fixture";
   let _ = discord::observe_request("GET", "https://discord.com/api/v10/users/@me", &[
      ("authorization".to_owned(), OFFLINE_MARKER.to_owned()),
   ], &[]);
   let transport = discord::held_session_id(&|marker| marker == OFFLINE_MARKER).unwrap();
   let recorder = Box::leak(Box::new(Recorder {
      prompts: Mutex::default(), volumes: Mutex::default(),
      profile: Some(ProfileFixture { transport, writes: Mutex::default(), place: Mutex::new(place) }), manual: None,
   }));
   let image = crate::target().unwrap();
   let registry = Box::leak(Box::new(GatewayRegistry::default()));
   let started = crate::start_hooked(recorder, image, registry, home, vec![Plugin {
      name: COORDINATOR.to_owned(),
      code: Code::Js("// @permissions discord-read discord-write\nvoid phoenix;".to_owned()),
   }]).unwrap();
   assert!(started.plugins.iter().any(|name| name == COORDINATOR));
   recorder
}

#[test]
#[ignore = "requires an isolated test process and empty test directories"]
fn scoped_guild_profile_checks_selected_channel() {
   let root = isolated_root();
   let place = GuildPlace { guild: 72_u64.try_into().unwrap(), channel: 73_u64.try_into().unwrap() };
   let recorder = start_profile_fixture(&root, Some(place));
   let fixture = recorder.profile.as_ref().unwrap();
   let writes = &fixture.writes;
   let run = |guild, channel| js::<()>(&format!(r#"(() => {{
      fixture.result = '';
      fixture.error = '';
      fixture.phoenix.discord.patchGuildProfileForForeground('{ACCOUNT}', '{guild}', '{channel}', {{ nick: 'Test' }})
         .then(async response => {{ fixture.result = await response.text(); }}, error => {{ fixture.error = error.message; }});
   }})()"#));

   for (guild, channel) in [(71, 73), (72, 74)] {
      run(guild, channel);
      wait(|| !js::<String>("fixture.error").is_empty());
      assert!(lock(writes).is_empty());
   }
   run(72, 73);
   wait(|| lock(writes).len() == 1);
   {
      let recorded = lock(writes);
      assert_eq!(recorded[0].0.to_string(), ACCOUNT);
      assert_eq!(recorded[0].1, json!({"nick":"Test"}));
      recorded[0].2.answer(true);
   }
   wait(|| !js::<String>("fixture.result").is_empty());
   let value: Value = serde_json::from_str(&js::<String>("fixture.result")).unwrap();
   assert_eq!(value, json!({"user":{"id":ACCOUNT}, "guild_id":"72", "nick":"Test"}));

   run(72, 73);
   wait(|| lock(writes).len() == 2);
   *lock(&fixture.place) = Some(GuildPlace { channel: 74_u64.try_into().unwrap(), ..place });
   lock(writes)[1].2.answer(true);
   wait(|| !js::<String>("fixture.error").is_empty());
   assert!(js::<String>("fixture.error").contains("channel"));
   assert!(js::<bool>("fixture.result === ''"));
}

#[test]
#[ignore = "requires an isolated test process and empty test directories"]
fn guild_emoji_does_not_confirm_after_channel_change() {
   const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAAAAABX3VL4AAAADklEQVR4nGNsYGBiYAAAApIAhPd8o1gAAAAASUVORK5CYII=";
   let root = isolated_root();
   let place = GuildPlace { guild: 72_u64.try_into().unwrap(), channel: 73_u64.try_into().unwrap() };
   let recorder = start_profile_fixture(&root, Some(place));
   let fixture = recorder.profile.as_ref().unwrap();
   let writes = &fixture.writes;
   let bytes = serde_json::to_string(&STANDARD.decode(PNG).unwrap()).unwrap();
   let run = |slot: &str| js::<()>(&format!(r#"(() => {{
      fixture.{slot} = '';
      fixture.phoenix.discord.createGuildEmojiForForeground('{ACCOUNT}', '72', '73', 'fixture_emoji',
         {{ format: 'png', bytes: new Uint8Array({bytes}) }})
         .then(result => {{ fixture.{slot} = JSON.stringify(result); }});
   }})()"#));
   let result = |slot: &str| {
      let script = format!("fixture.{slot}");
      wait(|| !js::<String>(&script).is_empty());
      serde_json::from_str::<Value>(&js::<String>(&script)).unwrap()
   };

   run("first");
   wait(|| lock(writes).len() == 1);
   run("busy");
   assert_eq!(result("busy"), json!({"status":"refused", "reason":"busy"}));
   {
      let recorded = lock(writes);
      assert_eq!(recorded[0].0.to_string(), ACCOUNT);
      assert_eq!(recorded[0].1, json!({"name":"fixture_emoji", "image":format!("data:image/png;base64,{PNG}")}));
      recorded[0].2.answer(true);
   }
   assert_eq!(result("first"), json!({"status":"created", "emoji":{"id":"55", "name":"fixture_emoji", "animated":false}}));

   run("changed");
   wait(|| lock(writes).len() == 2);
   *lock(&fixture.place) = Some(GuildPlace { channel: 74_u64.try_into().unwrap(), ..place });
   lock(writes)[1].2.answer(true);
   assert_eq!(result("changed"), json!({"status":"unconfirmed"}));
   run("stale");
   assert_eq!(result("stale"), json!({"status":"refused", "reason":"stale"}));
   assert_eq!(lock(writes).len(), 2);
}

#[test]
#[ignore = "requires an isolated test process and empty test directories"]
fn guild_sticker_does_not_confirm_after_lease_expiry() {
   let root = isolated_root();
   let place = GuildPlace { guild: 72_u64.try_into().unwrap(), channel: 73_u64.try_into().unwrap() };
   let recorder = start_profile_fixture(&root, Some(place));
   let fixture = recorder.profile.as_ref().unwrap();
   let writes = &fixture.writes;
   let bytes = serde_json::to_string(&png_sticker(320)).unwrap();
   let run = |slot: &str, channel, timeframe| js::<()>(&format!(r#"(() => {{
      fixture.{slot} = '';
      fixture.phoenix.discord.createGuildStickerForForeground('{ACCOUNT}', '72', '{channel}', {{
         name:'Sticker Noël', description:'Un sticker', tags:'👋', format:'png', bytes:new Uint8Array({bytes}), remainingMs:{timeframe}
      }}).then(result => {{ fixture.{slot} = JSON.stringify(result); }});
   }})()"#));
   let result = |slot: &str| {
      let script = format!("fixture.{slot}");
      wait(|| !js::<String>(&script).is_empty());
      serde_json::from_str::<Value>(&js::<String>(&script)).unwrap()
   };
   run("foreign", 74, 30_000);
   assert_eq!(result("foreign"), json!({"status":"refused", "reason":"stale"}));
   assert!(lock(writes).is_empty());
   run("created", 73, 30_000);
   wait(|| lock(writes).len() == 1);
   {
      let recorded = lock(writes);
      assert_eq!(recorded[0].0.to_string(), ACCOUNT);
      assert_eq!(recorded[0].1["path"], "/guilds/72/stickers");
      let body = recorded[0].1["body"].as_str().unwrap();
      for field in ["name", "description", "tags", "file"] {
         assert!(body.contains(&format!("Content-Disposition: form-data; name=\"{field}\"")));
      }
      recorded[0].2.answer(true);
   }
   assert_eq!(result("created"), json!({"status":"created", "sticker":{"id":"55", "name":"Sticker Noël", "format":"png"}}));

   run("expired", 73, 500);
   wait(|| lock(writes).len() == 2);
   std::thread::sleep(Duration::from_millis(550));
   lock(writes)[1].2.answer(true);
   assert_eq!(result("expired"), json!({"status":"unconfirmed"}));
   run("invalid", 73, 0);
   assert_eq!(result("invalid"), json!({"status":"refused", "reason":"invalid"}));
   assert_eq!(lock(writes).len(), 2);
}
