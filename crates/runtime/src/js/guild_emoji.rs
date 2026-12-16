//! Windows binding for the scoped one-shot emoji creation capability.

use std::{num::NonZeroU64, sync::{Arc, atomic::{AtomicBool, Ordering}}};

use rquickjs::{ArrayBuffer, CatchResultExt, Ctx, Exception, Function, Object, Promise, TypedArray, Value, object::Filter, qjs};

use crate::{
   guild_emoji::{Format, GuildEmoji, MAX_BYTES, Refusal, Result},
   permissions::{Permission, Permissions},
   profile_images::GuildPlace,
};

use super::{
   background::{Settlement, in_background},
   foreground_read::{Scope, account_id},
   profile_images::{own_data_descriptors, own_data_value, place_is_current},
   register_unload,
};

static PENDING: AtomicBool = AtomicBool::new(false);

pub(super) struct Pending;

impl Pending {
   pub(super) fn acquire() -> Option<Self> {
      PENDING.compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed).ok().map(|_| Self)
   }
}

impl Drop for Pending {
   fn drop(&mut self) { PENDING.store(false, Ordering::Release); }
}

fn image_bytes<'js>(ctx: &Ctx<'js>, body: Value<'js>) -> Option<(Format, Vec<u8>)> {
   let entries = own_data_descriptors(ctx, body)?;
   if entries.own_keys::<String>(Filter::new().string()).count() != 2 {
      return None;
   }
   let format = Format::parse(&own_data_value(&entries, "format")?.as_string()?.to_string().ok()?)?;
   let bytes = copy_owned_view(ctx, own_data_value(&entries, "bytes")?, MAX_BYTES)?;
   Some((format, bytes))
}

pub(super) fn copy_owned_view<'js>(ctx: &Ctx<'js>, value: Value<'js>, max_bytes: usize) -> Option<Vec<u8>> {
   let input = TypedArray::<u8>::from_value(value).ok()?;
   let buffer = input.arraybuffer().catch(ctx).ok()?;
   let ordinary = ArrayBuffer::new_copy(ctx.clone(), [0_u8]).catch(ctx).ok()?;

   // SAFETY: both values refer to live QuickJS objects. The native runtime creates `ordinary`
   // with JS_NewArrayBufferCopy, so the check is independent of JavaScript globals and prototypes.
   let ordinary_class = unsafe { qjs::JS_GetClassID(ordinary.as_value().as_raw()) };
   let actual_class = unsafe { qjs::JS_GetClassID(buffer.as_value().as_raw()) };
   if ordinary_class == 0 || actual_class != ordinary_class {
      return None;
   }

   // SAFETY: the authenticated backing store isn't shared. No JS runs while the slice is live,
   // and the host copies the bounded view before it starts a worker or validates the image.
   let bytes = unsafe { input.as_bytes() }
      .filter(|bytes| !bytes.is_empty() && bytes.len() <= max_bytes)
      .map(<[u8]>::to_vec);
   if ctx.has_exception() {
      let _ = ctx.catch();
   }
   bytes
}

fn encode<'js>(ctx: &Ctx<'js>, result: Result) -> rquickjs::Result<Value<'js>> {
   let encoded = serde_json::to_string(&result)
      .map_err(|error| Exception::throw_internal(ctx, &error.to_string()))?;
   ctx.json_parse(encoded)
}

fn refusal<'js>(ctx: &Ctx<'js>, reason: Refusal) -> rquickjs::Result<Promise<'js>> {
   let (promise, resolve, _) = ctx.promise()?;
   resolve.call::<_, ()>((encode(ctx, Result::refused(reason))?,))?;
   Ok(promise)
}

pub struct CreateSettlement {
   scope: Scope,
   place: GuildPlace,
   result: Result,
}

impl CreateSettlement {
   pub(super) fn project<'js>(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
      let current = || self.scope.is_current(ctx) && place_is_current(&self.scope, self.place);
      if !current() {
         return encode(ctx, self.result.after_scope_changed());
      }
      let refused = matches!(&self.result, Result::Refused { .. });
      let value = encode(ctx, self.result)?;
      if current() {
         return Ok(value);
      }
      encode(ctx, if refused { Result::refused(Refusal::Stale) } else { Result::Unconfirmed })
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
   api.set("createGuildEmojiForForeground", Function::new(ctx.clone(), move |ctx: Ctx<'js>, account: String,
      guild: String, channel: String, name: String, image: Value<'js>| {
      let ids = (|| Some((NonZeroU64::new(account_id(&guild)?)?, NonZeroU64::new(account_id(&channel)?)?)))();
      let Some((guild, channel)) = ids else { return refusal(&ctx, Refusal::Invalid) };
      if account_id(&account).is_none() || !crate::guild_emoji::valid_name(&name) {
         return refusal(&ctx, Refusal::Invalid);
      }
      let Some((format, bytes)) = image_bytes(&ctx, image) else { return refusal(&ctx, Refusal::Invalid) };
      let place = GuildPlace { guild, channel };
      let Ok(scope) = Scope::capture(&ctx, &owner, &grant, &account, "The active account changed") else {
         return refusal(&ctx, Refusal::Stale);
      };
      if !live.load(Ordering::Acquire) || !place_is_current(&scope, place) {
         return refusal(&ctx, Refusal::Stale);
      }
      let Some(pending) = Pending::acquire() else { return refusal(&ctx, Refusal::Busy) };
      let live = Arc::clone(&live);
      in_background(&ctx, &owner, move || {
         let result = if let Some(request) = GuildEmoji::new(place, name, format, &bytes) {
            let current = crate::engine().is_some_and(|engine| engine.with(|ctx| scope.is_current(&ctx)))
               && live.load(Ordering::Acquire) && place_is_current(&scope, place);
            if current {
               crate::platform().map_or_else(|| Result::refused(Refusal::Unavailable), |platform| {
                  platform.discord_create_guild_emoji(scope.session(), &request, live)
               })
            } else {
               Result::refused(Refusal::Stale)
            }
         } else {
            Result::refused(Refusal::Invalid)
         };
         drop(pending);
         Settlement::GuildEmoji(CreateSettlement { scope, place, result })
      })
   })?)
}

