//! Explicit, foreground-only changes. Callers must re-read their links after a write.
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use rquickjs::{Ctx, Function, Object, Value};

use super::{
   background::{Settlement, in_background},
   foreground_read::{Scope, rejected},
   register_unload,
};
use crate::{friend_invites::Change, permissions::{Permission, Permissions}};

const STALE: &str = "The active account, session or plugin changed during the friend invite operation";
const BUSY: &str = "A friend invite operation is already in progress";
static PENDING: AtomicBool = AtomicBool::new(false);

struct Guard;
impl Guard {
   fn acquire() -> Option<Self> {
      PENDING.compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed).ok().map(|_| Self)
   }
}
impl Drop for Guard {
   fn drop(&mut self) {
      PENDING.store(false, Ordering::Release);
   }
}

pub struct ResultForAccount {
   scope: Scope,
   confirmed: bool,
}

impl ResultForAccount {
   pub(super) fn project<'js>(self, ctx: &Ctx<'js>) -> rquickjs::Result<Result<Value<'js>, String>> {
      if !self.scope.is_current(ctx) {
         return Ok(Err(STALE.to_owned()));
      }
      Ok(Ok(Value::new_bool(ctx.clone(), self.confirmed)))
   }
}

pub(super) fn add<'js>(
   ctx: &Ctx<'js>, plugin: &str, api: &Object<'js>, permissions: &Arc<Permissions>,
) -> rquickjs::Result<()> {
   if !permissions.allows(Permission::DiscordRead) || !permissions.allows(Permission::DiscordWrite) {
      return Ok(());
   }
   let live_flag = Arc::new(AtomicBool::new(true));
   let state = Arc::clone(&live_flag);
   register_unload(ctx, plugin, Function::new(ctx.clone(), move || state.store(false, Ordering::Release))?)?;
   for (name, change) in [
      ("createFriendInviteForForeground", Change::Create),
      ("revokeFriendInvitesForForeground", Change::RevokeAll),
   ] {
      let owner = plugin.to_owned();
      let grant = Arc::clone(permissions);
      let active = Arc::clone(&live_flag);
      api.set(name, Function::new(ctx.clone(), move |ctx: Ctx<'js>, account: String| {
         let Ok(scope) = Scope::capture(&ctx, &owner, &grant, &account, STALE) else { return rejected(&ctx, STALE) };
         let Some(guard) = Guard::acquire() else { return rejected(&ctx, BUSY) };
         let live = Arc::clone(&active);
         in_background(&ctx, &owner, move || {
            let confirmed = scope.run(|session| {
               if !live.load(Ordering::Acquire) { return false; }
               crate::platform().and_then(|host| host.discord_change_friend_invites(session, change, live).ok())
                  .is_some_and(|response| change.confirmed(session.selection.account, response.status, &response.body))
            }).unwrap_or(false);
            drop(guard);
            Settlement::FriendInvite(ResultForAccount { scope, confirmed })
         })
      })?)?;
   }
   Ok(())
}

#[cfg(test)]
mod tests {
   use super::*;
   use rquickjs::Promise;
   use phoenix_sigs::registry::GatewayRegistry;
   use crate::js::Engine;

   #[test]
   fn locks_both_changes_until_the_worker_releases_its_guard() {
      let guard = Guard::acquire().unwrap();
      assert!(Guard::acquire().is_none());
      drop(guard);
      assert!(Guard::acquire().is_some());
   }

   #[test]
   fn needs_both_grants_and_a_live_foreground_context() {
      Engine::new(&GatewayRegistry::default()).unwrap().with(|ctx| {
         let api = Object::new(ctx.clone()).unwrap();
         for grants in ["discord-read", "discord-write"] {
            let grant = Arc::new(format!("// @permissions {grants}\n").parse::<Permissions>().unwrap());
            add(&ctx, "fixture", &api, &grant).unwrap();
            assert!(!api.contains_key("createFriendInviteForForeground").unwrap());
            assert!(!api.contains_key("revokeFriendInvitesForForeground").unwrap());
         }
         let grant = Arc::new("// @permissions discord-read discord-write\n".parse::<Permissions>().unwrap());
         add(&ctx, "fixture", &api, &grant).unwrap();
         for script in ["fixture.createFriendInviteForForeground('42')", "fixture.revokeFriendInvitesForForeground('42')"] {
            let call: Function<'_> = ctx.eval(format!("fixture => {script}")).unwrap();
            let promise: Promise<'_> = call.call((api.clone(),)).unwrap();
            assert!(matches!(promise.result::<Value<'_>>(), Some(Err(rquickjs::Error::Exception))));
            let message: String = ctx.catch().as_object().unwrap().get("message").unwrap();
            assert_eq!(message, STALE);
         }
      });
   }
}
