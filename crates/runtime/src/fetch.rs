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
   send_within_using(request, allowed, send)
}

fn send_within_using(
   mut request: Request,
   allowed: impl Fn(&str) -> bool,
   send: impl Fn(&Request) -> Result<Response, FetchError>,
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
   send_within_using(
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
   format!("{scheme}://{authority}").to_ascii_lowercase()
}

/// `location` read against `base`, per RFC 3986's reference forms.
pub(crate) fn resolve(base: &str, location: &str) -> String {
   if location.starts_with("http://") || location.starts_with("https://") {
      return location.to_owned();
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
