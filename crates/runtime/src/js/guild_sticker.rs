//! Windows binding for a single scoped sticker upload.

use std::{
   num::NonZeroU64,
   sync::{Arc, atomic::{AtomicBool, Ordering}},
   time::{Duration, Instant},
};

use rquickjs::{Ctx, Exception, Function, Object, Promise, Value, object::Filter};

use crate::{
   guild_emoji::Refusal,
   guild_sticker::{Format, GuildSticker, MAX_BYTES, MAX_REMAINING_MS, Result, StickerInput},
   permissions::{Permission, Permissions},
   profile_images::GuildPlace,
};

use super::{
   background::{Settlement, in_background},
   foreground_read::{Scope, account_id},
   guild_emoji::{Pending, copy_owned_view},
   profile_images::{own_data_descriptors, own_data_value, place_is_current},
   register_unload,
};

fn arguments<'js>(ctx: &Ctx<'js>, input: Value<'js>, started: Instant) -> Option<(StickerInput, Vec<u8>, Instant)> {
   let entries = own_data_descriptors(ctx, input)?;
   if entries.own_keys::<String>(Filter::new().string()).count() != 6 {
      return None;
   }
   let remaining = own_data_value(&entries, "remainingMs")?.as_number()?;
   if !(1.0..=MAX_REMAINING_MS as f64).contains(&remaining) || remaining.fract() != 0.0 {
      return None;
   }
   let deadline = started.checked_add(Duration::from_millis(remaining as u64))?;
   let text = |key| own_data_value(&entries, key)?.as_string()?.to_string().ok();
   let metadata = StickerInput {
      name: text("name")?,
      description: text("description")?,
      tags: text("tags")?,
      format: Format::parse(&text("format")?)?,
   };
   if !metadata.text_is_valid() {
      return None;
   }
   let bytes = copy_owned_view(ctx, own_data_value(&entries, "bytes")?, MAX_BYTES)?;
   Some((metadata, bytes, deadline))
}

fn encode<'js>(ctx: &Ctx<'js>, result: &Result) -> rquickjs::Result<Value<'js>> {
   let json = serde_json::to_string(result).map_err(|error| Exception::throw_internal(ctx, &error.to_string()))?;
   ctx.json_parse(json)
}

fn refusal<'js>(ctx: &Ctx<'js>, reason: Refusal) -> rquickjs::Result<Promise<'js>> {
   let (promise, resolve, _) = ctx.promise()?;
   resolve.call::<_, ()>((encode(ctx, &Result::refused(reason))?,))?;
   Ok(promise)
}

pub struct CreateSettlement {
   scope: Scope,
   place: GuildPlace,
   deadline: Instant,
   result: Result,
}

impl CreateSettlement {
   pub(super) fn project<'js>(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
      let current = || Instant::now() < self.deadline && self.scope.is_current(ctx)
         && place_is_current(&self.scope, self.place) && Instant::now() < self.deadline;
      if current() {
         let value = encode(ctx, &self.result)?;
         if current() {
            return Ok(value);
         }
      }
      encode(ctx, &self.result.after_scope_changed())
   }
}

pub(super) fn add<'js>(ctx: &Ctx<'js>, plugin: &str, api: &Object<'js>, grant: &Arc<Permissions>) -> rquickjs::Result<()> {
   if !grant.allows(Permission::DiscordRead) || !grant.allows(Permission::DiscordWrite) {
      return Ok(());
   }
   let live = Arc::new(AtomicBool::new(true));
   let close = Arc::clone(&live);
   register_unload(ctx, plugin, Function::new(ctx.clone(), move || close.store(false, Ordering::Release))?)?;
   let owner = plugin.to_owned();
   let grant = Arc::clone(grant);
   api.set("createGuildStickerForForeground", Function::new(ctx.clone(), move |ctx: Ctx<'js>, account: String,
      guild: String, channel: String, input: Value<'js>| {
      let started = Instant::now();
      let ids = (|| Some((NonZeroU64::new(account_id(&guild)?)?, NonZeroU64::new(account_id(&channel)?)?)))();
      let Some((guild, channel)) = ids else { return refusal(&ctx, Refusal::Invalid) };
      if account_id(&account).is_none() {
         return refusal(&ctx, Refusal::Invalid);
      }
      let Some((metadata, bytes, deadline)) = arguments(&ctx, input, started) else { return refusal(&ctx, Refusal::Invalid) };
      let place = GuildPlace { guild, channel };
      let Ok(scope) = Scope::capture(&ctx, &owner, &grant, &account, "The active account changed") else {
         return refusal(&ctx, Refusal::Stale);
      };
      if Instant::now() >= deadline || !live.load(Ordering::Acquire) || !place_is_current(&scope, place) || Instant::now() >= deadline {
         return refusal(&ctx, Refusal::Stale);
      }
      let Some(pending) = Pending::acquire() else { return refusal(&ctx, Refusal::Busy) };
      let live = Arc::clone(&live);
      in_background(&ctx, &owner, move || {
         let result = if Instant::now() >= deadline {
            Result::refused(Refusal::Stale)
         } else if let Some(request) = GuildSticker::new(place, deadline, metadata, &bytes) {
            let current = Instant::now() < deadline && live.load(Ordering::Acquire)
               && crate::engine().is_some_and(|engine| engine.with(|ctx| scope.is_current(&ctx)))
               && place_is_current(&scope, place) && Instant::now() < deadline;
            if current {
               crate::platform().map_or_else(|| Result::refused(Refusal::Unavailable), |platform| {
                  platform.discord_create_guild_sticker(scope.session(), &request, live)
               })
            } else {
               Result::refused(Refusal::Stale)
            }
         } else {
            Result::refused(Refusal::Invalid)
         };
         drop(pending);
         Settlement::GuildSticker(CreateSettlement { scope, place, deadline, result })
      })
   })?)
}

#[cfg(test)]
mod tests {
   use phoenix_sigs::registry::GatewayRegistry;
   use super::*;

   #[test]
   fn sticker_fields_enforce_exact_shape_and_a_finite_short_monotonic_lease() {
      crate::js::Engine::new(&GatewayRegistry::default()).unwrap().with(|ctx| {
         let started = Instant::now();
         let literal = "name:'Salut',description:'',tags:'wave',format:'png',bytes:new Uint8Array([0x89])";
         let input = |suffix: &str| ctx.eval(format!("({{{literal},{suffix}}})")).unwrap();
         let (_, bytes, deadline) = arguments(&ctx, input("remainingMs:30000"), started).unwrap();
         assert_eq!(bytes, [0x89]);
         assert_eq!(deadline.duration_since(started), Duration::from_secs(30));
         for suffix in [
            "remainingMs:0", "remainingMs:-1", "remainingMs:30001", "remainingMs:1.5", "remainingMs:Infinity",
            "remainingMs:NaN", "remainingMs:'5'", "remainingMs:5,role:'other'",
            "remainingMs:5,format:'lottie'", "remainingMs:5,bytes:new Uint8Array(512 * 1024 + 1)",
            "get remainingMs() { throw Error('getter called'); }",
         ] {
            assert!(arguments(&ctx, input(suffix), started).is_none(), "{suffix}");
            assert!(!ctx.has_exception(), "{suffix}");
         }
      });
   }
}
