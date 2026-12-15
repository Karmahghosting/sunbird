//! Reads Discord's API through the selected account's exact transport scope.

use std::sync::{Arc, LazyLock};

use regress::{Flags, Regex};
use rquickjs::{CatchResultExt, Ctx, Exception, Function, Object, Promise, Value};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use crate::{
   discord::{self, ForegroundSession},
   fetch::Response,
   js::{
      background::{Settlement, in_background},
      granted,
      http::response_object,
   },
   permissions::{Permission, Permissions},
};

const SESSION_CHANGED: &str = "The active account, session or plugin changed during the Discord read";
const INVALID_ROUTE: &str = "Expected an unprotected relative Discord API route";
const READ_FAILED: &str = "Discord could not read this route with the selected account";
const INVALID_RESPONSE: &str = "Discord returned an invalid response for the requested account";
const MAX_ROUTE_BYTES: usize = 2_048;
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const INVALID_REACTION: &str = "Expected a message reaction with canonical IDs and an emoji";
const INVALID_REACTION_USERS: &str = "Discord returned an invalid reaction user list";
const REACTION_USER_LIMIT: usize = 5;
const MAX_REACTION_RESPONSE_BYTES: usize = 32 * 1024;

static UNICODE_EMOJI: LazyLock<Option<Regex>> = LazyLock::new(|| {
   Regex::with_flags(
      r"^(?=.*[\p{Extended_Pictographic}\p{Regional_Indicator}\u20E3])[\p{Extended_Pictographic}\p{Regional_Indicator}\p{Emoji_Modifier}\u200D\u20E3\uFE0E\uFE0F#*0-9\u{E0020}-\u{E007F}]+(?![\s\S])",
      Flags { unicode: true, ..Flags::default() },
   ).ok()
});

pub(super) struct Scope {
   owner:   String,
   grant:   Arc<Permissions>,
   session: ForegroundSession,
}

impl Scope {
   pub(super) fn capture(
      ctx: &Ctx<'_>,
      owner: &str,
      grant: &Arc<Permissions>,
      expected: &str,
      detached: &'static str,
   ) -> Result<Self, &'static str> {
      if !owns(ctx, owner, grant) {
         return Err(detached);
      }
      let account = account_id(expected).ok_or("Expected a decimal Discord account ID")?;
      let session = current_session(account).ok_or("No verified session for this foreground account")?;
      Ok(Self { owner: owner.to_owned(), grant: Arc::clone(grant), session })
   }

   pub(super) fn is_current(&self, ctx: &Ctx<'_>) -> bool {
      owns(ctx, &self.owner, &self.grant)
         && current_session(self.session.selection.account).as_ref() == Some(&self.session)
   }

   pub(super) const fn session(&self) -> &ForegroundSession {
      &self.session
   }

   pub(super) fn run<T>(&self, read: impl FnOnce(&ForegroundSession) -> T) -> Option<T> {
      while_current(
         || crate::engine().is_some_and(|engine| engine.with(|ctx| self.is_current(&ctx))),
         || read(&self.session),
      )
   }
}

fn current_session(account: u64) -> Option<ForegroundSession> {
   crate::platform()?.discord_foreground_session(account)
      .filter(|session| session.selection.account == account)
}

fn owns(ctx: &Ctx<'_>, owner: &str, grant: &Arc<Permissions>) -> bool {
   grant.allows(Permission::DiscordRead)
      && granted(ctx, owner).is_some_and(|current| Arc::ptr_eq(&current, grant))
}

pub(super) fn account_id(input: &str) -> Option<u64> {
   let account = input.parse::<u64>().ok()?;
   (account != 0 && account.to_string() == input).then_some(account)
}

pub(super) fn while_current<T>(live: impl Fn() -> bool, read: impl FnOnce() -> T) -> Option<T> {
   if !live() {
      return None;
   }
   let result = read();
   live().then_some(result)
}

