//! Single-hop credentialed requests. Only explicitly audited service routes are eligible.
//! Neither platform errors (which may contain OAuth codes) nor headers reach the guest.

use std::{sync::Arc, time::{Duration, Instant}};

use rquickjs::{CatchResultExt, Ctx, Function, Object, Value};

use super::{BinaryFetch, Pending, BUSY, UNAVAILABLE, is_live, max_bytes};
use crate::{
   fetch::{self, BinaryLimits, Request, Response},
   js::{background::{Settlement, in_background_guarded}, foreground_read::rejected},
   permissions::{Permission, Permissions},
};

const BASE: &str = "https://manti.vendicated.dev/api/reviewdb/";
const INVALID: &str = "Invalid strict JSON request";
const FAILED: &str = "Strict JSON request failed";
const LIMIT: usize = 64 * 1024;

fn valid_number(id: &str, min: usize) -> bool {
   (min..=20).contains(&id.len()) && !id.starts_with('0') && id.bytes().all(|b| b.is_ascii_digit())
      && id.parse::<u64>().is_ok()
}

fn allowed_route(url: &str, method: &str, authenticated: bool, has_body: bool) -> bool {
   let Some(route) = url.strip_prefix(BASE) else { return false };
   if !authenticated {
      return method == "GET" && !has_body
         && route.strip_prefix("auth?code=").and_then(|code| code.strip_suffix("&clientMod=vencord"))
            .is_some_and(|code| (8..=256).contains(&code.len())
               && code.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.~".contains(&b)));
   }
   match (method, has_body, route) {
      ("POST", false, "users") => true,
      ("GET", false, _) => route.strip_prefix("users/").and_then(|s| s.strip_suffix("/reviews/votes"))
         .is_some_and(|id| valid_number(id, 17)),
      ("PUT", true, _) => route.strip_prefix("users/").and_then(|s| s.strip_suffix("/reviews"))
         .is_some_and(|id| valid_number(id, 17)),
      ("POST", true, _) | ("DELETE", false, _) => route.strip_prefix("reviews/").and_then(|s| s.strip_suffix("/vote"))
         .is_some_and(|id| valid_number(id, 1)),
      _ => false,
   }
}

fn valid_body(url: &str, method: &str, text: &str) -> bool {
   let Ok(serde_json::Value::Object(fields)) = serde_json::from_str(text) else { return false };
   if method == "POST" {
      return fields.len() == 1 && fields.get("isUpvote").is_some_and(serde_json::Value::is_boolean);
   }
   let profile = url.strip_prefix(BASE).and_then(|path| path.strip_prefix("users/"))
      .and_then(|path| path.strip_suffix("/reviews"));
   method == "PUT" && fields.len() == 2 && profile.is_some()
      && fields.get("userid").and_then(serde_json::Value::as_str) == profile
      && fields.get("comment").and_then(serde_json::Value::as_str).is_some_and(|comment| {
         !comment.trim().is_empty() && comment.encode_utf16().count() <= 250 && !comment.chars().any(char::is_control)
      })
}

fn request<'js>(ctx: &Ctx<'js>, url: String, options: &Value<'js>) -> Option<(Request, usize)> {
   let limit = max_bytes(ctx, options)?;
   if limit > LIMIT || !fetch::binary_url(&url) { return None }
   let data = options.as_object()?;
   let method = data.get::<_, String>("method").catch(ctx).ok()?;
   let authorization = data.get::<_, Option<String>>("authorization").catch(ctx).ok()?;
   let body = data.get::<_, Option<String>>("body").catch(ctx).ok()?;
   if !allowed_route(&url, &method, authorization.is_some(), body.is_some()) { return None }
   let mut headers = vec![("Accept".to_owned(), "application/json".to_owned())];
   if let Some(value) = authorization {
      if !(1..=4096).contains(&value.len()) || !value.bytes().all(|b| b.is_ascii_graphic()) { return None }
      headers.push(("Authorization".to_owned(), value));
   }
   if let Some(value) = &body {
      if value.len() > LIMIT || !valid_body(&url, &method, value) { return None }
      headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
   }
   Some((Request { url, method, headers, body: body.map(String::into_bytes), follow_redirects: false }, limit))
}

fn send(
   request: &Request, limit: usize, active: impl FnOnce() -> bool,
   dispatch: impl FnOnce(&Request, BinaryLimits) -> Option<Response>,
) -> Result<(i32, Vec<u8>), &'static str> {
   if !active() { return Err(UNAVAILABLE) }
   let limits = BinaryLimits { max_bytes: limit, deadline: Instant::now() + Duration::from_secs(15) };
   let response = dispatch(request, limits).ok_or(FAILED)?;
   if !matches!(response.status, 200..=299 | 400..=599) || response.body.len() > limit { return Err(FAILED) }
   Ok((response.status, response.body))
}

