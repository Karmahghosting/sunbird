//! HTTP through the platform's own stack, so requests follow the system's
//! certificates, proxy and VPN, and phoenix ships no TLS code.

/// Loaders run 11 to 25 MB, so anything far larger is a wrong URL.
pub const LIMIT: usize = 64 << 20;
pub const TIMEOUT_MS: i32 = 15_000;

#[derive(Debug, flub::Error)]
pub enum FetchError {
   #[error("{url}: HTTP {status}")]
   Status { url: String, status: i32 },
   #[error("{url}: {message}")]
   Platform { url: String, message: String },
   #[error("{url}: larger than {LIMIT} bytes")]
   TooLarge { url: String },
   #[error("{url}: not an HTTP URL")]
   NotHttp { url: String },
   #[error("{url}: phoenix has not started")]
   NotStarted { url: String },
   #[error("{url}: redirected to {to}, which the plugin may not reach")]
   Redirected { url: String, to: String },
   #[error(transparent)]
   Backend(Box<dyn std::error::Error + Send + Sync>),
}

pub struct Request {
   pub url:              String,
   pub method:           String,
   pub headers:          Vec<(String, String)>,
   pub body:             Option<Vec<u8>>,
   /// When false, a 3xx comes back as the response with its `Location` header.
   pub follow_redirects: bool,
}

pub struct Response {
   pub status:  i32,
   /// In wire order, with repeated names kept.
   pub headers: Vec<(String, String)>,
   pub body:    Vec<u8>,
}

#[cfg(windows)]
#[derive(Clone, Copy)]
pub struct BinaryLimits {
   pub max_bytes: usize,
   pub deadline:  std::time::Instant,
}

/// The body of a 2xx answer to a GET.
pub fn get(url: &str) -> Result<Vec<u8>, FetchError> {
   get_with(url, Vec::new())
}

/// [`get`] with request headers.
pub fn get_with(url: &str, headers: Vec<(String, String)>) -> Result<Vec<u8>, FetchError> {
   let response = send(&Request {
      url: url.to_owned(),
      method: "GET".to_owned(),
      headers,
      body: None,
      follow_redirects: true,
   })?;
   if !(200..300).contains(&response.status) {
      return Err(FetchError::Status {
         url:    url.to_owned(),
         status: response.status,
      });
   }
   Ok(response.body)
}

/// Sends `request` through the platform's native HTTP stack.
pub fn send(request: &Request) -> Result<Response, FetchError> {
   let platform = crate::platform().ok_or_else(|| {
      FetchError::NotStarted {
         url: request.url.clone(),
      }
   })?;
   platform.send(request)
}

/// Redirects [`send_within`] follows before it gives up.
const REDIRECTS: usize = 10;

/// [`send`] for a plugin, following redirects itself so each hop has to pass
/// `allowed` as the first URL did.
pub fn send_within(
   request: Request,
   allowed: impl Fn(&str) -> bool,
) -> Result<Response, FetchError> {
   follow(request, allowed, send)
}

/// Whether `url` is plain http on the machine's own network, where TLS is
/// not needed: localhost, `.local` hosts, loopback, private and link-local
/// addresses.
#[must_use]
pub fn local_http(url: &str) -> bool {
   let Some(rest) = url.strip_prefix("http://") else {
      return false;
   };
   let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
   let host = authority.rsplit('@').next().unwrap_or(authority);
   let host = if let Some(rest) = host.strip_prefix('[') {
      let Some((inner, _)) = rest.split_once(']') else {
         return false;
      };
      inner
   } else {
      host.split(':').next().unwrap_or(host)
   };
   if host.is_empty() {
      return false;
   }
   let trimmed = host.trim_end_matches('.');
   if trimmed.eq_ignore_ascii_case("localhost")
      || (trimmed.len() > ".local".len()
         && trimmed[trimmed.len() - ".local".len()..].eq_ignore_ascii_case(".local"))
   {
      return true;
   }
   trimmed.parse::<std::net::IpAddr>().is_ok_and(|ip| {
      match ip {
         std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
         std::net::IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            v6.is_loopback() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
         },
      }
   })
}