pub(super) fn rejected<'js>(ctx: &Ctx<'js>, message: &str) -> rquickjs::Result<Promise<'js>> {
   let (promise, _, reject) = ctx.promise()?;
   reject.call::<_, ()>((Exception::from_message(ctx.clone(), message)?,))?;
   Ok(promise)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ResponseOwner {
   Session,
   User,
   Member(u64),
}

fn route_owner(path: &str) -> Option<ResponseOwner> {
   if path.len() > MAX_ROUTE_BYTES
      || !path.bytes().all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'#' | b'\\'))
   {
      return None;
   }
   let (route, query) = path.split_once('?').unwrap_or((path, ""));
   let route = route.to_ascii_lowercase();
   let segments: Vec<_> = route.strip_prefix('/')?.split('/').collect();
   if segments.iter().any(|segment| {
      matches!(*segment, "" | "." | "..")
         || !segment.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'~' | b':' | b'@')
         })
   }) {
      return None;
   }
   // Percent escapes are allowed in query values, never in the route.
   if query.bytes().enumerate().any(|(index, byte)| {
      byte == b'%' && !query.as_bytes()
         .get(index + 1..index + 3)
         .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit))
   }) {
      return None;
   }
   let with_separator = format!("{route}/");
   if discord::private(&with_separator) || with_separator.starts_with("/users/@me/connections/") {
      return None;
   }
   match segments.as_slice() {
      ["users", "@me"] => Some(ResponseOwner::User),
      ["users", "@me", "guilds", guild, "member"] => Some(ResponseOwner::Member(account_id(guild)?)),
      _ => Some(ResponseOwner::Session),
   }
}

fn contains_secret(value: &Json) -> bool {
   const PRIVATE_KEYS: &[&str] = &[
      "authorization",
      "token",
      "access_token",
      "accessToken",
      "refresh_token",
      "refreshToken",
      "password",
      "client_secret",
      "clientSecret",
      "mfa_secret",
      "mfaSecret",
   ];
   match value {
      Json::Object(map) => map.iter().any(|(key, value)| {
         PRIVATE_KEYS.iter().any(|secret| key.eq_ignore_ascii_case(secret)) || contains_secret(value)
      }),
      Json::Array(values) => values.iter().any(contains_secret),
      _ => false,
   }
}

fn response_owner(owner: ResponseOwner, payload: &Json, account: u64) -> bool {
   let account = account.to_string();
   match owner {
      ResponseOwner::Session => true,
      ResponseOwner::User => payload.get("id").and_then(Json::as_str) == Some(account.as_str()),
      ResponseOwner::Member(guild) => {
         let guild = guild.to_string();
         payload.get("user").and_then(|user| user.get("id")).and_then(Json::as_str)
            == Some(account.as_str())
            && payload.get("guild_id").is_none_or(|value| value.as_str() == Some(guild.as_str()))
      },
   }
}

fn project_response(
   owner: ResponseOwner, account: u64, response: Response,
) -> Result<Response, &'static str> {
   let Response { status, body, .. } = response;
   if !(200..=599).contains(&status) || body.len() > MAX_RESPONSE_BYTES {
      return Err(INVALID_RESPONSE);
   }
   let ok = status < 300;
   let payload = if body.is_empty() {
      None
   } else {
      match serde_json::from_slice::<Json>(&body) {
         Ok(payload) => Some(payload),
         Err(_) if !ok => None,
         Err(_) => return Err(INVALID_RESPONSE),
      }
   };
   if ok && owner != ResponseOwner::Session
      && !payload.as_ref().is_some_and(|value| response_owner(owner, value, account))
   {
      return Err(INVALID_RESPONSE);
   }
   let body = if let Some(payload) = payload {
      if contains_secret(&payload) {
         return Err(INVALID_RESPONSE);
      }
      // Only expose the checked JSON. A duplicate object key could otherwise
      // conceal an unverified value in the original bytes.
      serde_json::to_vec(&payload).map_err(|_| INVALID_RESPONSE)?
   } else {
      Vec::new()
   };
   if body.len() > MAX_RESPONSE_BYTES {
      return Err(INVALID_RESPONSE);
   }
   Ok(Response { status, headers: Vec::new(), body })
}

