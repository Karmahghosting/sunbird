//! Promises that worker threads settle.

use std::{
   cmp::Reverse,
   collections::BinaryHeap,
   sync::{
      Condvar,
      Mutex,
      PoisonError,
      atomic::{
         AtomicBool,
         AtomicU64,
         Ordering,
      },
   },
   time::{
      Duration,
      Instant,
   },
};

use rquickjs::{
   CatchResultExt,
   Ctx,
   Exception,
   Value,
};

use crate::{
   discord,
   fetch,
   js::{
      Engine,
      Registry,
      http::response_object,
      saw,
   },
   permissions::Links,
   store,
};

impl Engine {
   /// Settles promise `id` with what its worker thread produced, and runs what
   /// awaited it.
   pub fn settle(&self, id: u64, settlement: Settlement) {
      self.with(|ctx| {
         let Some((resolve, reject)) = ctx
            .userdata::<Registry<'_>>()
            .and_then(|registry| registry.pending.borrow_mut().remove(&id))
            .map(|(_, resolve, reject)| (resolve, reject))
         else {
            return;
         };
         let value: rquickjs::Result<Result<Value<'_>, String>> = match settlement {
            Settlement::Fetch(Ok(response)) => {
               response_object(&ctx, &response).map(|object| Ok(object.into_value()))
            },
            #[cfg(all(windows, target_arch = "x86_64"))]
            Settlement::BinaryFetch(read) => read.project(&ctx),
            Settlement::Discord(Ok(response)) => {
               // Discord's reply, so its URLs vouch for a plugin's rewrites as the
               // app's own replies do. Not its errors, which quote back whatever
               // value the plugin sent.
               if (200..300).contains(&response.status) {
                  saw(&ctx, &Links::scan(&String::from_utf8_lossy(&response.body)));
               }
               response_object(&ctx, &response).map(|object| Ok(object.into_value()))
            },
            Settlement::Bool(Ok(value)) => Ok(Ok(Value::new_bool(ctx.clone(), value))),
            Settlement::Int(Ok(number)) => Ok(Ok(Value::new_int(ctx.clone(), number))),
            Settlement::Bool(Err(err)) | Settlement::Int(Err(err)) => Ok(Err(err)),
            Settlement::Text(Ok(text)) => {
               rquickjs::String::from_str(ctx.clone(), &text).map(|text| Ok(text.into_value()))
            },
            Settlement::Rows(Ok(rows)) => {
               serde_json::to_string(&rows)
                  .map_err(|err| Exception::throw_internal(&ctx, &err.to_string()))
                  .and_then(|json| ctx.json_parse(json))
                  .map(Ok)
            },
            Settlement::Json(Ok(Some(json))) => ctx.json_parse(json).map(Ok),
            Settlement::Json(Ok(None)) => Ok(Ok(Value::new_null(ctx.clone()))),
            #[cfg(all(windows, target_arch = "x86_64"))]
            Settlement::FavoriteGifWrite(write) => write.project(&ctx),
            #[cfg(all(windows, target_arch = "x86_64"))]
            Settlement::FavoriteGifs(read) => read.project(&ctx),
            #[cfg(all(windows, target_arch = "x86_64"))]
            Settlement::ForegroundRead(read) => read.project(&ctx),
            #[cfg(all(windows, target_arch = "x86_64"))]
            Settlement::ProfileImages(write) => write.project(&ctx),
            #[cfg(all(windows, target_arch = "x86_64"))]
            Settlement::FriendInvite(write) => write.project(&ctx),
            #[cfg(all(windows, target_arch = "x86_64"))]
            Settlement::SpotifyActivity(read) => read.project(&ctx),
            #[cfg(all(windows, target_arch = "x86_64"))]
            Settlement::GuildEmoji(create) => create.project(&ctx).map(Ok),
            #[cfg(all(windows, target_arch = "x86_64"))]
            Settlement::GuildSticker(create) => create.project(&ctx).map(Ok),
            #[cfg(all(windows, target_arch = "x86_64"))]
            Settlement::NewGuildNotifications(update) => update.project(&ctx),
            #[cfg(all(windows, target_arch = "x86_64"))]
            Settlement::SidecarRead { lease, accepted } => Ok(Ok(Value::new_bool(ctx.clone(), lease.settle(&ctx, accepted)))),
            #[cfg(all(windows, target_arch = "x86_64"))]
            Settlement::SidecarWrite(result) => {
               rquickjs::String::from_str(ctx.clone(), result.project(&ctx)).map(|status| Ok(status.into_value()))
            },
            #[cfg(all(windows, target_arch = "x86_64"))]
            Settlement::SidecarSync(result) => {
               rquickjs::String::from_str(ctx.clone(), result.project(&ctx)).map(|status| Ok(status.into_value()))
            },
            #[cfg(all(windows, target_arch = "x86_64"))]
            Settlement::LocalFile { scope, result } => {
               let live = || scope.is_current(&ctx);
               match result {
                  Ok(Some(file)) => local_file_value(&ctx, &file.bytes, live).map(Ok),
                  Err(message) if live() => Ok(Err(message)),
                  Ok(None) | Err(_) => Ok(Ok(Value::new_null(ctx.clone()))),
               }
            },
            #[cfg(all(windows, target_arch = "x86_64"))]
            Settlement::LocalFiles { scope, result } => {
               let live = || scope.is_current(&ctx);
               match result {
                  Ok(Some(files)) => local_files_value(&ctx, &files, live).map(Ok),
                  Err(message) if live() => Ok(Err(message)),
                  Ok(None) | Err(_) => Ok(Ok(Value::new_null(ctx.clone()))),
               }
            },
            #[cfg(all(windows, target_arch = "x86_64"))]
            Settlement::LocalFileSave { scope, status } => {
               let status = if status == "cancelled" || scope.is_current(&ctx) {
                  status
               } else {
                  // The save may have completed before revocation. Do not expose its outcome.
                  "unavailable"
               };
               rquickjs::String::from_str(ctx.clone(), status).map(|status| Ok(status.into_value()))
            },
            #[cfg(all(windows, target_arch = "x86_64"))]
            Settlement::LocalThemeInstall { scope, status } => {
               let status = if status == "cancelled" || scope.is_current(&ctx) {
                  status
               } else {
                  "cancelled"
               };
               rquickjs::String::from_str(ctx.clone(), status).map(|status| Ok(status.into_value()))
            },
            Settlement::Fetch(Err(err)) => Ok(Err(err.to_string())),
            Settlement::Unit(Ok(())) => Ok(Ok(Value::new_undefined(ctx.clone()))),
            Settlement::Discord(Err(err))
            | Settlement::Text(Err(err))
            | Settlement::Unit(Err(err)) => Ok(Err(err.to_string())),
            Settlement::Rows(Err(err)) | Settlement::Json(Err(err)) => Ok(Err(err.to_string())),
         };
         let outcome = value.and_then(|value| {
            match value {
               Ok(value) => resolve.call::<_, ()>((value,)),
               Err(message) => {
                  reject.call::<_, ()>((Exception::from_message(ctx.clone(), &message)?,))
               },
            }
         });
         if let Err(err) = outcome.catch(&ctx) {
            log::error!("settling promise {id}: {err}");
         }
      });
   }
}