pub(crate) fn send_plugin(
   request: Request,
   permissions: &crate::permissions::Permissions,
   hosts: Option<&[String]>,
) -> Result<Response, FetchError> {
   // Foundation's synchronous loader reports the final URL only after it
   // has followed redirects. It cannot enforce a per-hop restriction.
   if cfg!(target_os = "ios") && hosts.is_some() {
      return Err(FetchError::Platform {
         url:     request.url,
         message: "restricted redirects unavailable on iOS".to_owned(),
      });
   }
   send_within(request, |url| {
      permissions.fetch(url) && permitted(url, hosts)
   })
}

fn permitted(url: &str, hosts: Option<&[String]>) -> bool {
   let Some(hosts) = hosts else { return true };
   let Some(rest) = url.strip_prefix("https://") else {
      return false;
   };
   // Reject ambiguous authorities instead of guessing which host the OS
   // will read from credentials, escapes or backslashes.
   let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
   let host = authority.strip_suffix(":443").unwrap_or(authority);
   !host.is_empty()
      && host
         .bytes()
         .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
      && hosts
         .iter()
         .any(|allowed| host.eq_ignore_ascii_case(allowed))
}

fn follow(
   mut request: Request,
   allowed: impl Fn(&str) -> bool,
   mut send: impl FnMut(&Request) -> Result<Response, FetchError>,
) -> Result<Response, FetchError> {
   request.follow_redirects = false;
   for _ in 0..=REDIRECTS {
      let response = send(&request)?;
      if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
         return Ok(response);
      }
      let Some(location) = response
         .headers
         .iter()
         .find(|(name, _)| name.eq_ignore_ascii_case("location"))
         .map(|(_, value)| value.trim())
      else {
         return Ok(response);
      };
      let next = resolve(&request.url, location);
      if !allowed(&next)
         || (request.url.starts_with("https://") && !next.starts_with("https://"))
      {
         return Err(FetchError::Redirected {
            url: request.url,
            to:  next,
         });
      }
      if origin(&next) != origin(&request.url) {
         request.headers.retain(|(name, _)| {
            !["authorization", "cookie", "proxy-authorization"]
               .iter()
               .any(|private| name.eq_ignore_ascii_case(private))
         });
      }
      if response.status == 303
         || (matches!(response.status, 301 | 302) && request.method == "POST")
      {
         "GET".clone_into(&mut request.method);
         request.body = None;
      }
      request.url = next;
   }
   Err(FetchError::Platform {
      url:     request.url,
      message: format!("more than {REDIRECTS} redirects"),
   })
}

/// Largest single download the JS binary reader accepts. ZIP previews need up to 16 MiB.
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) const MAX_PLUGIN_BYTES: usize = 16 << 20;

/// A canonical HTTPS authority without credentials or ambiguous URL separators.
#[cfg(all(windows, target_arch = "x86_64"))]
fn binary_origin(url: &str) -> Option<(&str, u16)> {
   if url.len() > 8192
      || !url.bytes().all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'\\' | b'#'))
   {
      return None;
   }
   let authority = url.strip_prefix("https://")?.split(['/', '?']).next()?;
   let (host, port) = match authority.split_once(':') {
      Some((host, digits)) => {
         let port = digits.parse::<u16>().ok()?;
         if port == 0 || port.to_string() != digits {
            return None;
         }
         (host, port)
      },
      None => (authority, 443),
   };
   if host.len() > 253 || host.split('.').any(|label| {
      label.len() > 63
         || !label.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
         || !label.as_bytes().last().is_some_and(u8::is_ascii_alphanumeric)
         || !label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
   }) {
      return None;
   }
   Some((host, port))
}

#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) fn binary_url(url: &str) -> bool {
   binary_origin(url).is_some()
}

