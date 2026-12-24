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
//! $env:MIDNIGHTCORD_SDK_E2E_COORDINATOR = Join-Path $assembly 'Midnightcord-CloudBidirectional.js'
//! $env:MIDNIGHTCORD_SDK_E2E_BUILD = '2.0.102170'
//! $env:MIDNIGHTCORD_SDK_E2E_PROVIDER = Join-Path $assembly 'Midnightcord-NotificationVolume.wasm'
//! $env:PHOENIX_HOME = $root
//! $env:TEMP = $env:TMP = $env:LOCALAPPDATA = $scratch
//! $env:LIBDISCORD_ROAMING_DIR = $env:APPDATA = $roaming
//! cargo test --locked --offline -p phoenix-runtime --lib -- --ignored --exact js::sidecar_read::artifact_fixture::built_coordinator_and_wasm_complete_scoped_sync --nocapture
//! ```
//!
//! The test loads only these two input artifacts. It creates all account and
//! plugin state under the fresh root and uses neither a network nor a window.
//! The profile test uses the same isolated directories, requires no bundle,
//! and runs separately as `js::sidecar_read::artifact_fixture::scoped_profile_patch_revokes_old_account`.
//! The guild test is `js::sidecar_read::artifact_fixture::scoped_guild_profile_checks_selected_channel`.
//! The emoji test is `js::sidecar_read::artifact_fixture::guild_emoji_does_not_confirm_after_channel_change`.
//! The sticker test is `js::sidecar_read::artifact_fixture::guild_sticker_does_not_confirm_after_lease_expiry`.
//! The GIF test is `js::sidecar_read::artifact_fixture::gif_favorites_are_versioned_and_bound_to_the_active_account`.
//! To exercise the same public GIF APIs on the loaded JS bundle, run
//! `js::sidecar_read::artifact_fixture::built_coordinator_round_trips_scoped_gif_favorites`
//! in a fresh process and empty fixture root with `MIDNIGHTCORD_SDK_E2E_COORDINATOR` set.
//! This checks the bindings the coordinator receives, without opening the picker or contacting Teams.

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
   Code, DiscordBuild, Holding, Notice, Plugin, Platform, PluginState, Tweak, UiRefusal,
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
   coordinator: String,
   prompts: Mutex<Vec<(ConsentPrompt, Arc<Choice>)>>,
   volumes: Mutex<Vec<u8>>,
   profile: Option<ProfileFixture>,
}

struct ProfileFixture {
   transport: SessionId,
   writes: Mutex<Vec<(u64, Value, Arc<Choice>)>>,
   place: Mutex<Option<GuildPlace>>,
   pause_gif_read: Mutex<Option<Arc<PendingGifRead>>>,
}

#[derive(Default)]
struct PendingGifRead {
   captured: Choice,
   release: Choice,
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

   fn foreground_user(&self) -> Option<u64> {
      self.profile.as_ref()?;
      crate::store::session_account(&crate::state()?.files_dir())
   }

   fn discord_foreground_session(&self, account: u64) -> Option<ForegroundSession> {
      let profile = self.profile.as_ref()?;
      let selection = crate::store::session_selection(&crate::state()?.files_dir())?;
      (selection.account == account).then_some(ForegroundSession { selection, transport: profile.transport })
   }

