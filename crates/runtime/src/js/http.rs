//! `phoenix.fetch` and `phoenix.discord`.

use std::sync::{
   Arc,
   atomic::{
      AtomicBool,
      Ordering,
   },
};

use rquickjs::{
   Ctx,
   Exception,
   Function,
   Object,
   Value,
   function::Opt,
};

use crate::{
   discord,
   fetch,
   js::{
      background::{
         Settlement,
         in_background,
      },
      intercept::add_discord_hooks,
      state,
   },
   permissions::{
      Permission,
      Permissions,
   },
   store,
};

/// `{status, ok, text(), json()}`, a subset of the web's `Response`.
pub fn response_object<'js>(
   ctx: &Ctx<'js>,
   response: &fetch::Response,
) -> rquickjs::Result<Object<'js>> {
   let object = Object::new(ctx.clone())?;
   object.set("status", response.status)?;
   object.set("ok", (200..300).contains(&response.status))?;
   let text = String::from_utf8_lossy(&response.body).into_owned();
   let json_text = text.clone();
   object.set("text", Function::new(ctx.clone(), move || text.clone())?)?;
   object.set(
      "json",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
         ctx.json_parse(json_text.clone())
      })?,
   )?;
   Ok(object)
}

/// A fetch-style `{method, headers, body}`. A body that is not a string is
/// sent as JSON.
struct Init {
   method:  String,
   headers: Vec<(String, String)>,
   body:    Option<Vec<u8>>,
}

impl Init {
   fn read<'js>(ctx: &Ctx<'js>, init: Option<Object<'js>>) -> rquickjs::Result<Self> {
      let mut out = Self {
         method:  "GET".to_owned(),
         headers: Vec::new(),
         body:    None,
      };
      let Some(init) = init else {
         return Ok(out);
      };
      if let Some(method) = init.get::<_, Option<String>>("method")? {
         out.method = method.to_ascii_uppercase();
      }
      if let Some(headers) = init.get::<_, Option<Object<'js>>>("headers")? {
         out.headers = headers
            .props::<String, String>()
            .collect::<rquickjs::Result<_>>()?;
      }
      out.set_body(ctx, init.get("body")?)?;
      Ok(out)
   }

   fn set_body<'js>(&mut self, ctx: &Ctx<'js>, body: Value<'js>) -> rquickjs::Result<()> {
      if body.is_undefined() || body.is_null() {
         return Ok(());
      }
      if let Some(text) = body.as_string() {
         self.body = Some(text.to_string()?.into_bytes());
         return Ok(());
      }
      if !self
         .headers
         .iter()
         .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
      {
         self
            .headers
            .push(("Content-Type".to_owned(), "application/json".to_owned()));
      }
      self.body = ctx
         .json_stringify(body)?
         .map(|json| json.to_string())
         .transpose()?
         .map(String::into_bytes);
      Ok(())
   }
}

/// Sends the request on its own thread, so neither the gateway nor the UI
/// waits on the network, and returns a promise that settles when it answers.
pub fn start_fetch<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   permissions: Arc<Permissions>,
   url: String,
   init: Option<Object<'js>>,
) -> rquickjs::Result<rquickjs::Promise<'js>> {
   let hosts = init
      .as_ref()
      .map(|options| options.get::<_, Option<Vec<String>>>("redirectHosts"))
      .transpose()?
      .flatten();
   let Init {
      method,
      headers,
      body,
   } = Init::read(ctx, init)?;
   let request = fetch::Request {
      url,
      method,
      headers,
      body,
      follow_redirects: false,
   };
   in_background(ctx, plugin, move || {
      Settlement::Fetch(fetch::send_plugin(request, &permissions, hosts.as_deref()))
   })
}

#[cfg(all(windows, target_arch = "x86_64"))]
mod binary {
   mod strict;
   use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

   use rquickjs::{CatchResultExt, Ctx, Function, Object, TypedArray, Value};

   use crate::{
      fetch,
      js::{background::{Settlement, in_background_guarded}, foreground_read::rejected, granted},
      permissions::{Permission, Permissions},
   };