/// What a worker thread hands back to settle a promise with.
pub enum Settlement {
   Bool(Result<bool, String>),
   #[cfg(all(windows, target_arch = "x86_64"))]
   FavoriteGifWrite(super::favorite_gif_writes::Write),
   #[cfg(all(windows, target_arch = "x86_64"))]
   FavoriteGifs(super::favorite_gifs::FavoriteGifsRead),
   #[cfg(all(windows, target_arch = "x86_64"))]
   ForegroundRead(super::foreground_read::ForegroundRead),
   #[cfg(all(windows, target_arch = "x86_64"))]
   ProfileImages(super::profile_images::PatchSettlement),
   #[cfg(all(windows, target_arch = "x86_64"))]
   FriendInvite(super::friend_invites::ResultForAccount),
   #[cfg(all(windows, target_arch = "x86_64"))]
   SpotifyActivity(super::spotify_activity::Visibility),
   #[cfg(all(windows, target_arch = "x86_64"))]
   GuildEmoji(super::guild_emoji::CreateSettlement),
   #[cfg(all(windows, target_arch = "x86_64"))]
   GuildSticker(super::guild_sticker::CreateSettlement),
   #[cfg(all(windows, target_arch = "x86_64"))]
   NewGuildNotifications(super::guild_notifications::SettlementUpdate),
   #[cfg(all(windows, target_arch = "x86_64"))]
   SidecarRead {
      lease: std::sync::Arc<super::sidecar_read::ReadLease>,
      accepted: bool,
   },
   #[cfg(all(windows, target_arch = "x86_64"))]
   SidecarWrite(super::sidecar_read::WriteResult),
   #[cfg(all(windows, target_arch = "x86_64"))]
   SidecarSync(super::sidecar_read::SyncResult),
   Fetch(Result<fetch::Response, fetch::FetchError>),
   #[cfg(all(windows, target_arch = "x86_64"))]
   BinaryFetch(super::http::BinaryFetch),
   Discord(Result<fetch::Response, discord::DiscordError>),
   Text(Result<String, discord::DiscordError>),
   /// Resolves `undefined`.
   Unit(Result<(), discord::DiscordError>),
   Int(Result<i32, String>),
   Rows(Result<store::Rows, store::StoreError>),
   Json(Result<Option<String>, store::StoreError>),
   #[cfg(all(windows, target_arch = "x86_64"))]
   LocalFile {
      scope:  LocalFileScope,
      result: Result<Option<ScopedFileBytes>, String>,
   },
   #[cfg(all(windows, target_arch = "x86_64"))]
   LocalFiles {
      scope:  LocalFileScope,
      result: Result<Option<Vec<NamedFileBytes>>, String>,
   },
   #[cfg(all(windows, target_arch = "x86_64"))]
   LocalFileSave {
      scope:  LocalFileScope,
      status: &'static str,
   },
   #[cfg(all(windows, target_arch = "x86_64"))]
   LocalThemeInstall {
      scope:  LocalFileScope,
      status: &'static str,
   },
}

