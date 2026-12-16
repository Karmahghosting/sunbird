//! JavaScript adapter for writing only the verified foreground user's global images.

use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

use rquickjs::{CatchResultExt, Ctx, Function, Object, Value, object::Filter};

use crate::{
   fetch::Response,
   permissions::{Permission, Permissions},
   profile_images::{MAX_BODY_BYTES, PATH, ProfileImages},
};

use super::{
   background::{Settlement, in_background},
   foreground_read::{Scope, rejected, while_current},
   http::response_object,
   register_unload,
};

const STALE: &str = "The active account, session or plugin changed during the profile update";
const INVALID_PATH: &str = "This operation only updates the current user's global profile images";
const INVALID_BODY: &str = "Expected a bounded avatar or banner PNG, JPEG or GIF data URL";
const FAILED: &str = "Discord did not confirm the profile image update";
const BUSY: &str = "A profile image update is already in progress";

static PENDING: AtomicBool = AtomicBool::new(false);

struct Pending;

impl Pending {
   fn acquire() -> Option<Self> {
      PENDING.compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed).ok().map(|_| Self)
   }
}

impl Drop for Pending {
   fn drop(&mut self) {
      PENDING.store(false, Ordering::Release);
   }
}

fn patch_body<'js>(ctx: &Ctx<'js>, body: Value<'js>) -> Option<ProfileImages> {
   if body.is_proxy() || body.is_array() || body.is_function() {
      return None;
   }
   let object = body.as_object()?;
   let built_in: Object<'_> = ctx.globals().get("Object").ok()?;
   let builtin_prototype: Object<'_> = built_in.get("prototype").ok()?;
   if object.get_prototype().is_some_and(|prototype| prototype != builtin_prototype) {
      return None;
   }
   // Read own data properties. A getter or toJSON supplied by the caller is never evaluated.
   let descriptors: Function<'_> = built_in.get("getOwnPropertyDescriptors").ok()?;
   let entries: Object<'_> = descriptors.call((object.clone(),)).catch(ctx).ok()?;
   if entries.own_keys::<rquickjs::Atom<'_>>(Filter::new().symbol()).next().is_some() {
      return None;
   }
   let fits: Function<'_> = ctx.eval("(text, max) => text.length <= max").catch(ctx).ok()?;
   let mut avatar = None;
   let mut banner = None;
   for key in entries.own_keys::<String>(Filter::new().string()) {
      let key = key.ok()?;
      let destination = match key.as_str() {
         "avatar" => &mut avatar,
         "banner" => &mut banner,
         _ => return None,
      };
      let entry: Object<'_> = entries.get(key.as_str()).ok()?;
      if !entry.keys::<String>().any(|key| matches!(key.as_deref(), Ok("value"))) || !entry.get::<_, bool>("enumerable").ok()? {
         return None;
      }
      let value: rquickjs::String<'_> = entry.get("value").ok()?;
      if !fits.call::<_, bool>((value.clone(), MAX_BODY_BYTES)).ok()? {
         return None;
      }
      *destination = Some(value.to_string().ok()?);
   }
   ProfileImages::new(avatar, banner)
}

pub struct PatchSettlement {
   scope: Scope,
   response: Option<Response>,
}

impl PatchSettlement {
   pub(super) fn project<'js>(self, ctx: &Ctx<'js>) -> rquickjs::Result<Result<Value<'js>, String>> {
      let live = || self.scope.is_current(ctx);
      if !live() {
         return Ok(Err(STALE.to_owned()));
      }
      let Some(response) = self.response else { return Ok(Err(FAILED.to_owned())) };
      while_current(live, || response_object(ctx, &response).map(Object::into_value))
         .map_or_else(|| Ok(Err(STALE.to_owned())), |result| result.map(Ok))
   }
}

pub(super) fn add<'js>(
   ctx: &Ctx<'js>, plugin: &str, api: &Object<'js>, permissions: &Arc<Permissions>,
) -> rquickjs::Result<()> {
   if !permissions.allows(Permission::DiscordRead) || !permissions.allows(Permission::DiscordWrite) {
      return Ok(());
   }
   let live = Arc::new(AtomicBool::new(true));
   let revoked = Arc::clone(&live);
   register_unload(ctx, plugin, Function::new(ctx.clone(), move || revoked.store(false, Ordering::Release))?)?;
   api.set("canPatchForForeground", Function::new(ctx.clone(), |path: String| path == PATH)?)?;
   let owner = plugin.to_owned();
   let permissions = Arc::clone(permissions);
   api.set("patchForForeground", Function::new(ctx.clone(), move |ctx: Ctx<'js>, account: String, path: String, body: Value<'js>| {
      if path != PATH {
         return rejected(&ctx, INVALID_PATH);
      }
      let Some(request) = patch_body(&ctx, body) else { return rejected(&ctx, INVALID_BODY) };
      let Ok(scope) = Scope::capture(&ctx, &owner, &permissions, &account, STALE) else { return rejected(&ctx, STALE) };
      let Some(pending) = Pending::acquire() else { return rejected(&ctx, BUSY) };
      let live = Arc::clone(&live);
      in_background(&ctx, &owner, move || {
         let response = scope.run(|session| {
            let response = crate::platform()?.discord_patch_profile_images(session, &request, live).ok()?;
            request.project(session.selection.account, response)
         }).flatten();
         drop(pending);
         Settlement::ProfileImages(PatchSettlement { scope, response })
      })
   })?)
}