fn reaction_path(channel: &str, message: &str, id: Option<&str>, name: &str, kind: i32) -> Option<String> {
   const HEX: &[u8; 16] = b"0123456789ABCDEF";
   account_id(channel)?;
   account_id(message)?;
   if !matches!(kind, 0 | 1) || name.len() > 256 || name.encode_utf16().count() > 64 {
      return None;
   }
   if let Some(id) = id {
      account_id(id)?;
      if !(2..=32).contains(&name.len()) || !name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_') {
         return None;
      }
   } else if UNICODE_EMOJI.as_ref()?.find(name).is_none() {
      return None;
   }
   // Only this typed endpoint accepts an encoded path segment. The generic
   // foreground path guard continues to reject all percent-encoded segments.
   let emoji = id.map_or_else(|| name.to_owned(), |id| format!("{name}:{id}"));
   let mut segment = String::new();
   for byte in emoji.bytes() {
      if byte.is_ascii_alphanumeric() || byte == b'_' {
         segment.push(char::from(byte));
      } else {
         segment.push('%');
         segment.push(char::from(HEX[usize::from(byte >> 4)]));
         segment.push(char::from(HEX[usize::from(byte & 0x0F)]));
      }
   }
   Some(format!("/channels/{channel}/messages/{message}/reactions/{segment}?limit={REACTION_USER_LIMIT}&type={kind}"))
}

fn reacting_users_query<'js>(query: &Object<'js>) -> rquickjs::Result<Option<(String, String)>> {
   let account = query.get::<_, String>("accountId")?;
   let channel = query.get::<_, String>("channelId")?;
   let message = query.get::<_, String>("messageId")?;
   let kind = query.get::<_, Value<'js>>("type")?;
   let Some(kind @ (0 | 1)) = kind.as_int() else { return Ok(None) };
   let emoji = query.get::<_, Object<'js>>("emoji")?;
   let name = emoji.get::<_, String>("name")?;
   let id = emoji.get::<_, Value<'js>>("id")?;
   let id = if id.is_null() {
      None
   } else if let Some(id) = id.as_string() {
      Some(id.to_string()?)
   } else {
      return Ok(None);
   };
   Ok(reaction_path(&channel, &message, id.as_deref(), &name, kind).map(|path| (account, path)))
}

#[derive(Deserialize, Serialize)]
struct ReactionUser {
   id: String,
   username: String,
   global_name: Option<String>,
   avatar: Option<String>,
   discriminator: String,
}

impl ReactionUser {
   fn is_valid(&self) -> bool {
      let valid_name = |name: &str| !name.is_empty() && name.len() <= 128 && !name.chars().any(char::is_control);
      account_id(&self.id).is_some()
         && valid_name(&self.username)
         && self.global_name.as_deref().is_none_or(valid_name)
         && self.avatar.as_deref().is_none_or(|avatar| {
            let hash = avatar.strip_prefix("a_").unwrap_or(avatar);
            hash.len() == 32 && hash.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
         })
         && (self.discriminator == "0" || (self.discriminator.len() == 4
            && self.discriminator.bytes().all(|byte| byte.is_ascii_digit())))
   }
}

fn project_reaction_users(response: Response) -> Result<Vec<u8>, &'static str> {
   let Response { status, body, .. } = response;
   if !(200..300).contains(&status) || body.len() > MAX_REACTION_RESPONSE_BYTES {
      return Err(INVALID_REACTION_USERS);
   }
   let users: Vec<ReactionUser> = serde_json::from_slice(&body).map_err(|_| INVALID_REACTION_USERS)?;
   if users.len() > REACTION_USER_LIMIT || users.iter().any(|user| !user.is_valid()) {
      return Err(INVALID_REACTION_USERS);
   }
   serde_json::to_vec(&users).map_err(|_| INVALID_REACTION_USERS)
}