   const UNAVAILABLE: &str = "The plugin's binary HTTP grant is no longer active";
   const INVALID_URL: &str = "Expected an HTTPS URL without credentials or a fragment";
   const INVALID_LIMIT: &str = "Expected maxBytes from 1 through 16777216";
   const DOWNLOAD_FAILED: &str = "The bounded HTTPS download failed";
   const BUSY: &str = "Too many binary HTTP requests are in progress";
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

   pub struct BinaryFetch {
      owner: String,
      grant: Arc<Permissions>,
      result: Result<(i32, Vec<u8>), &'static str>,
   }

   fn is_live(ctx: &Ctx<'_>, owner: &str, grant: &Arc<Permissions>) -> bool {
      grant.allows(Permission::Http)
         && granted(ctx, owner).is_some_and(|active| Arc::ptr_eq(&active, grant))
   }

   impl BinaryFetch {
      pub(in crate::js) fn project<'js>(self, ctx: &Ctx<'js>) -> rquickjs::Result<Result<Value<'js>, String>> {
         if !is_live(ctx, &self.owner, &self.grant) {
            return Ok(Err(UNAVAILABLE.to_owned()));
         }
         match self.result {
            Ok((status, bytes)) => binary_response(ctx, status, bytes).map(Ok),
            Err(message) => Ok(Err(message.to_owned())),
         }
      }
   }

   fn binary_response<'js>(ctx: &Ctx<'js>, status: i32, bytes: Vec<u8>) -> rquickjs::Result<Value<'js>> {
      let response = Object::new(ctx.clone())?;
      response.set("status", status)?;
      response.set("body", TypedArray::<u8>::new(ctx.clone(), bytes)?)?;
      Ok(response.into_value())
   }

   fn max_bytes<'js>(ctx: &Ctx<'js>, options: &Value<'js>) -> Option<usize> {
      let value = options.as_object()?.get::<_, Value<'js>>("maxBytes").catch(ctx).ok()?;
      let max_bytes = usize::try_from(value.as_int()?).ok()?;
      (1..=fetch::MAX_PLUGIN_BYTES).contains(&max_bytes).then_some(max_bytes)
   }

   pub fn add<'js>(
      ctx: &Ctx<'js>, owner: &str, api: &Object<'js>, permissions: &Arc<Permissions>,
   ) -> rquickjs::Result<()> {
      if !permissions.allows(Permission::Http) {
         return Ok(());
      }
      strict::add(ctx, owner, api, permissions)?;
      let owner = owner.to_owned();
      let grant = Arc::clone(permissions);
      api.set("fetchBytes", Function::new(ctx.clone(), move |ctx: Ctx<'js>, url: String, options: Value<'js>| {
         if !is_live(&ctx, &owner, &grant) {
            return rejected(&ctx, UNAVAILABLE);
         }
         if !fetch::binary_url(&url) || !grant.fetch(&url) {
            return rejected(&ctx, INVALID_URL);
         }
         let Some(max_bytes) = max_bytes(&ctx, &options) else { return rejected(&ctx, INVALID_LIMIT) };
         let Some(pending) = Pending::acquire() else { return rejected(&ctx, BUSY) };
         let worker_owner = owner.clone();
         let grant = Arc::clone(&grant);
         in_background_guarded(&ctx, &owner, pending, move || {
            let result = fetch::binary_get(&url, max_bytes, |target| {
               grant.fetch(target) && crate::engine().is_some_and(|engine| {
                  engine.with(|ctx| is_live(&ctx, &worker_owner, &grant))
               })
            }).ok()
               .filter(|response| (200..=599).contains(&response.status))
               .map(|response| (response.status, response.body))
               .ok_or(DOWNLOAD_FAILED);
            Settlement::BinaryFetch(BinaryFetch { owner: worker_owner, grant, result })
         })
      })?)
   }

   #[cfg(test)]
   mod tests {
      use crate::js::{Engine, Registry};
      use phoenix_sigs::registry::GatewayRegistry;
      use super::*;

      #[test]
      fn options_require_a_positive_integer_at_most_the_zip_preview_limit() {
         Engine::new(&GatewayRegistry::default()).unwrap().with(|ctx| {
            for (expression, expected) in [
               ("({maxBytes: 1})", Some(1)),
               ("({maxBytes: 8 * 1024 * 1024})", Some(8 << 20)),
               ("({maxBytes: 16 * 1024 * 1024})", Some(16 << 20)),
               ("({maxBytes: 16 * 1024 * 1024 + 1})", None),
               ("({maxBytes: '1'})", None),
               ("({maxBytes: 0})", None),
               ("({maxBytes: 1.1})", None),
               ("({maxBytes: Infinity})", None),
               ("({get maxBytes() { throw new Error('test'); }})", None),
               ("null", None),
            ] {
               assert_eq!(max_bytes(&ctx, &ctx.eval(expression).unwrap()), expected, "{expression}");
            }
         });
      }

      #[test]
      fn binds_only_for_http_and_projects_bytes_only_for_the_exact_live_grant() {
         Engine::new(&GatewayRegistry::default()).unwrap().with(|ctx| {
            let api = Object::new(ctx.clone()).unwrap();
            let denied = Arc::new("// @permissions messages\n".parse::<Permissions>().unwrap());
            add(&ctx, "fixture", &api, &denied).unwrap();
            assert!(!api.contains_key("fetchBytes").unwrap());
            let grant = || Arc::new("// @permissions http\n".parse::<Permissions>().unwrap());
            let live = grant();
            add(&ctx, "fixture", &api, &live).unwrap();
            assert!(api.contains_key("fetchBytes").unwrap());

            let settlement = || BinaryFetch {
               owner: "fixture".to_owned(), grant: Arc::clone(&live),
               result: Ok((206, vec![0, 0xFF, 0x80, 65])),
            };
            assert_eq!(settlement().project(&ctx).unwrap().unwrap_err(), UNAVAILABLE);
            let registry = ctx.userdata::<Registry<'_>>().unwrap();
            registry.granted.borrow_mut().insert("fixture".to_owned(), Arc::clone(&live));
            let result = settlement().project(&ctx).unwrap().unwrap().into_object().unwrap();
            let inspect = ctx.eval::<Function<'_>, _>("body => body instanceof Uint8Array && Array.from(body).join(',')").unwrap();
            let bytes = result.get::<_, Value<'_>>("body").unwrap();
            assert_eq!(inspect.call::<_, String>((bytes,)).unwrap(), "0,255,128,65");
            assert_eq!(result.get::<_, i32>("status").unwrap(), 206);
            assert!(result.get::<_, Value<'_>>("headers").unwrap().is_undefined());
            registry.granted.borrow_mut().insert("fixture".to_owned(), grant());
            assert_eq!(settlement().project(&ctx).unwrap().unwrap_err(), UNAVAILABLE);
         });
      }
   }
}