#[cfg(test)]
mod tests {
   use phoenix_sigs::registry::GatewayRegistry;
   use rquickjs::Promise;

   use crate::js::Engine;

   use super::*;

   const PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aNS0AAAAASUVORK5CYII=";

   #[test]
   fn does_not_invoke_user_code_to_read_or_serialize_the_request() {
      Engine::new(&GatewayRegistry::default()).unwrap().with(|ctx| {
         let make: Function<'_> = ctx.eval("image => ({avatar: image})").unwrap();
         let value = make.call((PNG,)).unwrap();
         assert!(patch_body(&ctx, value).is_some());
         for expression in [
            "null", "undefined", "[]", "({})", "({avatar: null})", "({avatar: new String(image)})",
            "({get avatar() { flag.called = true; return image; }})",
            "new Proxy({avatar: image}, {ownKeys() { flag.called = true; return ['avatar']; }})",
            "Object.create({avatar: image})", "(() => image)", "({avatar: image, username: 'no'})",
            "Object.assign(new Date(), {avatar: image})",
            "({avatar: image, [Symbol('extra')]: 'no'})", "({avatar: image, toJSON() { flag.called = true; return {avatar: image}; }})",
            "Object.defineProperty({}, 'avatar', {value: image})",
            "({banner: '= '.repeat(400000)})",
         ] {
            let flag = Object::new(ctx.clone()).unwrap();
            let make: Function<'_> = ctx.eval(format!("(image, flag) => ({expression})")).unwrap();
            assert!(patch_body(&ctx, make.call((PNG, flag.clone())).unwrap()).is_none(), "{expression}");
            assert!(!flag.contains_key("called").unwrap(), "{expression} executed caller code");
         }
      });
   }

   #[test]
   fn advertises_exactly_the_global_profile_endpoint_to_the_required_grants() {
      Engine::new(&GatewayRegistry::default()).unwrap().with(|ctx| {
         let api = Object::new(ctx.clone()).unwrap();
         for grants in ["discord-read", "discord-write", "messages"] {
            let grant = Arc::new(format!("// @permissions {grants}\n").parse::<Permissions>().unwrap());
            add(&ctx, "fixture", &api, &grant).unwrap();
            assert!(!api.contains_key("patchForForeground").unwrap());
            assert!(!api.contains_key("canPatchForForeground").unwrap());
         }
         let grant = Arc::new("// @permissions discord-read discord-write\n".parse::<Permissions>().unwrap());
         add(&ctx, "fixture", &api, &grant).unwrap();
         let can_patch: Function<'_> = api.get("canPatchForForeground").unwrap();
         assert!(can_patch.call::<_, bool>((PATH,)).unwrap());
         for path in ["/users/@me/", "/users/@me?x=1", "/Users/@me", "/users/@me/guilds/123/member", "/guilds/123/roles/456", "https://discord.com/api/v10/users/@me"] {
            assert!(!can_patch.call::<_, bool>((path,)).unwrap(), "{path}");
         }
         for (script, expected) in [
            (r#"fixture.patchForForeground('42', '/users/@me', {avatar: image})"#, STALE),
            (r#"fixture.patchForForeground('42', '/users/@me', {avatar: image, username: 'no'})"#, INVALID_BODY),
            (r#"fixture.patchForForeground('42', '/guilds/123/roles/456', {avatar: image})"#, INVALID_PATH),
         ] {
            let call: Function<'_> = ctx.eval(format!("(fixture, image) => {script}")).unwrap();
            let promise: Promise<'_> = call.call((api.clone(), PNG)).unwrap();
            assert!(matches!(promise.result::<Value<'_>>(), Some(Err(rquickjs::Error::Exception))));
            let error: String = ctx.catch().as_object().unwrap().get("message").unwrap();
            assert_eq!(error, expected);
         }
      });
   }
}