/// The exact foreground selection and loaded plugin that initiated a local picker.
#[cfg(all(windows, target_arch = "x86_64"))]
pub struct LocalFileScope {
   owner:     String,
   grant:     std::sync::Arc<crate::permissions::Permissions>,
   selection: store::SessionSelection,
}

#[cfg(all(windows, target_arch = "x86_64"))]
impl LocalFileScope {
   #[must_use]
   pub fn capture(
      ctx: &Ctx<'_>,
      owner: &str,
      grant: &std::sync::Arc<crate::permissions::Permissions>,
   ) -> Option<Self> {
      let active = super::granted(ctx, owner)?;
      if !std::sync::Arc::ptr_eq(&active, grant) {
         return None;
      }
      Some(Self {
         owner: owner.to_owned(),
         grant: active,
         selection: Self::foreground_selection()?,
      })
   }

   #[must_use]
   pub fn account(&self) -> u64 {
      self.selection.account
   }

   #[must_use]
   pub fn is_current(&self, ctx: &Ctx<'_>) -> bool {
      super::granted(ctx, &self.owner)
         .is_some_and(|active| std::sync::Arc::ptr_eq(&active, &self.grant))
         && self.foreground_is_current()
   }

   pub(super) fn foreground_is_current(&self) -> bool {
      Self::foreground_selection().as_ref() == Some(&self.selection)
   }

   fn foreground_selection() -> Option<store::SessionSelection> {
      // Desktop derives foreground_user from this same authoritative record.
      store::session_selection(&crate::state()?.files_dir())
   }
}

/// Data from a native open dialog, discarded if its session changed.
#[cfg(all(windows, target_arch = "x86_64"))]
pub struct ScopedFileBytes {
   pub bytes: Vec<u8>,
}

#[cfg(all(windows, target_arch = "x86_64"))]
impl ScopedFileBytes {
   pub fn clear(&mut self) {
      erase(&mut self.bytes);
      self.bytes.clear();
   }
}