#[cfg(all(windows, target_arch = "x86_64"))]
pub(super) use binary::{BinaryFetch, add as add_binary_fetch};

fn send<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   permissions: &Permissions,
   path: String,
   init: Init,
) -> rquickjs::Result<rquickjs::Promise<'js>> {
   allow(ctx, permissions, &init.method, &path)?;
   in_background(ctx, plugin, move || {
      Settlement::Discord(discord::send(
         &init.method,
         &path,
         init.headers,
         init.body.unwrap_or_default(),
      ))
   })
}

fn allow(
   ctx: &Ctx<'_>,
   permissions: &Permissions,
   method: &str,
   path: &str,
) -> rquickjs::Result<()> {
   let needs = if method == "GET" {
      Permission::DiscordRead
   } else {
      Permission::DiscordWrite
   };
   if permissions.allows(needs) {
      return Ok(());
   }
   Err(Exception::throw_message(
      ctx,
      &format!("{method} {path}: add {needs} to the plugin's // @permissions line"),
   ))
}

/// Whether a `phoenix.discord.voice` call is still running.
static BUSY: AtomicBool = AtomicBool::new(false);

/// `phoenix.discord.voice(action, channel)`, Discord's own mute, deafen,
/// leave and join.
fn voice<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   permissions: &Arc<Permissions>,
) -> rquickjs::Result<Function<'js>> {
   let granted = Arc::clone(permissions);
   let owner = plugin.to_owned();
   Function::new(ctx.clone(), move |ctx: Ctx<'js>, action: String, channel: Opt<String>| {
      allow(&ctx, &granted, "POST", "voice")?;
      let action = match (action.as_str(), channel.0) {
         ("toggleMute", None) => crate::VoiceAction::ToggleMute,
         ("toggleDeafen", None) => crate::VoiceAction::ToggleDeafen,
         ("leave", None) => crate::VoiceAction::Leave,
         ("join", Some(channel)) => match voice_channel(&channel) {
            Some(channel) => crate::VoiceAction::Join(channel),
            None => return Err(Exception::throw_type(&ctx, "voice join takes a channel ID")),
         },
         _ => {
            return Err(Exception::throw_type(
               &ctx,
               "voice takes toggleMute, toggleDeafen, leave, or join with a channel ID",
            ));
         },
      };
      // One call at a time, so a burst never holds a thread per call.
      if BUSY.swap(true, Ordering::Acquire) {
         return Err(Exception::throw_message(
            &ctx,
            "voice: the last call is still running",
         ));
      }
      in_background(&ctx, &owner, move || {
         let done = crate::platform()
            .ok_or(discord::DiscordError::NotStarted)
            .and_then(|platform| platform.voice(action));
         BUSY.store(false, Ordering::Release);
         Settlement::Unit(done)
      })
      .inspect_err(|_| BUSY.store(false, Ordering::Release))
   })
}

