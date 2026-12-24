//! JavaScript entry point for the verified new-guild notification update.

use std::{
   num::NonZeroU64,
   sync::{
      Arc,
      atomic::{AtomicBool, AtomicUsize, Ordering},
   },
};

use rquickjs::{CatchResultExt, Ctx, Function, Object, Promise, Value};

use crate::{
   guild_notifications::{NewGuildNotifications, UpdateResult},
   permissions::{Permission, Permissions},
};

use super::{
   background::{Settlement, in_background_guarded},
   foreground_read::{Scope, account_id},
   register_unload,
};

const MAX_PENDING: usize = 4;
static PENDING: AtomicUsize = AtomicUsize::new(0);

struct Pending;

impl Pending {
   fn acquire() -> Option<Self> {
      PENDING.try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
         (count < MAX_PENDING).then_some(count + 1)
      }).ok().map(|_| Self)
   }
}

impl Drop for Pending {
   fn drop(&mut self) {
      PENDING.fetch_sub(1, Ordering::Release);
   }
}

pub struct SettlementUpdate {
   scope:  Scope,
   result: UpdateResult,
}

impl SettlementUpdate {
   pub(super) fn project<'js>(self, ctx: &Ctx<'js>) -> rquickjs::Result<Result<Value<'js>, String>> {
      let result = if matches!(self.result, UpdateResult::Applied) && !self.scope.is_current(ctx) {
         UpdateResult::Unconfirmed
      } else {
         self.result
      };
      rquickjs::String::from_str(ctx.clone(), result.name()).map(|value| Ok(value.into_value()))
   }
}

pub(super) fn add<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   api: &Object<'js>,
   permissions: &Arc<Permissions>,
) -> rquickjs::Result<()> {
   if !permissions.allows(Permission::DiscordWrite) || !permissions.allows(Permission::DiscordRead) {
      return Ok(());
   }
   let live = Arc::new(AtomicBool::new(true));
   let revoked = Arc::clone(&live);
   register_unload(ctx, plugin, Function::new(ctx.clone(), move || {
      revoked.store(false, Ordering::Release);
   })?)?;
   let owner = plugin.to_owned();
   let permissions = Arc::clone(permissions);
   api.set("supportsNewGuildMobilePush", true)?;
   api.set(
      "applyNewGuildNotificationsForForeground",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, expected: String, guild: String, joined_at: String, preferences: Value<'js>| {
         let result = || {
            let guild = NonZeroU64::new(account_id(&guild)?)?;
            let preferences = ctx.json_stringify(preferences).catch(&ctx).ok().flatten()?.to_string().ok()?;
            let request = NewGuildNotifications::new(guild, &joined_at, &preferences)?;
            let scope = Scope::capture(&ctx, &owner, &permissions, &expected, "Plugin session has changed").ok()?;
            let pending = Pending::acquire()?;
            Some((scope, request, pending))
         };
         let Some((scope, request, pending)) = result() else { return refused(&ctx) };
         let live = Arc::clone(&live);
         in_background_guarded(&ctx, &owner, pending, move || {
            let ready = crate::engine().is_some_and(|engine| engine.with(|ctx| scope.is_current(&ctx)));
            let result = if ready && live.load(Ordering::Acquire) {
               crate::platform().map_or(UpdateResult::Refused, |platform| {
                  platform.discord_apply_new_guild_notifications(scope.session(), request, live)
               })
            } else {
               UpdateResult::Refused
            };
            Settlement::NewGuildNotifications(SettlementUpdate { scope, result })
         })
      })?,
   )
}

fn refused<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Promise<'js>> {
   let (promise, resolve, _) = ctx.promise()?;
   resolve.call::<_, ()>((UpdateResult::Refused.name(),))?;
   Ok(promise)
}