#[cfg(all(windows, target_arch = "x86_64"))]
pub struct NamedFileBytes {
   pub filename: String,
   pub data:     ScopedFileBytes,
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn erase(bytes: &mut [u8]) {
   for byte in bytes {
      // SAFETY: the slice gives exclusive access to each initialized byte.
      unsafe { std::ptr::write_volatile(byte, 0) };
   }
   std::sync::atomic::compiler_fence(Ordering::SeqCst);
}

#[cfg(all(windows, target_arch = "x86_64"))]
impl Drop for ScopedFileBytes {
   fn drop(&mut self) {
      erase(&mut self.bytes);
   }
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn local_file_value<'js>(
   ctx: &Ctx<'js>,
   bytes: &[u8],
   mut current: impl FnMut() -> bool,
) -> rquickjs::Result<Value<'js>> {
   if !current() {
      return Ok(Value::new_null(ctx.clone()));
   }
   let array = rquickjs::TypedArray::<u8>::new_copy(ctx.clone(), bytes)?;
   if current() {
      return Ok(array.into_value());
   }
   wipe_unpublished_array(&array);
   Ok(Value::new_null(ctx.clone()))
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn wipe_unpublished_array(array: &rquickjs::TypedArray<'_, u8>) {
   if let Some(mut raw) = array.as_raw() {
      // SAFETY: the fresh array is unpublished, and no JS runs while it is cleared.
      erase(unsafe { raw.as_mut() });
   }
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn local_files_value<'js>(
   ctx: &Ctx<'js>,
   files: &[NamedFileBytes],
   mut current: impl FnMut() -> bool,
) -> rquickjs::Result<Value<'js>> {
   if !current() {
      return Ok(Value::new_null(ctx.clone()));
   }
   let mut arrays = Vec::with_capacity(files.len());
   let value = (|| {
      let result = rquickjs::Array::new(ctx.clone())?;
      for (index, file) in files.iter().enumerate() {
         let item = rquickjs::Object::new(ctx.clone())?;
         let array = rquickjs::TypedArray::<u8>::new_copy(ctx.clone(), &file.data.bytes)?;
         arrays.push(array.clone());
         item.set("filename", file.filename.as_str())?;
         item.set("data", array)?;
         result.set(index, item)?;
      }
      Ok(result.into_value())
   })();
   let still_current = current();
   if still_current && value.is_ok() {
      return value;
   }
   for array in &arrays {
      wipe_unpublished_array(array);
   }
   if still_current { value } else { Ok(Value::new_null(ctx.clone())) }
}

/// Runs `work` on its own thread and returns a promise it settles.
///
/// The resolvers stay in the registry, since JS values cannot leave the
/// thread that holds the engine, under `owner` so unloading it drops them.
/// When no thread starts, `work` is dropped unrun and this throws.
pub fn in_background<'js>(
   ctx: &Ctx<'js>,
   owner: &str,
   work: impl FnOnce() -> Settlement + Send + 'static,
) -> rquickjs::Result<rquickjs::Promise<'js>> {
   in_background_guarded(ctx, owner, (), work)
}

/// Keeps the caller's reservation until the worker has finished settling.
pub fn in_background_guarded<'js>(
   ctx: &Ctx<'js>,
   owner: &str,
   reservation: impl Send + 'static,
   work: impl FnOnce() -> Settlement + Send + 'static,
) -> rquickjs::Result<rquickjs::Promise<'js>> {
   let (promise, id) = pending(ctx, owner)?;
   let spawned = std::thread::Builder::new().spawn(move || {
      let _reservation = reservation;
      let settlement = work();
      if let Some(engine) = crate::engine() {
         engine.settle(id, settlement);
      }
   });
   if let Err(err) = spawned {
      if let Some(registry) = ctx.userdata::<Registry<'js>>() {
         registry.pending.borrow_mut().remove(&id);
      }
      return Err(Exception::throw_message(
         ctx,
         &format!("no thread for the work: {err}"),
      ));
   }
   Ok(promise)
}

/// A promise registered for [`Engine::settle`], and its id.
fn pending<'js>(ctx: &Ctx<'js>, owner: &str) -> rquickjs::Result<(rquickjs::Promise<'js>, u64)> {
   static NEXT: AtomicU64 = AtomicU64::new(0);

   let (promise, resolve, reject) = ctx.promise()?;
   let id = NEXT.fetch_add(1, Ordering::Relaxed);
   ctx.userdata::<Registry<'js>>()
      .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?
      .pending
      .borrow_mut()
      .insert(id, (owner.to_owned(), resolve, reject));
   Ok((promise, id))
}

/// Due times of the promises [`after`] returned, by id.
static TIMERS: Mutex<BinaryHeap<Reverse<(Instant, u64)>>> = Mutex::new(BinaryHeap::new());
static TIMER_WAKE: Condvar = Condvar::new();
static TIMER_STARTED: AtomicBool = AtomicBool::new(false);