   fn discord_read_for_session(&self, scope: &ForegroundSession, path: &str) -> Result<Response, DiscordError> {
      let fixture = self.profile.as_ref().ok_or(DiscordError::NoSession)?;
      if path != crate::favorites::write::PATH
         || self.discord_foreground_session(scope.selection.account).as_ref() != Some(scope)
      {
         return Err(DiscordError::NoSession);
      }
      let snapshot = {
         let writes = lock(&fixture.writes);
         let mut own = writes.iter().filter(|(owner, _, _)| *owner == scope.selection.account);
         // Versions.data_version followed by this account's last favorite_gifs section.
         let mut bytes = vec![10, 2, 24, 5 + u8::try_from(own.clone().count()).unwrap()];
         if let Some((_, body, _)) = own.next_back() {
            bytes.extend(STANDARD.decode(body["settings"].as_str().unwrap()).unwrap());
         }
         bytes
      };
      // Intentionally return the captured response after a switch. The public
      // binding must reject the late result even when the transport succeeds.
      let pending = lock(&fixture.pause_gif_read).take();
      if let Some(pending) = pending {
         pending.captured.answer(true);
         assert!(pending.release.wait(Duration::from_secs(8)), "GIF read was not released");
      }
      Ok(Response {
         status: 200,
         headers: Vec::new(),
         body: serde_json::to_vec(&json!({"settings":STANDARD.encode(snapshot)})).unwrap(),
      })
   }

