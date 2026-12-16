//! JavaScript adapters for the verified foreground user's global and selected guild profile.

use std::{num::NonZeroU64, sync::{Arc, atomic::{AtomicBool, Ordering}}};

use rquickjs::{CatchResultExt, Ctx, Function, Object, Value, object::Filter};

use crate::{
   fetch::Response,
   permissions::{Permission, Permissions},
   profile_images::{GuildFields, GuildPlace, GuildProfile, MAX_BODY_BYTES, PATH, ProfileImages},
};

use super::{
   background::{Settlement, in_background},
   foreground_read::{Scope, account_id, rejected, while_current},
   http::response_object,
   register_unload,
};

const STALE: &str = "The active account, session or plugin changed during the profile update";
const STALE_GUILD: &str = "The active account, guild, channel or plugin changed during the profile update";
const INVALID_PATH: &str = "This operation only updates the current user's global profile images";
const INVALID_BODY: &str = "Expected a bounded avatar or banner PNG, JPEG or GIF data URL";
const INVALID_GUILD: &str = "Expected canonical guild and channel IDs";
const INVALID_GUILD_BODY: &str = "Expected a bounded guild nickname, bio, avatar or banner";
const FAILED: &str = "Discord did not confirm the profile image update";
const FAILED_GUILD: &str = "Discord did not confirm the guild profile update";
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
   let fields = own_fields(ctx, body, false)?;
   ProfileImages::new(fields.avatar, fields.banner)
}

pub(super) fn own_data_descriptors<'js>(ctx: &Ctx<'js>, body: Value<'js>) -> Option<Object<'js>> {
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
   Some(entries)
}

pub(super) fn own_data_value<'js>(entries: &Object<'js>, key: &str) -> Option<Value<'js>> {
   let entry: Object<'_> = entries.get(key).ok()?;
   if !entry.keys::<String>().any(|key| matches!(key.as_deref(), Ok("value"))) || !entry.get::<_, bool>("enumerable").ok()? {
      return None;
   }
   entry.get("value").ok()
}

fn own_fields<'js>(ctx: &Ctx<'js>, body: Value<'js>, guild: bool) -> Option<GuildFields> {
   let entries = own_data_descriptors(ctx, body)?;
   let fits: Function<'_> = ctx.eval("(text, max) => text.length <= max").catch(ctx).ok()?;
   let mut fields = GuildFields::default();
   for key in entries.own_keys::<String>(Filter::new().string()) {
      let key = key.ok()?;
      let (destination, maximum) = match key.as_str() {
         "avatar" => (&mut fields.avatar, MAX_BODY_BYTES),
         "banner" => (&mut fields.banner, MAX_BODY_BYTES),
         "nick" if guild => (&mut fields.nick, 32),
         "bio" if guild => (&mut fields.bio, 190),
         _ => return None,
      };
      let value = own_data_value(&entries, &key)?.into_string()?;
      if !fits.call::<_, bool>((value.clone(), maximum)).ok()? {
         return None;
      }
      *destination = Some(value.to_string().ok()?);
   }
   Some(fields)
}

pub(super) fn place_is_current(scope: &Scope, place: GuildPlace) -> bool {
   crate::platform().is_some_and(|platform| platform.discord_guild_profile_is_current(scope.session(), place))
}

pub struct PatchSettlement {
   scope: Scope,
   place: Option<GuildPlace>,
   response: Option<Response>,
}

