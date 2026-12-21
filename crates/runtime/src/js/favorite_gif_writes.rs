//! Foreground-only additions to Discord GIF favorites. Each plugin instance has
//! an independent cancellation queue. No raw settings or transport are exposed.

use std::sync::{
   Arc, Mutex, Weak,
   atomic::{AtomicBool, Ordering},
};

use rquickjs::{Array, CatchResultExt, Ctx, Function, Object, Value};

use super::{
   background::{Settlement, in_background_guarded},
   foreground_read::{Scope, account_id, rejected},
   register_unload,
};
use crate::{
   favorites::write::{self, Error, Input, Status},
   permissions::{Permission, Permissions},
};

const MAX_PENDING: usize = 4;
const MAX_INPUT: usize = 64 * 1024;

#[derive(Default)]
struct Queue {
   closed: bool,
   requests: Vec<(u64, Weak<AtomicBool>)>,
}

impl Queue {
   fn reserve(&mut self, account: u64) -> Option<Arc<AtomicBool>> {
      self.requests.retain(|(_, handle)| handle.strong_count() > 0);
      if self.closed || self.requests.len() >= MAX_PENDING {
         return None;
      }
      let live = Arc::new(AtomicBool::new(true));
      self.requests.push((account, Arc::downgrade(&live)));
      Some(live)
   }

   fn cancel(&mut self, account: Option<u64>) {
      if account.is_none() {
         self.closed = true;
      }
      for (id, handle) in &self.requests {
         if account.is_none_or(|expected| expected == *id) && let Some(live) = handle.upgrade() {
            live.store(false, Ordering::Release);
         }
      }
   }
}

fn inputs(raw: &str, batch: bool) -> Option<Vec<Option<Input>>> {
   if raw.len() > MAX_INPUT {
      return None;
   }
   if !batch {
      return Some(vec![serde_json::from_str(raw).ok()]);
   }
   let entries: Vec<serde_json::Value> = serde_json::from_str(raw).ok()?;
   if !(1..=write::BATCH).contains(&entries.len()) {
      return None;
   }
   Some(entries.into_iter().map(|value| serde_json::from_value(value).ok()).collect())
}

pub struct Write {
   scope: Scope,
   result: Result<Vec<Status>, Error>,
   batch: bool,
   live: Arc<AtomicBool>,
}

const fn name(status: Status) -> &'static str {
   match status {
      Status::Added => "added",
      Status::Present => "already-present",
      Status::Unsupported => "unsupported",
   }
}

impl Write {
   pub(super) fn project<'js>(self, ctx: &Ctx<'js>) -> rquickjs::Result<Result<Value<'js>, String>> {
      if !self.live.load(Ordering::Acquire) || !self.scope.is_current(ctx) {
         return Ok(Err(Error::Unconfirmed.message().to_owned()));
      }
      let results = match self.result {
         Ok(results) => results,
         Err(error) => return Ok(Err(error.message().to_owned())),
      };
      if self.batch {
         let array = Array::new(ctx.clone())?;
         for (index, status) in results.into_iter().enumerate() {
            array.set(index, name(status))?;
         }
         return Ok(Ok(array.into_value()));
      }
      let Some(status) = results.first() else {
         return Ok(Err(Error::Unconfirmed.message().to_owned()));
      };
      rquickjs::String::from_str(ctx.clone(), name(*status)).map(|s| Ok(s.into_value()))
   }
}

fn submit(scope: Scope, live: Arc<AtomicBool>, items: &[Option<Input>], batch: bool) -> Settlement {
   let current = || {
      live.load(Ordering::Acquire)
         && crate::engine().is_some_and(|engine| engine.with(|ctx| scope.is_current(&ctx)))
   };
   let result = crate::platform().map_or(Err(Error::Cancelled), |platform| {
      write::apply(
         items, current,
         || platform.discord_read_for_session(scope.session(), write::PATH).map_err(|_| Error::Unreadable),
         |patch| platform.discord_patch_favorite_gifs(scope.session(), patch, Arc::clone(&live))
            .map_err(|_| Error::Unconfirmed),
      )
   });
   Settlement::FavoriteGifWrite(Write { scope, result, batch, live })
}