enum ReadOutput {
   Response(Response),
   ReactionUsers(Vec<u8>),
}

pub struct ForegroundRead {
   scope:  Scope,
   result: Option<Result<ReadOutput, &'static str>>,
}

impl ForegroundRead {
   pub(super) fn project<'js>(self, ctx: &Ctx<'js>) -> rquickjs::Result<Result<Value<'js>, String>> {
      let live = || self.scope.is_current(ctx);
      if !live() {
         return Ok(Err(SESSION_CHANGED.to_owned()));
      }
      match self.result {
         Some(Ok(output)) => while_current(live, || match output {
            ReadOutput::Response(response) => response_object(ctx, &response).map(Object::into_value),
            ReadOutput::ReactionUsers(json) => ctx.json_parse(json),
         }).map_or_else(|| Ok(Err(SESSION_CHANGED.to_owned())), |result| result.map(Ok)),
         Some(Err(error)) => Ok(Err(error.to_owned())),
         None => Ok(Err(SESSION_CHANGED.to_owned())),
      }
   }
}

fn start_read<'js>(
   ctx: &Ctx<'js>, owner: &str, grant: &Arc<Permissions>, account: &str, path: String,
   project: impl FnOnce(u64, Response) -> Result<ReadOutput, &'static str> + Send + 'static,
) -> rquickjs::Result<Promise<'js>> {
   let scope = match Scope::capture(ctx, owner, grant, account, SESSION_CHANGED) {
      Ok(scope) => scope,
      Err(error) => return rejected(ctx, error),
   };
   in_background(ctx, owner, move || {
      let result = scope.run(|session| {
         let platform = crate::platform().ok_or(READ_FAILED)?;
         let response = platform.discord_read_for_session(session, &path).map_err(|_| READ_FAILED)?;
         project(session.selection.account, response)
      });
      Settlement::ForegroundRead(ForegroundRead { scope, result })
   })
}

pub(super) fn add<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   api: &Object<'js>,
   permissions: &Arc<Permissions>,
) -> rquickjs::Result<()> {
   if !permissions.allows(Permission::DiscordRead) {
      return Ok(());
   }
   api.set(
      "canReadForForeground",
      Function::new(ctx.clone(), |path: String| route_owner(&path).is_some())?,
   )?;
   let owner = plugin.to_owned();
   let grant = Arc::clone(permissions);
   api.set(
      "getForForeground",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, expected: String, path: String| {
         let Some(target) = route_owner(&path) else {
            return rejected(&ctx, INVALID_ROUTE);
         };
         start_read(&ctx, &owner, &grant, &expected, path, move |account, response| {
            project_response(target, account, response).map(ReadOutput::Response)
         })
      })?,
   )?;
   let owner = plugin.to_owned();
   let grant = Arc::clone(permissions);
   api.set(
      "reactingUsers",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, query: Value<'js>| {
         let Some((account, path)) = query.as_object()
            .and_then(|query| reacting_users_query(query).catch(&ctx).ok().flatten())
         else {
            return rejected(&ctx, INVALID_REACTION);
         };
         start_read(&ctx, &owner, &grant, &account, path, |_, response| {
            project_reaction_users(response).map(ReadOutput::ReactionUsers)
         })
      })?,
   )
}

#[cfg(test)]
mod tests {
   use std::cell::Cell;

   use rquickjs::{Context, Runtime};
   use serde_json::json;

   use super::*;

   fn response(status: i32, body: &[u8]) -> Response {
      Response {
         status,
         headers: vec![("x-fixture".to_owned(), "not projected".to_owned())],
         body: body.to_vec(),
      }
   }

