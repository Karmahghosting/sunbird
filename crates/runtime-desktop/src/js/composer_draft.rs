//! Puts text into the verified foreground conversation's native draft.

use std::{
   path::PathBuf,
   sync::{
      Arc,
      atomic::{AtomicBool, AtomicUsize, Ordering},
   },
   time::{Duration, Instant},
};

use phoenix_runtime::{
   js::{
      background::{Settlement, in_background_guarded},
      granted, register_unload,
   },
   permissions::Permission,
   store::SessionSelection,
};
use rquickjs::{CatchResultExt, Ctx, Function, Object, Promise, Value, function::Opt};

use super::current_place::{canonical, verified_place};
use crate::composer::input;

const MAX_UNITS: usize = 4096;
const TIMEOUT: Duration = Duration::from_secs(1);
const MAX_WORKERS: usize = 8;
static WORKERS: AtomicUsize = AtomicUsize::new(0);

struct Worker;

impl Worker {
   fn reserve() -> Option<Self> {
      WORKERS.try_update(Ordering::AcqRel, Ordering::Acquire, |running| {
         (running < MAX_WORKERS).then_some(running + 1)
      }).ok().map(|_| Self)
   }
}

impl Drop for Worker {
   fn drop(&mut self) {
      WORKERS.fetch_sub(1, Ordering::Release);
   }
}

struct Draft {
   account: u64,
   channel: u64,
   text:    String,
}

impl Draft {
   fn parse(options: &Object<'_>) -> rquickjs::Result<Option<Self>> {
      let account = options.get::<_, String>("accountId")?;
      let channel = options.get::<_, String>("channelId")?;
      let text = options.get::<_, String>("text")?;
      let (Some(account), Some(channel)) = (canonical(&account), canonical(&channel)) else {
         return Ok(None);
      };
      Ok(valid_text(&text).then_some(Self { account, channel, text }))
   }
}

fn valid_text(text: &str) -> bool {
   !text.is_empty() && text.len() <= MAX_UNITS * 3 && !text.contains('\0')
      && text.encode_utf16().count() <= MAX_UNITS
}

struct Scope {
   files:    PathBuf,
   session:  SessionSelection,
   channel:  u64,
   live:     Arc<AtomicBool>,
   deadline: Instant,
}

impl Scope {
   fn capture(draft: &Draft, live: &Arc<AtomicBool>) -> Option<Self> {
      let files = phoenix_runtime::state()?.files_dir();
      let (session, place) = verified_place(&files)?;
      (live.load(Ordering::Acquire) && session.account == draft.account
         && place.channel.as_deref().and_then(canonical) == Some(draft.channel))
         .then(|| Self {
            files,
            session,
            channel: draft.channel,
            live: Arc::clone(live),
            deadline: Instant::now() + TIMEOUT,
         })
   }

   fn current(&self, channel: u64) -> bool {
      self.matches(channel, || verified_place(&self.files).map(|(session, place)| {
         (session, place.channel.as_deref().and_then(canonical))
      }))
   }

   fn matches(
      &self,
      drawn: u64,
      read: impl FnOnce() -> Option<(SessionSelection, Option<u64>)>,
   ) -> bool {
      if drawn != self.channel || Instant::now() >= self.deadline || !self.live.load(Ordering::Acquire) {
         return false;
      }
      read().is_some_and(|(session, channel)| {
         session == self.session && channel == Some(self.channel)
            && Instant::now() < self.deadline && self.live.load(Ordering::Acquire)
      })
   }
}

pub(super) fn bind<'js>(ctx: &Ctx<'js>, ui: &Object<'js>, plugin: &str) -> rquickjs::Result<()> {
   let Some(grant) = granted(ctx, plugin).filter(|grant| {
      input::located() && grant.allows(Permission::Messages)
   }) else { return Ok(()) };
   let live = Arc::new(AtomicBool::new(true));
   let close = Arc::clone(&live);
   register_unload(ctx, plugin, Function::new(ctx.clone(), move || {
      close.store(false, Ordering::Release);
   })?)?;
   let plugin = plugin.to_owned();
   ui.set(
      "insertComposerForForeground",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Opt<Value<'js>>| {
         let parsed = || {
            let object = options.0.as_ref()?.as_object()?;
            let draft = Draft::parse(object).catch(&ctx).ok().flatten()?;
            if !granted(&ctx, &plugin).is_some_and(|active| Arc::ptr_eq(&active, &grant)) {
               return None;
            }
            let scope = Scope::capture(&draft, &live)?;
            let worker = Worker::reserve()?;
            Some((draft, scope, worker))
         };
         let Some((draft, scope, worker)) = parsed() else { return refused(&ctx) };
         let owner = plugin.clone();
         let grant = Arc::clone(&grant);
         in_background_guarded(&ctx, &plugin, worker, move || {
            // Plugin evaluation can still fail after making this call. Wait on the worker
            // for that evaluation and its cleanup, and release the engine before queuing.
            let loaded = phoenix_runtime::engine().is_some_and(|engine| engine.with(|ctx| {
               granted(&ctx, &owner).is_some_and(|active| Arc::ptr_eq(&active, &grant))
            }));
            let inserted = loaded && scope.current(draft.channel) && input::insert_scoped(
               draft.channel,
               &draft.text,
               scope.deadline.saturating_duration_since(Instant::now()),
               move |drawn| scope.current(drawn),
            );
            Settlement::Bool(Ok(inserted))
         })
      })?,
   )
}

