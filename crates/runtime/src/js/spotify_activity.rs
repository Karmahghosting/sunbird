//! Read or change one Spotify preference. No connection data is exposed.
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use rquickjs::{Ctx, Function, Object, Promise, Value};
use super::{
   background::{Settlement, in_background},
   foreground_read::{Scope, rejected},
   register_unload,
};
use crate::permissions::{Permission, Permissions};

const FAILED: &str = "Could not verify the current account's Spotify visibility";
const BUSY: &str = "A Spotify setting change is already in progress";
static PENDING: AtomicBool = AtomicBool::new(false);

struct Write;
impl Drop for Write {
   fn drop(&mut self) { PENDING.store(false, Ordering::Release); }
}

pub struct Visibility {
   scope: Scope,
   result: Option<bool>,
}

impl Visibility {
   pub(super) fn project<'js>(self, ctx: &Ctx<'js>) -> rquickjs::Result<Result<Value<'js>, String>> {
      Ok(self.result.filter(|_| self.scope.is_current(ctx))
         .map(|visible| Value::new_bool(ctx.clone(), visible)).ok_or_else(|| FAILED.to_owned()))
   }
}

struct Access {
   owner: String,
   permissions: Arc<Permissions>,
   live: Arc<AtomicBool>,
}

impl Access {
   fn run<'js>(&self, ctx: &Ctx<'js>, account: &str, change: Option<(bool, bool)>) -> rquickjs::Result<Promise<'js>> {
      let Ok(scope) = Scope::capture(ctx, &self.owner, &self.permissions, account, FAILED) else {
         return rejected(ctx, FAILED);
      };
      let write = if let Some((expected, desired)) = change {
         if expected == desired || !self.permissions.allows(Permission::DiscordWrite) { return rejected(ctx, FAILED); }
         if PENDING.compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed).is_err() {
            return rejected(ctx, BUSY);
         }
         Some(Write)
      } else {
         None
      };
      let live = Arc::clone(&self.live);
      in_background(ctx, &self.owner, move || {
         let result = scope.run(|session| crate::platform()?.discord_spotify_activity(session, change, live)).flatten();
         drop(write);
         Settlement::SpotifyActivity(Visibility { scope, result })
      })
   }
}

pub(super) fn add<'js>(
   ctx: &Ctx<'js>, plugin: &str, api: &Object<'js>, permissions: &Arc<Permissions>,
) -> rquickjs::Result<()> {
   if !permissions.allows(Permission::DiscordRead) { return Ok(()); }
   let live = Arc::new(AtomicBool::new(true));
   let state = Arc::clone(&live);
   register_unload(ctx, plugin, Function::new(ctx.clone(), move || state.store(false, Ordering::Release))?)?;
   let access = || Access { owner: plugin.to_owned(), permissions: Arc::clone(permissions), live: Arc::clone(&live) };
   let read = access();
   api.set("getSpotifyActivityForForeground", Function::new(ctx.clone(), move |ctx: Ctx<'js>, account: String| {
      read.run(&ctx, &account, None)
   })?)?;
   if permissions.allows(Permission::DiscordWrite) {
      let write = access();
      api.set("setSpotifyActivityForForeground", Function::new(ctx.clone(), move |ctx: Ctx<'js>, account: String, expected: bool, desired: bool| {
         write.run(&ctx, &account, Some((expected, desired)))
      })?)?;
   }
   Ok(())
}

#[cfg(test)]
mod tests {
   use super::*;
   use phoenix_sigs::registry::GatewayRegistry;
   use crate::js::Engine;

   #[test]
   fn gates_writes_separately_and_rejects_detached_calls() {
      Engine::new(&GatewayRegistry::default()).unwrap().with(|ctx| {
         for (grants, can_read, can_write) in [
            ("discord-write", false, false), ("discord-read", true, false), ("discord-read discord-write", true, true),
         ] {
            let api = Object::new(ctx.clone()).unwrap();
            let grant = Arc::new(format!("// @permissions {grants}\n").parse::<Permissions>().unwrap());
            add(&ctx, "fixture", &api, &grant).unwrap();
            assert_eq!(api.contains_key("getSpotifyActivityForForeground").unwrap(), can_read);
            assert_eq!(api.contains_key("setSpotifyActivityForForeground").unwrap(), can_write);
            if can_write {
               let call: Function<'_> = api.get("setSpotifyActivityForForeground").unwrap();
               let promise: Promise<'_> = call.call(("42", true, false)).unwrap();
               assert!(matches!(promise.result::<Value<'_>>(), Some(Err(rquickjs::Error::Exception))));
               let message: String = ctx.catch().as_object().unwrap().get("message").unwrap();
               assert_eq!(message, FAILED);
            }
         }
      });
   }
}