impl PatchSettlement {
   pub(super) fn project<'js>(self, ctx: &Ctx<'js>) -> rquickjs::Result<Result<Value<'js>, String>> {
      let live = || self.scope.is_current(ctx) && self.place.is_none_or(|place| place_is_current(&self.scope, place));
      let stale = if self.place.is_some() { STALE_GUILD } else { STALE };
      if !live() {
         return Ok(Err(stale.to_owned()));
      }
      let failed = if self.place.is_some() { FAILED_GUILD } else { FAILED };
      let Some(response) = self.response else { return Ok(Err(failed.to_owned())) };
      while_current(live, || response_object(ctx, &response).map(Object::into_value))
         .map_or_else(|| Ok(Err(stale.to_owned())), |result| result.map(Ok))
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
   let current_owner = owner.clone();
   let current_permissions = Arc::clone(permissions);
   let current_live = Arc::clone(&live);
   api.set("patchForForeground", Function::new(ctx.clone(), move |ctx: Ctx<'js>, account: String, path: String, body: Value<'js>| {
      if path != PATH {
         return rejected(&ctx, INVALID_PATH);
      }
      let Some(request) = patch_body(&ctx, body) else { return rejected(&ctx, INVALID_BODY) };
      let Ok(scope) = Scope::capture(&ctx, &current_owner, &current_permissions, &account, STALE) else { return rejected(&ctx, STALE) };
      let Some(pending) = Pending::acquire() else { return rejected(&ctx, BUSY) };
      let live = Arc::clone(&current_live);
      in_background(&ctx, &current_owner, move || {
         let response = scope.run(|session| {
            let response = crate::platform()?.discord_patch_profile_images(session, &request, live).ok()?;
            request.project(session.selection.account, response)
         }).flatten();
         drop(pending);
         Settlement::ProfileImages(PatchSettlement { scope, place: None, response })
      })
   })?)?;

   let permissions = Arc::clone(permissions);
   api.set("patchGuildProfileForForeground", Function::new(ctx.clone(), move |ctx: Ctx<'js>, account: String, guild: String, channel: String, body: Value<'js>| {
      let place = account_id(&guild).and_then(NonZeroU64::new).zip(account_id(&channel).and_then(NonZeroU64::new))
         .map(|(guild, channel)| GuildPlace { guild, channel });
      let Some(place) = place else { return rejected(&ctx, INVALID_GUILD) };
      let Some(request) = own_fields(&ctx, body, true).and_then(|fields| GuildProfile::new(place, fields)) else {
         return rejected(&ctx, INVALID_GUILD_BODY);
      };
      let Ok(scope) = Scope::capture(&ctx, &owner, &permissions, &account, STALE_GUILD) else {
         return rejected(&ctx, STALE_GUILD);
      };
      if !place_is_current(&scope, place) {
         return rejected(&ctx, STALE_GUILD);
      }
      let Some(pending) = Pending::acquire() else { return rejected(&ctx, BUSY) };
      let live = Arc::clone(&live);
      in_background(&ctx, &owner, move || {
         let response = scope.run(|session| {
            let platform = crate::platform()?;
            if !live.load(Ordering::Acquire) || !platform.discord_guild_profile_is_current(session, place) {
               return None;
            }
            let response = platform.discord_patch_guild_profile(session, &request, live).ok()?;
            request.project(session.selection.account, response)
         }).flatten();
         drop(pending);
         Settlement::ProfileImages(PatchSettlement { scope, place: Some(place), response })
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
            assert!(!api.contains_key("patchGuildProfileForForeground").unwrap());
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
            (r#"fixture.patchForForeground('42', '/users/@me', {nick: 'no'})"#, INVALID_BODY),
            (r#"fixture.patchGuildProfileForForeground('42', '12', '13', {nick: 'Renée', banner: image})"#, STALE_GUILD),
            (r#"fixture.patchGuildProfileForForeground('42', '0012', '13', {nick: 'no'})"#, INVALID_GUILD),
            (r#"fixture.patchGuildProfileForForeground('42', '12', '13/456', {nick: 'no'})"#, INVALID_GUILD),
            (r#"fixture.patchGuildProfileForForeground('42', '12', '13', {roles: ['123']})"#, INVALID_GUILD_BODY),
            (r#"fixture.patchGuildProfileForForeground('42', '12', '13', {bio: null})"#, INVALID_GUILD_BODY),
            (r#"fixture.patchGuildProfileForForeground('42', '12', '13', {nick: 'x\ny'})"#, INVALID_GUILD_BODY),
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