   #[test]
   fn expected_account_uses_exact_snowflake_strings() {
      assert_eq!(account_id("9007199254740997"), Some(9_007_199_254_740_997));
      for input in ["", "0", "042", "+42", "42 ", "18446744073709551616"] {
         assert_eq!(account_id(input), None);
      }
   }

   #[test]
   fn a_stale_stamp_never_dispatches_and_a_changed_stamp_discards_success() {
      assert_eq!(
         while_current(|| false, || panic!("stale request reached the provider")),
         None::<Vec<u64>>
      );
      let stamp = Cell::new(1);
      let result = while_current(
         || stamp.get() == 1,
         || {
            stamp.set(2);
            vec![42]
         },
      );
      assert_eq!(result, None);
      assert_eq!(while_current(|| true, Vec::<u32>::new), Some(Vec::new()));
   }

   #[test]
   fn limits_the_route_to_an_unprotected_path_under_the_discord_api() {
      for (route, owner) in [
         ("/users/@me", ResponseOwner::User),
         ("/users/@me/guilds/123/member", ResponseOwner::Member(123)),
         ("/channels/456/messages?limit=100&before=999", ResponseOwner::Session),
         ("/guilds/123/messages/search?content=hi%20there", ResponseOwner::Session),
         ("/streams/guild:123:456:789/preview", ResponseOwner::Session),
         ("/invites/Some_Code?with_counts=true", ResponseOwner::Session),
      ] {
         assert_eq!(route_owner(route), Some(owner), "{route}");
      }
      for route in [
         "", "/", "users/@me", "https://example.invalid/users/@me", "//example.invalid/users",
         "/guilds/123/../@me", "/guilds/%2E%2e/@me", "/guilds\\123", "/channels/123#x",
         "/channels/123\n", "/channels/123?q=%x", "/channels/123?q=%0", "/channels /123",
         "/auth", "/Auth/sessions", "/oauth2/authorize", "/mfa", "/users/@me/connections",
         "/Users/@me/connections/spotify", "/users/@me/email/check", "/users/@me/phone",
         "/users/@me/guilds/0001/member",
      ] {
         assert_eq!(route_owner(route), None, "{route:?}");
      }
      assert_eq!(route_owner(&format!("/{}", "x".repeat(MAX_ROUTE_BYTES))), None);
   }

   #[test]
   fn encodes_only_validated_reaction_emoji_for_the_fixed_route() {
      for (id, name, kind, expected) in [
         (None, "👍", 0, "%F0%9F%91%8D?limit=5&type=0"),
         (None, "🇫🇷", 0, "%F0%9F%87%AB%F0%9F%87%B7?limit=5&type=0"),
         (None, "#️⃣", 1, "%23%EF%B8%8F%E2%83%A3?limit=5&type=1"),
         (None, "👩🏿‍💻", 1, "%F0%9F%91%A9%F0%9F%8F%BF%E2%80%8D%F0%9F%92%BB?limit=5&type=1"),
         (Some("9007199254740997"), "wave_hi", 1, "wave_hi%3A9007199254740997?limit=5&type=1"),
      ] {
         let path = reaction_path("123", "456", id, name, kind).unwrap();
         assert_eq!(path, format!("/channels/123/messages/456/reactions/{expected}"));
         assert_eq!(route_owner(&path), None, "generic read unexpectedly allowed {path}");
      }
      for (channel, message, id, name, kind) in [
         ("0123", "456", None, "👍", 0),
         ("123", "1/456", None, "👍", 0),
         ("123", "456", None, "👍", 2),
         ("123", "456", None, "👍/../users", 0),
         ("123", "456", None, "%F0%9F%91%8D", 0),
         ("123", "456", None, "👍\n", 0),
         ("123", "456", None, "4", 1),
         ("123", "456", Some("0"), "wave_hi", 1),
         ("123", "456", Some("7"), "wave_hi%3A7", 1),
         ("123", "456", Some("7"), "wave-hi", 1),
      ] {
         assert_eq!(reaction_path(channel, message, id, name, kind), None, "{name}");
      }
      assert!(reaction_path("123", "456", None, &"👍".repeat(32), 0).is_some());
      assert!(reaction_path("123", "456", None, &"👍".repeat(33), 0).is_none());
   }