pub(super) fn add<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   api: &Object<'js>,
   permissions: &Arc<Permissions>,
) -> rquickjs::Result<()> {
   if !permissions.allows(Permission::DiscordRead) || !permissions.allows(Permission::DiscordWrite) {
      return Ok(());
   }
   let queue = Arc::new(Mutex::new(Queue::default()));
   let pending = Arc::clone(&queue);
   register_unload(ctx, plugin, Function::new(ctx.clone(), move || {
      if let Ok(mut requests) = pending.lock() {
         requests.cancel(None);
      }
   })?)?;
   let favorites = Object::new(ctx.clone())?;
   for (method, batch) in [("addForForeground", false), ("addManyForForeground", true)] {
      let owner = plugin.to_owned();
      let permission = Arc::clone(permissions);
      let pending = Arc::clone(&queue);
      favorites.set(method, Function::new(ctx.clone(), move |ctx: Ctx<'js>, expected: String, data: Value<'js>| {
         if batch && data.as_array().is_none_or(|array| !(1..=write::BATCH).contains(&array.len())) {
            return rejected(&ctx, "Expected one to twelve GIFs");
         }
         let scope = match Scope::capture(&ctx, &owner, &permission, &expected, "Plugin session has changed") {
            Ok(scope) => scope,
            Err(reason) => return rejected(&ctx, reason),
         };
         let account = scope.session().selection.account;
         let Some(live) = pending.lock().ok().and_then(|mut q| q.reserve(account)) else {
            return rejected(&ctx, "GIF favorites queue unavailable");
         };
         // Even a toJSON callback may cancel this request or unload the plugin.
         let items = ctx.json_stringify(data).catch(&ctx).ok().flatten()
            .and_then(|json| json.to_string().ok()).and_then(|raw| inputs(&raw, batch));
         let Some(items) = items else { return rejected(&ctx, "Invalid GIF favorites input") };
         in_background_guarded(&ctx, &owner, Arc::clone(&live), move || submit(scope, live, &items, batch))
      })?)?;
   }
   favorites.set("cancelPendingForForeground", Function::new(ctx.clone(), move |expected: String| {
      if let Some(account) = account_id(&expected) && let Ok(mut requests) = queue.lock() {
         requests.cancel(Some(account));
      }
   })?)?;
   api.set("gifFavorites", favorites)
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn cancellation_is_local_to_the_account_and_plugin_instance() {
      let mut a = Queue::default();
      let mut b = Queue::default();
      let first = a.reserve(7).unwrap();
      let second = a.reserve(8).unwrap();
      let independent = b.reserve(7).unwrap();
      a.cancel(Some(7));
      assert!(!first.load(Ordering::Acquire));
      assert!(second.load(Ordering::Acquire));
      let fresh = a.reserve(7).unwrap();
      assert!(fresh.load(Ordering::Acquire));
      a.cancel(None);
      assert!(!fresh.load(Ordering::Acquire));
      assert!(!second.load(Ordering::Acquire));
      assert!(independent.load(Ordering::Acquire));
      assert!(a.reserve(7).is_none());
   }

   #[test]
   fn bounds_requests_until_workers_finish() {
      let mut queue = Queue::default();
      let pending: Vec<_> = (0..MAX_PENDING).map(|_| queue.reserve(1).unwrap()).collect();
      queue.cancel(Some(1));
      assert!(queue.reserve(1).is_none());
      drop(pending);
      assert!(queue.reserve(1).is_some());
   }

   #[test]
   fn ordered_inputs_and_wire_names() {
      let item = r#"{"url":"https://media.tenor.com/a.gif","src":"https://media.tenor.com/a.gif","width":70,"height":40,"format":1}"#;
      let rows = inputs(&format!("[null,{item},{{\"settings\":\"raw\"}}]"), true).unwrap();
      assert_eq!(rows.iter().map(Option::is_some).collect::<Vec<_>>(), [false, true, false]);
      assert!(inputs(item, false).unwrap()[0].is_some());
      assert!(inputs(item, true).is_none());
      assert!(inputs("[]", true).is_none());
      assert!(inputs(&format!("[{}]", [item; 13].join(",")), true).is_none());
      assert!(inputs(&"x".repeat(MAX_INPUT + 1), false).is_none());
      assert_eq!([Status::Added, Status::Present, Status::Unsupported].map(name),
         ["added", "already-present", "unsupported"]);
   }

   #[test]
   fn registered_methods_reject_unbound_sessions_without_dispatch() {
      use phoenix_sigs::registry::GatewayRegistry;
      crate::js::Engine::new(&GatewayRegistry::default()).unwrap().with(|ctx| {
         let grants = Arc::new(Permissions::Declared([Permission::DiscordRead, Permission::DiscordWrite].into()));
         let api = Object::new(ctx.clone()).unwrap();
         add(&ctx, "fixture", &api, &grants).unwrap();
         for expression in [
            "fixture.gifFavorites.addForForeground('42', {})",
            "fixture.gifFavorites.addManyForForeground('42', [{}])",
            "fixture.gifFavorites.addManyForForeground('42', [])",
            "fixture.gifFavorites.addManyForForeground('42', Array(13))",
         ] {
            let invoke: Function<'_> = ctx.eval(format!("fixture => {expression}")).unwrap();
            let promise: rquickjs::Promise<'_> = invoke.call((api.clone(),)).unwrap();
            assert!(matches!(promise.result::<Value<'_>>(), Some(Err(rquickjs::Error::Exception))));
            let _ = ctx.catch();
         }
         let invoke: Function<'_> = ctx.eval("fixture => fixture.gifFavorites.cancelPendingForForeground('42')").unwrap();
         invoke.call::<_, ()>((api,)).unwrap();
      });
   }

   #[test]
   fn no_partial_permission_grants() {
      let runtime = rquickjs::Runtime::new().unwrap();
      let context = rquickjs::Context::full(&runtime).unwrap();
      context.with(|ctx| {
         for permission in [Permission::DiscordRead, Permission::DiscordWrite] {
            let grants = Arc::new(Permissions::Declared([permission].into()));
            let api = Object::new(ctx.clone()).unwrap();
            add(&ctx, "test", &api, &grants).unwrap();
            assert!(!api.contains_key("gifFavorites").unwrap());
         }
      });
   }
}