pub(super) fn add<'js>(ctx: &Ctx<'js>, owner: &str, api: &Object<'js>, permissions: &Arc<Permissions>) -> rquickjs::Result<()> {
   if !permissions.allows(Permission::Http) { return Ok(()) }
   let owner = owner.to_owned();
   let grant = Arc::clone(permissions);
   api.set("fetchJsonStrict", Function::new(ctx.clone(), move |ctx: Ctx<'js>, url: String, options: Value<'js>| {
      if !is_live(&ctx, &owner, &grant) { return rejected(&ctx, UNAVAILABLE) }
      let Some((request, limit)) = request(&ctx, url, &options) else { return rejected(&ctx, INVALID) };
      if !grant.fetch(&request.url) { return rejected(&ctx, INVALID) }
      let Some(pending) = Pending::acquire() else { return rejected(&ctx, BUSY) };
      let worker_owner = owner.clone();
      let grant = Arc::clone(&grant);
      in_background_guarded(&ctx, &owner, pending, move || {
         let result = send(&request, limit, || {
            grant.fetch(&request.url) && crate::engine().is_some_and(|engine| {
               engine.with(|ctx| is_live(&ctx, &worker_owner, &grant))
            })
         }, |req, limits| crate::platform()?.send_bounded_http(req, limits).ok());
         Settlement::BinaryFetch(BinaryFetch { owner: worker_owner, grant, result })
      })
   })?)
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::js::Engine;
   use phoenix_sigs::registry::GatewayRegistry;

   #[test]
   fn routes_pin_the_exact_https_authority_and_operation() {
      let auth = format!("{BASE}auth?code=example_12345&clientMod=vencord");
      assert!(allowed_route(&auth, "GET", false, false));
      assert!(!allowed_route(&auth, "GET", true, false));
      for bad in [
         auth.replace("https:", "http:"), auth.replace(".dev/", ".dev.evil.invalid/"),
         auth.replace("manti.vendicated.dev", "localhost"), auth.replace("manti.vendicated.dev", "10.0.0.1"),
         auth.replace(".dev/", ".dev@127.0.0.1/"), auth.replace("code=", "code=bad&code="),
         format!("{auth}#data"), format!("{auth}&next=x"), auth.replace("example", "ex%26ample"),
      ] {
         assert!(!allowed_route(&bad, "GET", false, false));
      }
      for (verb, path, body) in [
         ("POST", "users", false), ("GET", "users/123456789012345678/reviews/votes", false),
         ("PUT", "users/123456789012345678/reviews", true), ("POST", "reviews/12/vote", true),
         ("DELETE", "reviews/12/vote", false),
      ] {
         let url = format!("{BASE}{path}");
         assert!(allowed_route(&url, verb, true, body));
         assert!(!allowed_route(&url, verb, false, body));
         assert!(!allowed_route(&url, verb, true, !body));
         assert!(!allowed_route(&format!("{url}/.."), verb, true, body));
      }
      for id in ["0", "012", "1%2F2", "../users", "18446744073709551616"] {
         assert!(!allowed_route(&format!("{BASE}reviews/{id}/vote"), "DELETE", true, false));
      }
   }

   #[test]
   fn bounded_requests_discard_custom_headers_and_reject_invalid_values() {
      Engine::new(&GatewayRegistry::default()).unwrap().with(|ctx| {
         let api = Object::new(ctx.clone()).unwrap();
         let permissions = |s: &str| Arc::new(s.parse::<Permissions>().unwrap());
         add(&ctx, "fixture", &api, &permissions("// @permissions messages\n")).unwrap();
         assert!(!api.contains_key("fetchJsonStrict").unwrap());
         add(&ctx, "fixture", &api, &permissions("// @permissions http\n")).unwrap();
         assert!(api.contains_key("fetchJsonStrict").unwrap());
         let read = |extra: &str| {
            let code = format!("({{method:'POST', authorization:'test',maxBytes:42,headers:{{Cookie:'x'}},{extra}}})");
            request(&ctx, format!("{BASE}users"), &ctx.eval(code).unwrap())
         };
         for invalid in ["authorization:'abc\\r\\nX:y'", "authorization:'\\0'", "authorization:''",
            "authorization:'ü'", "maxBytes:0", "maxBytes:65537", "method:'GET'", "body:'{}'"] {
            assert!(read(invalid).is_none());
         }
         let (req, limit) = read("").unwrap();
         assert_eq!(limit, 42);
         assert_eq!(req.headers.len(), 2);
         assert!(req.headers.iter().all(|(name, _)| matches!(name.as_str(), "Accept" | "Authorization")));
         assert!(!req.follow_redirects && req.body.is_none());
         let vote = |body: &str| {
            let code = format!("({{method:'POST',authorization:'test',maxBytes:42,body:{body}}})");
            request(&ctx, format!("{BASE}reviews/1/vote"), &ctx.eval(code).unwrap())
         };
         assert!(vote(r#"'{"isUpvote":false}'"#).is_some());
         assert!(vote("'{}'").is_none());
         assert!(vote("'invalid'").is_none());
         assert!(vote("'[]'").is_none());
         assert!(vote("' '.repeat(65536)+'{}'").is_none());
         let url = format!("{BASE}users/123456789012345678/reviews");
         let body = r#"{"userid":"123456789012345678","comment":"abc"}"#;
         assert!(valid_body(&url, "PUT", body));
         assert!(!valid_body(&url, "PUT", &body.replace("1234", "1235")));
         assert!(!valid_body(&url, "PUT", &body.replace("abc", &"🙂".repeat(126))));
         assert!(!valid_body(&url, "PUT", &body.replace("abc", "  ")));
      });
   }

   #[test]
   fn no_retry_or_redirect_and_revocation_prevents_dispatch() {
      let request = Request { url: format!("{BASE}users"), method: "POST".to_owned(), headers: vec![], body: None, follow_redirects: false };
      assert_eq!(send(&request, 8, || false, |_, _| unreachable!()), Err(UNAVAILABLE));
      for (status, length) in [(300, 1), (301, 1), (307, 1), (308, 1), (200, 9), (200, 8), (429, 1)] {
         let reply = send(&request, 8, || true, |req, limits| {
            assert_eq!(limits.max_bytes, 8);
            assert!(!req.follow_redirects);
            Some(Response { status, body: vec![0; length], headers: vec![("Location".into(), "https://evil.invalid".into())] })
         });
         assert_eq!(reply.is_ok(), matches!(status, 200 | 429) && length <= 8);
      }
   }
}