   fn discord_patch_favorite_gifs(
      &self, scope: &ForegroundSession, request: &crate::favorites::write::Patch, live: Arc<AtomicBool>,
   ) -> Result<Response, DiscordError> {
      let fixture = self.profile.as_ref().ok_or(DiscordError::NoSession)?;
      let account = scope.selection.account;
      if !live.load(Ordering::Acquire) || self.discord_foreground_session(account).as_ref() != Some(scope) {
         return Err(DiscordError::NoSession);
      }
      fixture.reply(account, request.body(), json!({"out_of_date":false}))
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
      if plugin == self.coordinator {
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
      let build = env::var("MIDNIGHTCORD_SDK_E2E_BUILD").unwrap_or_else(|_| "2.0.101321".to_owned());
      Some(DiscordBuild { build, distro: "windows-x86_64" })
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
   let path = present("MIDNIGHTCORD_SDK_E2E_COORDINATOR");
   let coordinator = path.file_stem().and_then(|stem| stem.to_str()).unwrap();
   let source = fs::read_to_string(&path).unwrap();
   let bytes = fs::read(present("MIDNIGHTCORD_SDK_E2E_PROVIDER")).unwrap();
   let js_sha = crate::repos::sha256(source.as_bytes());
   let wasm_sha = crate::repos::sha256(&bytes);
   let home = root.join("fixture-state");
   fs::create_dir(&home).unwrap();
   let session_file = root.join("session.json");
   assert!(!session_file.exists());
   fs::write(&session_file, json!({ "user_id": ACCOUNT }).to_string()).unwrap();
   let choices_path = home.join("plugins.json");
   fs::write(&choices_path, json!({ "enabled": [coordinator] }).to_string()).unwrap();
   let recorder = Box::leak(Box::new(Recorder {
      coordinator: coordinator.to_owned(), prompts: Mutex::default(), volumes: Mutex::default(), profile: None,
   }));

   // The test executable supplies its own image. It has no installed Discord
   // code and no gateway to hook. The fixture uses no native DLLs or network.
   let image = crate::target().unwrap();
   let registry = Box::leak(Box::new(GatewayRegistry::default()));
   let started = crate::start_hooked(recorder, image, registry, home, vec![
      Plugin { name: coordinator.to_owned(), code: Code::Js(source) },
      Plugin { name: PROVIDER.to_owned(), code: Code::Wasm(bytes) },
   ]).unwrap();
   assert_eq!(crate::code_sha256(coordinator).as_deref(), Some(js_sha.as_str()));
   assert_eq!(crate::code_sha256(PROVIDER).as_deref(), Some(wasm_sha.as_str()));
   for name in [coordinator, PROVIDER] {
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
      assert_eq!(prompt.coordinator, coordinator);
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

#[test]
#[ignore = "requires an isolated test process and empty test directories"]
fn gif_favorites_are_versioned_and_bound_to_the_active_account() {
   let root = isolated_root();
   let recorder = start_profile_fixture(&root, None);
   verify_gif_favorites(&root, recorder);
}

#[test]
#[ignore = "requires an isolated test process and the built Midnightcord coordinator"]
fn built_coordinator_round_trips_scoped_gif_favorites() {
   let root = isolated_root();
   let path = present("MIDNIGHTCORD_SDK_E2E_COORDINATOR");
   let coordinator = path.file_stem().and_then(|stem| stem.to_str()).unwrap();
   let source = fs::read_to_string(&path).unwrap();
   let sha = crate::repos::sha256(source.as_bytes());
   let recorder = start_profile_with_coordinator(&root, None, coordinator, source);
   assert_eq!(crate::code_sha256(coordinator).as_deref(), Some(sha.as_str()));
   verify_gif_favorites(&root, recorder);
   eprintln!("Verified loaded coordinator {sha}, scoped GIF writes, readback and account-switch revocation");
}

fn start_gif_read(account: &str) {
   js::<()>(&format!(r#"(() => {{
      fixture.gifRead = '';
      fixture.gifRejected = false;
      fixture.phoenix.discord.favoriteGifsForAccount('{account}').then(
         value => {{ fixture.gifRead = JSON.stringify(value); }},
         () => {{ fixture.gifRejected = true; }}
      );
   }})()"#));
}

fn finish_gif_read() -> Option<Value> {
   wait(|| js::<bool>("fixture.gifRejected || fixture.gifRead !== ''"));
   let result = js::<String>("fixture.gifRead");
   if js::<bool>("fixture.gifRejected") {
      assert!(result.is_empty());
      return None;
   }
   Some(serde_json::from_str(&result).unwrap())
}

fn verify_gif_favorites(root: &Path, recorder: &Recorder) {
   let profile = recorder.profile.as_ref().unwrap();
   let writes = &profile.writes;
   assert_eq!(js::<String>("fixture.phoenix.discord.foregroundUser()"), ACCOUNT);
   start_gif_read(OTHER_ACCOUNT);
   assert_eq!(finish_gif_read(), None);
   start_gif_read(ACCOUNT);
   assert_eq!(finish_gif_read(), Some(json!([])));
   let run = |account: &str, name: &str, batch: bool| js::<()>(&format!(r#"(() => {{
      fixture.result = '';
      fixture.error = '';
      const api = fixture.phoenix.gifFavorites;
      const item = {{url:'https://tenor.com/view/{name}', src:'https://media.tenor.com/{name}.gif',
         width:320, height:180, format:1}};
      const request = {batch}
         ? api.addManyForForeground('{account}', [item, item, {{...item, width:0}}])
         : api.addForForeground('{account}', item);
      request.then(result => {{ fixture.result = JSON.stringify(result); }},
         error => {{ fixture.error = String(error); }});
   }})()"#));

   run(OTHER_ACCOUNT, "first", false);
   wait(|| !js::<String>("fixture.error").is_empty());
   assert!(lock(writes).is_empty());
   run(ACCOUNT, "first", true);
   wait(|| lock(writes).len() == 1);
   {
      let recorded = lock(writes);
      assert_eq!(recorded[0].0.to_string(), ACCOUNT);
      assert_eq!(recorded[0].1["required_data_version"], 5);
      recorded[0].2.answer(true);
   }
   wait(|| !js::<String>("fixture.result").is_empty());
   assert_eq!(js::<String>("fixture.result"), r#"["added","already-present","unsupported"]"#);
   let first = json!({
      "url":"https://tenor.com/view/first", "src":"https://media.tenor.com/first.gif", "width":320, "height":180
   });
   start_gif_read(ACCOUNT);
   assert_eq!(finish_gif_read(), Some(json!([first])));
   run(ACCOUNT, "first", false);
   wait(|| !js::<String>("fixture.result").is_empty());
   assert_eq!(js::<String>("fixture.result"), r#""already-present""#);
   assert_eq!(lock(writes).len(), 1);

   run(ACCOUNT, "second", false);
   wait(|| lock(writes).len() == 2);
   js::<()>(&format!("fixture.phoenix.gifFavorites.cancelPendingForForeground('{ACCOUNT}')"));
   lock(writes)[1].2.answer(true);
   wait(|| !js::<String>("fixture.error").is_empty());
   assert!(js::<String>("fixture.result").is_empty());

   // The synthetic server already committed the cancelled request. Reading
   // it back must reveal both entries in picker order, without a second add.
   start_gif_read(ACCOUNT);
   assert_eq!(finish_gif_read(), Some(json!([first, {
      "url":"https://tenor.com/view/second", "src":"https://media.tenor.com/second.gif", "width":320, "height":180
   }])));
   assert_eq!(lock(writes).len(), 2);

   let pending = Arc::new(PendingGifRead::default());
   *lock(&profile.pause_gif_read) = Some(Arc::clone(&pending));
   start_gif_read(ACCOUNT);
   assert!(pending.captured.wait(Duration::from_secs(8)), "GIF read did not reach the fixture");
   let session = root.join("session.json");
   fs::write(&session, json!({"user_id":OTHER_ACCOUNT}).to_string()).unwrap();
   pending.release.answer(true);
   assert_eq!(finish_gif_read(), None);
   assert_eq!(js::<String>("fixture.phoenix.discord.foregroundUser()"), OTHER_ACCOUNT);
   start_gif_read(ACCOUNT);
   assert_eq!(finish_gif_read(), None);
   start_gif_read(OTHER_ACCOUNT);
   assert_eq!(finish_gif_read(), Some(json!([])));
   fs::write(&session, json!({"user_id":ACCOUNT}).to_string()).unwrap();

   run(ACCOUNT, "third", false);
   wait(|| lock(writes).len() == 3);
   assert_eq!(lock(writes)[2].1["required_data_version"], 7);
   fs::write(&session, json!({"user_id":OTHER_ACCOUNT}).to_string()).unwrap();
   lock(writes)[2].2.answer(true);
   wait(|| !js::<String>("fixture.error").is_empty());
   assert!(js::<String>("fixture.result").is_empty());
}

fn start_profile_fixture(root: &Path, place: Option<GuildPlace>) -> &'static Recorder {
   start_profile_with_coordinator(root, place, COORDINATOR, "// @permissions discord-read discord-write\nvoid phoenix;".to_owned())
}

fn start_profile_with_coordinator(
   root: &Path, place: Option<GuildPlace>, coordinator: &str, source: String,
) -> &'static Recorder {
   let home = root.join("fixture-state");
   fs::create_dir(&home).unwrap();
   fs::write(root.join("session.json"), json!({"user_id":ACCOUNT}).to_string()).unwrap();
   fs::write(home.join("plugins.json"), json!({"enabled":[coordinator]}).to_string()).unwrap();

   // Seed an opaque in-memory transport ID without dispatching a request.
   const OFFLINE_MARKER: &str = "synthetic-offline-profile-fixture";
   let _ = discord::observe_request("GET", "https://discord.com/api/v10/users/@me", &[
      ("authorization".to_owned(), OFFLINE_MARKER.to_owned()),
   ], &[]);
   let transport = discord::held_session_id(&|marker| marker == OFFLINE_MARKER).unwrap();
   let recorder = Box::leak(Box::new(Recorder {
      coordinator: coordinator.to_owned(),
      prompts: Mutex::default(), volumes: Mutex::default(),
      profile: Some(ProfileFixture {
         transport, writes: Mutex::default(), place: Mutex::new(place), pause_gif_read: Mutex::default(),
      }),
   }));
   let image = crate::target().unwrap();
   let registry = Box::leak(Box::new(GatewayRegistry::default()));
   let started = crate::start_hooked(recorder, image, registry, home, vec![Plugin {
      name: coordinator.to_owned(),
      code: Code::Js(source),
   }]).unwrap();
   assert!(started.plugins.iter().any(|name| name == coordinator));
   assert!(crate::plugins().iter().any(|plugin| plugin.name == coordinator && matches!(plugin.state, PluginState::On)));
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