/// A promise that resolves to `null` after `delay`. One thread waits for every
/// such promise, so plugins sleeping at once cost no thread each.
pub fn after<'js>(
   ctx: &Ctx<'js>,
   owner: &str,
   delay: Duration,
) -> rquickjs::Result<rquickjs::Promise<'js>> {
   // Started before the promise exists, so a thread that cannot start throws
   // here rather than leaving a promise nothing settles.
   if !TIMER_STARTED.swap(true, Ordering::AcqRel) {
      let started = std::thread::Builder::new()
         .name("phoenix-timers".to_owned())
         .spawn(settle_due);
      if let Err(err) = started {
         TIMER_STARTED.store(false, Ordering::Release);
         return Err(Exception::throw_message(
            ctx,
            &format!("timers: could not start their thread: {err}"),
         ));
      }
   }
   let (promise, id) = pending(ctx, owner)?;
   let due = Instant::now().checked_add(delay).unwrap_or_else(Instant::now);
   TIMERS
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .push(Reverse((due, id)));
   TIMER_WAKE.notify_one();
   Ok(promise)
}

/// Settles each timer once it is due, waiting until the next one otherwise.
fn settle_due() {
   let mut timers = TIMERS.lock().unwrap_or_else(PoisonError::into_inner);
   loop {
      let now = Instant::now();
      let mut due = Vec::new();
      while let Some(&Reverse((at, id))) = timers.peek()
         && at <= now
      {
         timers.pop();
         due.push(id);
      }
      if !due.is_empty() {
         drop(timers);
         if let Some(engine) = crate::engine() {
            for id in due {
               engine.settle(id, Settlement::Json(Ok(None)));
            }
         }
         timers = TIMERS.lock().unwrap_or_else(PoisonError::into_inner);
         continue;
      }
      timers = match timers.peek() {
         Some(&Reverse((at, _))) => {
            TIMER_WAKE
               .wait_timeout(timers, at.saturating_duration_since(now))
               .unwrap_or_else(PoisonError::into_inner)
               .0
         },
         None => TIMER_WAKE.wait(timers).unwrap_or_else(PoisonError::into_inner),
      };
   }
}

#[cfg(all(test, windows, target_arch = "x86_64"))]
mod local_file_tests {
   use super::*;

   #[test]
   fn only_a_current_selection_returns_bytes() {
      let runtime = rquickjs::Runtime::new().unwrap();
      let context = rquickjs::Context::full(&runtime).unwrap();
      context.with(|ctx| {
         assert!(local_file_value(&ctx, b"example", || false).unwrap().is_null());
         let mut calls = 0;
         let revoked = local_file_value(&ctx, b"example", || {
            calls += 1;
            calls == 1
         });
         assert_eq!(calls, 2);
         assert!(revoked.unwrap().is_null());
         let result = local_file_value(&ctx, b"example", || true).unwrap();
         let array = rquickjs::TypedArray::<u8>::from_value(result).unwrap();
         // SAFETY: this test runs no Javascript while the slice is in use.
         assert_eq!(unsafe { array.as_bytes() }.unwrap(), b"example");
      });
   }

   #[test]
   fn group_projection_returns_only_base_names_and_bytes_for_the_live_selection() {
      let runtime = rquickjs::Runtime::new().unwrap();
      let context = rquickjs::Context::full(&runtime).unwrap();
      context.with(|ctx| {
         let group = [
            NamedFileBytes {
               filename: "settings.json".to_owned(),
               data: ScopedFileBytes { bytes: vec![123, 125] },
            },
            NamedFileBytes {
               filename: "Theme.theme.css".to_owned(),
               data: ScopedFileBytes { bytes: vec![10] },
            },
         ];
         assert!(local_files_value(&ctx, &group, || false).unwrap().is_null());
         let mut calls = 0;
         let revoked = local_files_value(&ctx, &group, || {
            calls += 1;
            calls == 1
         });
         assert_eq!(calls, 2);
         assert!(revoked.unwrap().is_null());
         let result = local_files_value(&ctx, &group, || true).unwrap();
         ctx.globals().set("fixture", result).unwrap();
         let encoded: String = ctx
            .eval("JSON.stringify(fixture.map(({ filename, data }) => [filename, ...data]))")
            .unwrap();
         assert_eq!(encoded, r#"[["settings.json",123,125],["Theme.theme.css",10]]"#);
         assert!(ctx.eval::<bool, _>("fixture.every(x => Object.keys(x).length === 2)").unwrap());
      });
   }
}