#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) fn binary_get(
   url: &str,
   max_bytes: usize,
   allowed: impl Fn(&str) -> bool,
) -> Result<Response, FetchError> {
   binary_get_using(url, max_bytes, allowed, |request, limits| {
      let platform = crate::platform().ok_or_else(|| FetchError::NotStarted {
         url: request.url.clone(),
      })?;
      platform.send_bounded_http(request, limits)
   })
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn binary_get_using(
   url: &str,
   max_bytes: usize,
   allowed: impl Fn(&str) -> bool,
   send: impl Fn(&Request, BinaryLimits) -> Result<Response, FetchError>,
) -> Result<Response, FetchError> {
   let (host, port) = binary_origin(url).ok_or_else(|| FetchError::NotHttp { url: url.to_owned() })?;
   if !(1..=MAX_PLUGIN_BYTES).contains(&max_bytes) {
      return Err(FetchError::TooLarge { url: url.to_owned() });
   }
   let limits = BinaryLimits {
      max_bytes,
      deadline: std::time::Instant::now() + std::time::Duration::from_secs(60),
   };
   let allowed = |target: &str| {
      binary_origin(target).is_some_and(|(next, next_port)| next_port == port && next.eq_ignore_ascii_case(host))
         && allowed(target)
   };
   follow(
      Request { url: url.to_owned(), method: "GET".to_owned(), headers: Vec::new(), body: None, follow_redirects: false },
      allowed,
      |request| {
         // Check the live permission again immediately before dispatching each hop.
         if !allowed(&request.url) {
            return Err(FetchError::Platform { url: request.url.clone(), message: "binary HTTP is unavailable".to_owned() });
         }
         if std::time::Instant::now() >= limits.deadline {
            return Err(FetchError::Platform { url: request.url.clone(), message: "binary HTTP deadline expired".to_owned() });
         }
         let response = send(request, limits)?;
         if response.body.len() > max_bytes {
            return Err(FetchError::TooLarge { url: request.url.clone() });
         }
         Ok(response)
      },
   )
}

fn origin(url: &str) -> String {
   let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
   let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
   let authority = authority
      .strip_suffix(":443")
      .filter(|_| scheme.eq_ignore_ascii_case("https"))
      .unwrap_or(authority);
   format!("{scheme}://{authority}").to_ascii_lowercase()
}

/// `location` read against `base`, per RFC 3986's reference forms.
pub(crate) fn resolve(base: &str, location: &str) -> String {
   for scheme in ["http://", "https://"] {
      if location.get(..scheme.len()).is_some_and(|it| it.eq_ignore_ascii_case(scheme)) {
         return format!("{scheme}{}", &location[scheme.len()..]);
      }
   }
   let (scheme, rest) = base.split_once("://").unwrap_or(("https", base));
   if let Some(path) = location.strip_prefix("//") {
      return format!("{scheme}://{path}");
   }
   let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
   if location.starts_with('/') {
      return format!("{scheme}://{authority}{location}");
   }
   let path = rest[authority.len()..]
      .split(['?', '#'])
      .next()
      .unwrap_or_default();
   if location.is_empty() || location.starts_with(['?', '#']) {
      let kept = if location.starts_with('?') {
         &rest[..authority.len() + path.len()]
      } else {
         rest.split('#').next().unwrap_or(rest)
      };
      return format!("{scheme}://{kept}{location}");
   }
   let dir = path.rfind('/').map_or("/", |at| &path[..=at]);
   format!("{scheme}://{authority}{dir}{location}")
}

#[cfg(test)]
mod tests {
   use super::*;

   const PAGE: &str = "https://mirror.example/post/1";

   fn reply(location: Option<&str>) -> Response {
      Response {
         status:  if location.is_some() { 302 } else { 200 },
         headers: location
            .into_iter()
            .map(|url| ("location".to_owned(), url.to_owned()))
            .collect(),
         body:    Vec::new(),
      }
   }

   fn redirects(
      hosts: Option<&[String]>,
      hops: &[&str],
   ) -> (Vec<String>, Result<Response, FetchError>) {
      let mut sent = Vec::new();
      let request = Request {
         url:              PAGE.to_owned(),
         method:           "GET".to_owned(),
         headers:          Vec::new(),
         body:             None,
         follow_redirects: true,
      };
      let result = follow(
         request,
         |url| permitted(url, hosts),
         |request| {
            assert!(!request.follow_redirects);
            let location = hops.get(sent.len());
            sent.push(request.url.clone());
            Ok(reply(location.copied()))
         },
      );
      (sent, result)
   }

   #[test]
   fn reads_schemes_and_the_default_port_either_way() {
      assert_eq!(resolve(PAGE, "HTTPS://cdn.example/a"), "https://cdn.example/a");
      assert_eq!(origin("https://Mirror.example:443/a"), origin(PAGE));
      assert_ne!(origin("http://mirror.example:443/"), origin("http://mirror.example/"));
   }

   #[test]
   fn checks_every_hop_before_sending() {
      let allowed = ["mirror.example".to_owned(), "cdn.example".to_owned()];
      let next = "https://CDN.example:443/image";
      let (sent, result) = redirects(Some(&allowed), &["/photo", next]);
      assert_eq!(sent, [PAGE, "https://mirror.example/photo", next]);
      assert_eq!(result.unwrap().status, 200);

      for refused in [
         "//other.example/a",
         "https://cdn.example.other.example/",
         "https://cdn.example@other.example/",
         "https://other.example@cdn.example/",
         "https://cdn.example:8000/",
         "https://cdn.example\\@other.example/",
         "https://cdn%2eexample/",
         "http://cdn.example/",
      ] {
         let (sent, result) = redirects(Some(&allowed), &[next, refused]);
         assert_eq!(sent, [PAGE, next], "{refused}");
         assert!(
            matches!(result, Err(FetchError::Redirected { .. })),
            "{refused}"
         );
      }
   }

   #[test]
   fn strips_credentials_only_when_crossing_origins() {
      let request = Request {
         url:              PAGE.to_owned(),
         method:           "GET".to_owned(),
         headers:          ["Authorization", "cookie", "Proxy-Authorization", "Accept"]
            .map(|name| (name.to_owned(), String::new()))
            .into(),
         body:             None,
         follow_redirects: true,
      };
      let mut hops = ["/photo", "https://cdn.example/image"].into_iter();
      let result = follow(
         request,
         |_| true,
         |request| {
            let location = hops.next();
            if location.is_some() {
               assert_eq!(request.headers.len(), 4);
            } else {
               assert!(matches!(request.headers.as_slice(), [(name, _)] if name == "Accept"));
            }
            Ok(reply(location))
         },
      );
      assert_eq!(result.unwrap().status, 200);
   }

   #[test]
   fn no_redirects_and_default_redirects_are_distinct() {
      let other = "https://other.example/1";
      let (sent, result) = redirects(Some(&[]), &[other]);
      assert_eq!(sent, [PAGE]);
      assert!(matches!(result, Err(FetchError::Redirected { .. })));
      let (sent, result) = redirects(None, &[other]);
      assert_eq!(sent, [PAGE, other]);
      assert_eq!(result.unwrap().status, 200);
      assert!(matches!(
         redirects(None, &["http://other.example/"]).1,
         Err(FetchError::Redirected { .. })
      ));
   }

   #[test]
   fn stops_a_redirect_loop_at_the_limit() {
      let hosts = ["mirror.example".to_owned()];
      assert!(redirects(Some(&hosts), &[PAGE; REDIRECTS]).1.is_ok());
      let (sent, result) = redirects(Some(&hosts), &[PAGE; REDIRECTS + 1]);
      assert_eq!(sent.len(), REDIRECTS + 1);
      assert!(
         matches!(result, Err(FetchError::Platform { message, .. }) if message.contains("redirects"))
      );
   }

   #[test]
   fn local_http_takes_only_this_network() {
      use super::local_http;

      for url in [
         "http://localhost:8765/manifest.json",
         "http://192.168.1.20/x",
         "http://10.0.0.2:80/x?y",
         "http://172.16.4.4/x",
         "http://127.0.0.1/x",
         "http://[::1]:9000/x",
         "http://phone.local/x",
         "http://user@192.168.0.2/x",
      ] {
         assert!(local_http(url), "{url}");
      }
      for url in [
         "https://example.com/x",
         "http://example.com/x",
         "http://8.8.8.8/x",
         "http://172.32.0.1/x",
         "ftp://192.168.1.1/x",
      ] {
         assert!(!local_http(url), "{url}");
      }
   }
}

#[cfg(all(test, windows, target_arch = "x86_64"))]
mod binary_tests {
   use std::cell::{Cell, RefCell};
   use super::*;

   const URL: &str = "https://fixture.invalid/start?sig=example";

   fn reply(status: i32, location: Option<&str>, body: Vec<u8>) -> Response {
      Response {
         status,
         headers: location.into_iter().map(|value| ("Location".to_owned(), value.to_owned())).collect(),
         body,
      }
   }

   #[test]
   fn permits_exact_origin_redirects_with_the_same_cap_and_no_guest_headers() {
      let calls = RefCell::new(Vec::new());
      let deadline = Cell::new(None);
      let result = binary_get_using(URL, MAX_PLUGIN_BYTES, |_| true, |request, limits| {
         assert_eq!(request.method, "GET");
         assert_eq!(limits.max_bytes, MAX_PLUGIN_BYTES);
         if let Some(previous) = deadline.replace(Some(limits.deadline)) {
            assert_eq!(previous, limits.deadline);
         }
         assert!(request.headers.is_empty() && request.body.is_none() && !request.follow_redirects);
         calls.borrow_mut().push(request.url.clone());
         Ok(match calls.borrow().len() {
            1 => reply(302, Some("/archive?sig=encoded%2Fvalue"), Vec::new()),
            2 => reply(307, Some("https://FIXTURE.invalid:443/bytes"), Vec::new()),
            _ => reply(200, None, vec![0, 0xFF, 0x80]),
         })
      }).unwrap();
      assert_eq!(result.body, [0, 0xFF, 0x80]);
      assert_eq!(calls.into_inner(), [URL, "https://fixture.invalid/archive?sig=encoded%2Fvalue", "https://FIXTURE.invalid:443/bytes"]);
   }

   #[test]
   fn never_dispatches_ambiguous_origins_or_cross_origin_redirects() {
      for invalid in [
         "http://fixture.invalid/file", "https:///bytes", "https://fixture.invalid@other.invalid/file",
         "https://fixture.invalid\\@other.invalid/file", "https://fixture.invalid:0443/file",
         "https://fixture.invalid/file#hidden", "https://fixture.invalid/a b",
         "https://fixture.invalid%2Eother.invalid/file",
      ] {
         assert!(binary_get_using(invalid, 16, |_| true, |_, _| panic!("invalid URL reached the transport")).is_err());
      }
      for location in [
         "http://fixture.invalid/file", "https://fixture.invalid:444/file",
         "https://other.invalid/file", "//other.invalid/file", "//fixture.invalid@other.invalid/file",
      ] {
         let calls = Cell::new(0);
         assert!(binary_get_using(URL, 16, |_| true, |_, _| {
            calls.set(calls.get() + 1);
            Ok(reply(302, Some(location), Vec::new()))
         }).is_err(), "{location}");
         assert_eq!(calls.get(), 1);
      }
   }

   #[test]
   fn denies_revoked_hops_and_never_relays_an_oversize_transport_result() {
      let live = Cell::new(true);
      let calls = Cell::new(0);
      assert!(binary_get_using(URL, 1, |_| live.get(), |_, _| {
         calls.set(calls.get() + 1);
         live.set(false);
         Ok(reply(302, Some("/elsewhere"), Vec::new()))
      }).is_err());
      assert_eq!(calls.get(), 1);
      assert!(binary_get_using(URL, 1, |_| false, |_, _| panic!("unloaded plugin reached the transport")).is_err());
      assert!(matches!(
         binary_get_using(URL, 2, |_| true, |_, limits| {
            assert_eq!(limits.max_bytes, 2);
            Ok(reply(200, None, vec![0; limits.max_bytes + 1]))
         }),
         Err(FetchError::TooLarge { .. })
      ));
      assert!(binary_get_using(URL, MAX_PLUGIN_BYTES + 1, |_| true, |_, _| panic!("bad cap reached the transport")).is_err());
   }
}