   #[test]
   fn projects_only_the_required_public_fields_from_a_small_success_array() {
      let payload = json!([{
         "id": "9007199254740997",
         "username": "demo",
         "global_name": "Démo",
         "avatar": "a_0123456789abcdef0123456789abcdef",
         "discriminator": "0",
         "email": "private@example.invalid",
         "copied_other_fields": {"access_token": "fixture"}
      }, {
         "id": "9007199254740998",
         "username": "example",
         "avatar": null,
         "discriminator": "1234"
      }]);
      let output = project_reaction_users(response(200, &serde_json::to_vec(&payload).unwrap())).unwrap();
      assert_eq!(serde_json::from_slice::<Json>(&output).unwrap(), json!([{
         "id": "9007199254740997",
         "username": "demo",
         "global_name": "Démo",
         "avatar": "a_0123456789abcdef0123456789abcdef",
         "discriminator": "0"
      }, {
         "id": "9007199254740998",
         "username": "example",
         "global_name": null,
         "avatar": null,
         "discriminator": "1234"
      }]));
      assert_eq!(project_reaction_users(response(200, b"[]")).unwrap(), b"[]");
      for (status, body) in [
         (403, b"[]" as &[u8]),
         (200, br#"{"users":[]}"#),
         (200, br#"[{"id":123,"username":"demo","avatar":null,"discriminator":"0"}]"#),
         (200, br#"[{"id":"123","username":"demo","avatar":"https://example.invalid","discriminator":"0"}]"#),
         (200, br#"[{"id":"123","username":"demo","avatar":null,"discriminator":"test"}]"#),
      ] {
         assert_eq!(project_reaction_users(response(status, body)), Err(INVALID_REACTION_USERS));
      }
      let over_limit = Json::Array(vec![payload[0].clone(); REACTION_USER_LIMIT + 1]);
      assert_eq!(
         project_reaction_users(response(200, &serde_json::to_vec(&over_limit).unwrap())),
         Err(INVALID_REACTION_USERS)
      );
      let oversized = vec![b' '; MAX_REACTION_RESPONSE_BYTES + 1];
      assert_eq!(project_reaction_users(response(200, &oversized)), Err(INVALID_REACTION_USERS));
   }

   #[test]
   fn verifies_only_the_owner_implied_by_the_route() {
      let me = response(200, br#"{"id":"42","global_name":"Example"}"#);
      let projected = project_response(ResponseOwner::User, 42, me).unwrap();
      assert_eq!(serde_json::from_slice::<Json>(&projected.body).unwrap(), json!({"id":"42", "global_name":"Example"}));
      assert!(projected.headers.is_empty());
      for body in [&br#"{"id":"43"}"#[..], &br#"{"id":42}"#[..], &[][..]] {
         assert!(project_response(ResponseOwner::User, 42, response(200, body)).is_err());
      }
      for (body, allowed) in [
         (&br#"{"user":{"id":"42"},"guild_id":"123"}"#[..], true),
         (&br#"{"user":{"id":"42"},"roles":[]}"#[..], true),
         (&br#"{"user":{"id":"43"},"guild_id":"123"}"#[..], false),
         (&br#"{"user":{"id":"42"},"guild_id":"124"}"#[..], false),
      ] {
         assert_eq!(project_response(ResponseOwner::Member(123), 42, response(200, body)).is_ok(), allowed);
      }
      assert!(project_response(ResponseOwner::Session, 42, response(200, br#"{"id":"456"}"#)).is_ok());
   }

   #[test]
   fn refuses_secrets_and_never_relays_unverified_raw_response_bytes() {
      for body in [
         &br#"{"token":"fixture"}"#[..],
         &br#"{"nested":[{"access\u005Ftoken":"fixture"}]}"#[..],
         &br#"{"REFRESHTOKEN":"fixture"}"#[..],
      ] {
         assert!(project_response(ResponseOwner::Session, 42, response(200, body)).is_err());
      }
      let duplicate = response(200, br#"{"value":{"token":"fixture"},"value":"token"}"#);
      let projected = project_response(ResponseOwner::Session, 42, duplicate).unwrap();
      assert_eq!(serde_json::from_slice::<Json>(&projected.body).unwrap(), json!({"value":"token"}));
      assert!(!projected.body.windows(b"fixture".len()).any(|part| part == b"fixture"));

      let refused = project_response(ResponseOwner::User, 42, response(429, b"<html>fixture")).unwrap();
      assert_eq!(refused.status, 429);
      assert!(refused.body.is_empty());
      assert!(project_response(ResponseOwner::Session, 42, response(200, b"<html>fixture")).is_err());
      let huge = vec![b' '; MAX_RESPONSE_BYTES + 1];
      assert!(project_response(ResponseOwner::Session, 42, response(200, &huge)).is_err());
   }

   #[test]
   fn exposes_the_binding_only_to_read_grants_and_refuses_a_detached_plugin() {
      let runtime = Runtime::new().unwrap();
      let context = Context::full(&runtime).unwrap();
      context.with(|ctx| {
         let api = Object::new(ctx.clone()).unwrap();
         let write_only = Arc::new("// @permissions discord-write\n".parse::<Permissions>().unwrap());
         add(&ctx, "fixture", &api, &write_only).unwrap();
         assert!(!api.contains_key("getForForeground").unwrap());
         assert!(!api.contains_key("canReadForForeground").unwrap());
         assert!(!api.contains_key("reactingUsers").unwrap());

         let read = Arc::new("// @permissions discord-read\n".parse::<Permissions>().unwrap());
         add(&ctx, "fixture", &api, &read).unwrap();
         ctx.globals().set("fixture", api).unwrap();
         assert!(ctx.eval::<bool, _>(r#"fixture.canReadForForeground("/users/@me")"#).unwrap());
         assert!(!ctx.eval::<bool, _>(r#"fixture.canReadForForeground("/auth/sessions")"#).unwrap());
         for (script, expected) in [
            (r#"fixture.getForForeground("42", "/users/@me")"#, SESSION_CHANGED),
            (r#"fixture.getForForeground("42", "/auth/sessions")"#, INVALID_ROUTE),
            (r#"fixture.reactingUsers({accountId:"42",channelId:"123",messageId:"456",emoji:{id:null,name:"👍"},type:0})"#, SESSION_CHANGED),
            (r#"fixture.reactingUsers({accountId:"42",channelId:"123",messageId:"456",emoji:{id:"789",name:"wave"},type:1})"#, SESSION_CHANGED),
            (r#"fixture.reactingUsers({accountId:"42",channelId:"123",messageId:"456",emoji:{name:"👍"},type:0})"#, INVALID_REACTION),
            (r#"fixture.reactingUsers({accountId:"42",channelId:"123",messageId:"456",emoji:{id:null,name:"👍"},type:0.1})"#, INVALID_REACTION),
            (r#"fixture.reactingUsers({accountId:"42",channelId:"123",messageId:"456",emoji:{id:null,name:"👍"},type:"0"})"#, INVALID_REACTION),
            ("fixture.reactingUsers(null)", INVALID_REACTION),
         ] {
            let promise: Promise<'_> = ctx.eval(script).unwrap();
            assert!(matches!(promise.result::<Value<'_>>(), Some(Err(rquickjs::Error::Exception))));
            let error = ctx.catch();
            let message: String = error.as_object().unwrap().get("message").unwrap();
            assert_eq!(message, expected);
         }
      });
   }
}