#[cfg(test)]
mod tests {
   use phoenix_sigs::registry::GatewayRegistry;
   use super::*;

   #[test]
   fn copies_only_the_own_genuine_byte_view_without_a_caller_callback() {
      crate::js::Engine::new(&GatewayRegistry::default()).unwrap().with(|ctx| {
         let value = ctx.eval(r#"(() => {
            const bytes = new Uint8Array([9, 1, 2, 9]).subarray(1, 3);
            for (const key of ['byteLength', 'length', 'buffer', 'byteOffset']) {
               Object.defineProperty(bytes, key, {get(){ throw Error(`called ${key}`); }});
            }
            return {format: 'png', bytes};
         })()"#).unwrap();
         let (format, bytes) = image_bytes(&ctx, value).unwrap();
         assert!(format == Format::Png);
         assert_eq!(bytes, [1, 2]);
         for expression in [
            "({get format() { throw Error('called format'); }, bytes:new Uint8Array([1])})",
            "({format:'png', get bytes() { throw Error('called bytes'); }})",
            "({format:'gif', bytes:new Uint8Array([1]), roles:['99']})",
            "({format:'PNG', bytes:new Uint8Array([1])})",
            "({format:'png', bytes:[1]})",
            "({format:'png', bytes:new Uint8ClampedArray([1])})",
            "({format:'gif', bytes:new Uint8Array()})",
            "({format:'png', bytes:new Uint8Array(256 * 1024 + 1)})",
            "({format:'png', bytes:new Proxy(new Uint8Array([1]), { get() { throw Error('called proxy'); } })})",
            "({format:'png', bytes:typeof SharedArrayBuffer === 'function' ? new Uint8Array(new SharedArrayBuffer(1)) : []})",
         ] {
            let value = ctx.eval(expression).unwrap();
            assert!(image_bytes(&ctx, value).is_none(), "{expression}");
            assert!(!ctx.has_exception(), "{expression}");
         }
      });
   }

   #[test]
   fn copy_brand_uses_native_class_ids_when_global_constructors_are_replaced() {
      let runtime = rquickjs::Runtime::new().unwrap();
      let context = rquickjs::Context::full(&runtime).unwrap();
      context.with(|ctx| {
         let ordinary: Value<'_> = ctx.eval("new Uint8Array([9, 8])").unwrap();
         let shared: Value<'_> = ctx.eval("typeof SharedArrayBuffer === 'function' ? new Uint8Array(new SharedArrayBuffer(2)) : null").unwrap();
         ctx.eval::<(), _>("globalThis.Object = globalThis.ArrayBuffer = globalThis.SharedArrayBuffer = () => { throw Error('replaced global invoked') }; void 0").unwrap();
         assert_eq!(copy_owned_view(&ctx, ordinary, MAX_BYTES), Some(vec![9, 8]));
         assert!(copy_owned_view(&ctx, shared, MAX_BYTES).is_none());
         assert!(!ctx.has_exception());
      });
   }

   #[test]
   fn exact_capability_requires_both_grants_and_returns_a_refusal_before_any_dispatch() {
      crate::js::Engine::new(&GatewayRegistry::default()).unwrap().with(|ctx| {
         let api = Object::new(ctx.clone()).unwrap();
         for grants in ["discord-read", "discord-write", "messages"] {
            let grant = Arc::new(format!("// @permissions {grants}\n").parse::<Permissions>().unwrap());
            add(&ctx, "fixture", &api, &grant).unwrap();
            assert!(!api.contains_key("createGuildEmojiForForeground").unwrap());
         }
         let grant = Arc::new("// @permissions discord-read discord-write\n".parse::<Permissions>().unwrap());
         add(&ctx, "fixture", &api, &grant).unwrap();
         for (arguments, expected) in [
            ("'42', '43', '44', 'good', {format:'png', bytes:new Uint8Array([1])}", "stale"),
            ("'42', '43', '44', 'bad!', {format:'png', bytes:new Uint8Array([1])}", "invalid"),
            ("'42', '43/44', '44', 'good', {format:'png', bytes:new Uint8Array([1])}", "invalid"),
            ("'42', '43', '44', 'good', {format:'png', bytes:new Uint8Array([1]), roles:[]}", "invalid"),
         ] {
            let invoke: Function<'_> = ctx.eval(format!("fixture => fixture.createGuildEmojiForForeground({arguments})")).unwrap();
            let promise: Promise<'_> = invoke.call((api.clone(),)).unwrap();
            let result: Object<'_> = promise.result().unwrap().unwrap();
            assert_eq!(result.get::<_, String>("status").unwrap(), "refused");
            assert_eq!(result.get::<_, String>("reason").unwrap(), expected);
         }
      });
   }
}