fn voice_channel(id: &str) -> Option<std::num::NonZeroU64> {
   if id.is_empty() || id.len() > 20 || !id.bytes().all(|b| b.is_ascii_digit()) {
      return None;
   }
   id.parse().ok()
}

/// `phoenix.discord`, Discord's API on the app's own client and session.
///
/// It has `request(path, init)`, `get` and `delete(path, init)`, `post`, `put`
/// and `patch(path, body, init)`, and `onRequest(filter, handler)`.
pub fn discord_object<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   permissions: &Arc<Permissions>,
) -> rquickjs::Result<Object<'js>> {
   let object = Object::new(ctx.clone())?;
   add_discord_hooks(ctx, plugin, &object, permissions)?;
   #[cfg(all(windows, target_arch = "x86_64"))]
   {
      super::favorite_gifs::add(ctx, plugin, &object, permissions)?;
      super::foreground_read::add(ctx, plugin, &object, permissions)?;
      super::friend_invites::add(ctx, plugin, &object, permissions)?;
      super::spotify_activity::add(ctx, plugin, &object, permissions)?;
      super::guild_emoji::add(ctx, plugin, &object, permissions)?;
      super::guild_sticker::add(ctx, plugin, &object, permissions)?;
      super::profile_images::add(ctx, plugin, &object, permissions)?;
      super::guild_notifications::add(ctx, plugin, &object, permissions)?;
   }
   let granted = Arc::clone(permissions);
   let owner = plugin.to_owned();
   object.set(
      "authorize",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         allow(&ctx, &granted, "POST", "/oauth2/authorize")?;
         let client_id = options.get::<_, Option<String>>("clientId")?;
         let redirect_uri = options.get::<_, Option<String>>("redirectUri")?;
         let (Some(client_id), Some(redirect_uri)) = (client_id, redirect_uri) else {
            return Err(Exception::throw_type(
               &ctx,
               "authorize needs clientId and redirectUri",
            ));
         };
         let request = discord::Authorization {
            client_id,
            redirect_uri,
            scopes: options
               .get::<_, Option<Vec<String>>>("scopes")?
               .unwrap_or_else(|| vec!["identify".to_owned()]),
            response_type: options
               .get::<_, Option<String>>("responseType")?
               .unwrap_or_else(|| "code".to_owned()),
         };
         in_background(&ctx, &owner, move || {
            Settlement::Text(discord::authorize(&request))
         })
      })?,
   )?;
   object.set("voice", voice(ctx, plugin, permissions)?)?;
   let granted = Arc::clone(permissions);
   let owner = plugin.to_owned();
   object.set(
      "me",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
         allow(&ctx, &granted, "GET", "/users/@me")?;
         let files = state().files_dir();
         in_background(&ctx, &owner, move || {
            Settlement::Json(store::database(&files).and_then(|db| store::meta(&db, "me")))
         })
      })?,
   )?;
   let granted = Arc::clone(permissions);
   object.set(
      "foregroundUser",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> rquickjs::Result<Value<'js>> {
         allow(&ctx, &granted, "GET", "/users/@me")?;
         match crate::account::foreground_user() {
            Some(id) => Ok(rquickjs::String::from_str(ctx, &id.to_string())?.into_value()),
            None => Ok(Value::new_null(ctx)),
         }
      })?,
   )?;
   let granted = Arc::clone(permissions);
   let owner = plugin.to_owned();
   object.set(
      "request",
      Function::new(
         ctx.clone(),
         move |ctx: Ctx<'js>, path: String, init: Opt<Object<'js>>| {
            send(&ctx, &owner, &granted, path, Init::read(&ctx, init.0)?)
         },
      )?,
   )?;
   for verb in ["GET", "DELETE"] {
      let granted = Arc::clone(permissions);
      let owner = plugin.to_owned();
      object.set(
         verb.to_ascii_lowercase(),
         Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, path: String, init: Opt<Object<'js>>| {
               let mut init = Init::read(&ctx, init.0)?;
               verb.clone_into(&mut init.method);
               send(&ctx, &owner, &granted, path, init)
            },
         )?,
      )?;
   }
   for verb in ["POST", "PUT", "PATCH"] {
      let granted = Arc::clone(permissions);
      let owner = plugin.to_owned();
      object.set(
         verb.to_ascii_lowercase(),
         Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, path: String, body: Opt<Value<'js>>, init: Opt<Object<'js>>| {
               let mut init = Init::read(&ctx, init.0)?;
               verb.clone_into(&mut init.method);
               if let Some(body) = body.0 {
                  init.set_body(&ctx, body)?;
               }
               send(&ctx, &owner, &granted, path, init)
            },
         )?,
      )?;
   }
   Ok(object)
}