fn refused<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Promise<'js>> {
   let (promise, resolve, _) = ctx.promise()?;
   resolve.call::<_, ()>((false,))?;
   Ok(promise)
}

#[cfg(test)]
mod tests {
   use super::*;
   use phoenix_runtime::store::session_selection;
   use std::fs;

   const OWNER: u64 = 123_456_789_012_345_678;
   const CHANNEL: u64 = 123_456_789_012_345_679;

   struct SessionFixture(PathBuf);

   impl SessionFixture {
      fn new() -> Self {
         static NEXT: AtomicUsize = AtomicUsize::new(0);
         loop {
            let path = std::env::temp_dir().join(format!(
               "sunbird-composer-test-{}-{}",
               std::process::id(),
               NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            match fs::create_dir(&path) {
               Ok(()) => return Self(path),
               Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
               Err(error) => panic!("create test directory: {error}"),
            }
         }
      }

      fn select(&self, account: u64, step: &str) -> SessionSelection {
         fs::write(self.0.join("session.json"), format!(r#"{{"user_id":"{account}","fixture":"{step}"}}"#))
            .unwrap();
         session_selection(&self.0).unwrap()
      }
   }

   impl Drop for SessionFixture {
      fn drop(&mut self) {
         let _ = fs::remove_dir_all(&self.0);
      }
   }

   #[test]
   fn accepts_only_bounded_nonempty_native_text() {
      assert!(valid_text("salut\n\t "));
      assert!(valid_text(&"🍿".repeat(MAX_UNITS / 2)));
      assert!(valid_text(&"界".repeat(MAX_UNITS)));
      assert!(!valid_text(&"🍿".repeat(MAX_UNITS / 2 + 1)));
      assert!(!valid_text(&"a".repeat(MAX_UNITS + 1)));
      assert!(!valid_text("before\0after"));
      assert!(!valid_text(""));
   }

   #[test]
   fn rechecks_the_actual_drawn_channel_and_session_revision() {
      let fixture = SessionFixture::new();
      let first = fixture.select(OWNER, "initial");
      let mut scope = Scope {
         files: fixture.0.clone(),
         session: first.clone(),
         channel: CHANNEL,
         live: Arc::new(AtomicBool::new(true)),
         deadline: Instant::now() + Duration::from_secs(10),
      };
      assert!(scope.matches(CHANNEL, || Some((first.clone(), Some(CHANNEL)))));
      assert!(!scope.matches(CHANNEL + 1, || panic!("foreign editor must not read the scope")));
      assert!(!scope.matches(CHANNEL, || Some((first.clone(), Some(CHANNEL + 1)))));
      assert!(!scope.matches(CHANNEL, || Some((first.clone(), None))));
      assert!(!scope.matches(CHANNEL, || None));
      let other = fixture.select(OWNER + 1, "other-account");
      assert!(!scope.matches(CHANNEL, || Some((other, Some(CHANNEL)))));
      let returned = fixture.select(OWNER, "new-session-for-original-account");
      assert!(!scope.matches(CHANNEL, || Some((returned.clone(), Some(CHANNEL)))));
      scope.session = returned;
      assert!(!scope.matches(CHANNEL, || {
         scope.live.store(false, Ordering::Release);
         Some((scope.session.clone(), Some(CHANNEL)))
      }));
      scope.live = Arc::new(AtomicBool::new(true));
      scope.deadline = Instant::now();
      assert!(!scope.matches(CHANNEL, || panic!("expired draft must not read the scope")));
   }

   #[test]
   fn keeps_worker_reservations_bounded() {
      let mut workers = (0..MAX_WORKERS).map(|_| Worker::reserve().unwrap()).collect::<Vec<_>>();
      assert!(Worker::reserve().is_none());
      drop(workers.pop());
      assert!(Worker::reserve().is_some());
   }
}