#[cfg(test)]
mod tests {
   use phoenix_sigs::registry::GatewayRegistry;

   use super::*;
   use crate::js::Engine;

   #[test]
   fn foreground_user_needs_discord_read_and_is_null_without_a_session() {
      Engine::new(&GatewayRegistry::default()).unwrap().with(|ctx| {
         let read = Arc::new("// @permissions discord-read".parse::<Permissions>().unwrap());
         let readable = discord_object(&ctx, "test-reader", &read).unwrap();
         let foreground: Function<'_> = readable.get("foregroundUser").unwrap();
         assert!(foreground.call::<_, Value<'_>>(()).unwrap().is_null());

         let denied = Arc::new(Permissions::Declared(Default::default()));
         let restricted = discord_object(&ctx, "test-restricted", &denied).unwrap();
         let foreground: Function<'_> = restricted.get("foregroundUser").unwrap();
         assert!(matches!(foreground.call::<_, Value<'_>>(()), Err(rquickjs::Error::Exception)));
      });
   }

   #[test]
   fn voice_join_takes_only_a_channel_snowflake() {
      assert_eq!(super::voice_channel("1234567890123456789").map(|id| id.get()), Some(1_234_567_890_123_456_789));
      for id in ["", "0", "-1", "12 34", "1e5", "123456789012345678901", "18446744073709551616"] {
         assert_eq!(super::voice_channel(id), None, "{id}");
      }
   }
}
