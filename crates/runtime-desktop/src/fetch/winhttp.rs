//! HTTP through Windows' native `WinHTTP` stack (`winhttp.dll`), using the
//! system's TLS certificates, proxy, and VPN without bundling TLS libraries.

use std::{
   ffi::c_void,
   io,
   ptr,
   time::Instant,
};

use phoenix_runtime::fetch::{
   BinaryLimits,
   FetchError,
   LIMIT,
   Request,
   Response,
   TIMEOUT_MS,
};

const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
const WINHTTP_ADDREQ_FLAG_ADD: u32 = 0x2000_0000;
const WINHTTP_ADDREQ_FLAG_REPLACE: u32 = 0x8000_0000;
const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
const WINHTTP_QUERY_RAW_HEADERS_CRLF: u32 = 22;
const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
const WINHTTP_OPTION_REDIRECT_POLICY: u32 = 88;
const WINHTTP_OPTION_REDIRECT_POLICY_NEVER: u32 = 0;
const WINHTTP_OPTION_DISABLE_FEATURE: u32 = 63;
const WINHTTP_OPTION_RECEIVE_RESPONSE_TIMEOUT: u32 = 7;
const WINHTTP_DISABLE_COOKIES: u32 = 0x0000_0001;
const WINHTTP_DISABLE_AUTHENTICATION: u32 = 0x0000_0004;
const WINHTTP_OPTION_IPV6_FAST_FALLBACK: u32 = 140;
const INTERNET_SCHEME_HTTP: i32 = 1;
const INTERNET_SCHEME_HTTPS: i32 = 2;

#[repr(C)]
struct UrlComponents {
   struct_size:    u32,
   scheme:         *mut u16,
   scheme_len:     u32,
   scheme_kind:    i32,
   host_name:      *mut u16,
   host_name_len:  u32,
   port:           u16,
   user_name:      *mut u16,
   user_name_len:  u32,
   password:       *mut u16,
   password_len:   u32,
   url_path:       *mut u16,
   url_path_len:   u32,
   extra_info:     *mut u16,
   extra_info_len: u32,
}

#[link(name = "winhttp")]
unsafe extern "system" {
   fn WinHttpOpen(
      agent: *const u16,
      access_type: u32,
      proxy: *const u16,
      proxy_bypass: *const u16,
      flags: u32,
   ) -> *mut c_void;
   fn WinHttpCloseHandle(handle: *mut c_void) -> i32;
   fn WinHttpSetTimeouts(
      handle: *mut c_void,
      resolve: i32,
      connect: i32,
      send: i32,
      receive: i32,
   ) -> i32;
   fn WinHttpSetOption(handle: *mut c_void, option: u32, buffer: *const c_void, len: u32) -> i32;
   fn WinHttpCrackUrl(
      url: *const u16,
      url_len: u32,
      flags: u32,
      components: *mut UrlComponents,
   ) -> i32;
   fn WinHttpConnect(
      session: *mut c_void,
      server_name: *const u16,
      port: u16,
      reserved: u32,
   ) -> *mut c_void;
   fn WinHttpOpenRequest(
      connect: *mut c_void,
      verb: *const u16,
      object_name: *const u16,
      version: *const u16,
      referrer: *const u16,
      accept_types: *const *const u16,
      flags: u32,
   ) -> *mut c_void;
   fn WinHttpAddRequestHeaders(
      request: *mut c_void,
      headers: *const u16,
      headers_len: u32,
      modifiers: u32,
   ) -> i32;
   fn WinHttpSendRequest(
      request: *mut c_void,
      headers: *const u16,
      headers_len: u32,
      optional: *const c_void,
      optional_len: u32,
      total_len: u32,
      context: usize,
   ) -> i32;
   fn WinHttpReceiveResponse(request: *mut c_void, reserved: *mut c_void) -> i32;
   fn WinHttpQueryHeaders(
      request: *mut c_void,
      info_level: u32,
      name: *const u16,
      buffer: *mut c_void,
      buffer_len: *mut u32,
      index: *mut u32,
   ) -> i32;
   fn WinHttpQueryDataAvailable(request: *mut c_void, available: *mut u32) -> i32;
   fn WinHttpReadData(
      request: *mut c_void,
      buffer: *mut c_void,
      to_read: u32,
      read: *mut u32,
   ) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
   fn GetModuleHandleW(name: *const u16) -> *mut c_void;
   fn FormatMessageW(
      flags: u32,
      source: *const c_void,
      id: u32,
      language: u32,
      buffer: *mut u16,
      size: u32,
      args: *const c_void,
   ) -> u32;
}

struct Handle(*mut c_void);

impl Drop for Handle {
   fn drop(&mut self) {
      if !self.0.is_null() {
         // SAFETY: `self.0` is a valid WinHTTP handle owned by this guard.
         unsafe { WinHttpCloseHandle(self.0) };
      }
   }
}

fn wide(text: &str) -> Vec<u16> {
   text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn os_err(url: &str, context: &str) -> FetchError {
   FetchError::Platform {
      url:     url.to_owned(),
      message: format!("{context}: {}", last_error()),
   }
}

/// The thread's last error. `WinHTTP` words its codes (12000 to 12999) in the message table of
/// `winhttp.dll`, which `io::Error` never reads.
fn last_error() -> String {
   const FORMAT_MESSAGE_IGNORE_INSERTS: u32 = 0x0200;
   const FORMAT_MESSAGE_FROM_HMODULE: u32 = 0x0800;

   let err = io::Error::last_os_error();
   let Some(code) = err.raw_os_error().filter(|code| (12000..13000).contains(code)) else {
      return err.to_string();
   };
   let module = wide("winhttp.dll");
   let mut text = [0u16; 512];
   // SAFETY: winhttp.dll is linked so the module handle is live, and `text` holds the 512 units
   // passed as its size.
   let len = unsafe {
      FormatMessageW(
         FORMAT_MESSAGE_FROM_HMODULE | FORMAT_MESSAGE_IGNORE_INSERTS,
         GetModuleHandleW(module.as_ptr()),
         code.cast_unsigned(),
         0,
         text.as_mut_ptr(),
         512,
         ptr::null(),
      )
   };
   text
      .get(..len as usize)
      .filter(|words| !words.is_empty())
      .map_or_else(
         || err.to_string(),
         |words| format!("{} (os error {code})", String::from_utf16_lossy(words).trim_end()),
      )
}

#[expect(
   clippy::too_many_lines,
   reason = "one WinHTTP request, opened to closed"
)]
pub fn send(request: &Request, limits: Option<BinaryLimits>) -> Result<Response, FetchError> {
   let url = request.url.as_str();
   let wide_url = wide(url);
   let mut host_buf = vec![0u16; 256];
   let mut path_buf = vec![0u16; wide_url.len().max(256)];
   let mut extra_buf = vec![0u16; wide_url.len().max(256)];

   let mut parts = UrlComponents {
      struct_size:    u32::try_from(size_of::<UrlComponents>()).unwrap_or(0),
      scheme:         ptr::null_mut(),
      scheme_len:     0,
      scheme_kind:    0,
      host_name:      host_buf.as_mut_ptr(),
      host_name_len:  u32::try_from(host_buf.len()).unwrap_or(0),
      port:           0,
      user_name:      ptr::null_mut(),
      user_name_len:  0,
      password:       ptr::null_mut(),
      password_len:   0,
      url_path:       path_buf.as_mut_ptr(),
      url_path_len:   u32::try_from(path_buf.len()).unwrap_or(0),
      extra_info:     extra_buf.as_mut_ptr(),
      extra_info_len: u32::try_from(extra_buf.len()).unwrap_or(0),
   };

   // SAFETY: `wide_url` is NUL-terminated and all output buffers are valid.
   if unsafe { WinHttpCrackUrl(wide_url.as_ptr(), 0, 0, &raw mut parts) } == 0 {
      return Err(FetchError::NotHttp {
         url: url.to_owned(),
      });
   }
   let secure = match parts.scheme_kind {
      INTERNET_SCHEME_HTTPS => true,
      INTERNET_SCHEME_HTTP => false,
      _ => {
         return Err(FetchError::NotHttp {
            url: url.to_owned(),
         });
      },
   };
   host_buf.truncate(parts.host_name_len as usize);
   host_buf.push(0);

   let mut full_path =
      Vec::with_capacity(parts.url_path_len as usize + parts.extra_info_len as usize + 2);
   if parts.url_path_len == 0 {
      full_path.push(u16::from(b'/'));
   } else {
      full_path.extend_from_slice(&path_buf[..parts.url_path_len as usize]);
   }
   full_path.extend_from_slice(&extra_buf[..parts.extra_info_len as usize]);
   full_path.push(0);

   let agent = wide("Sunbird");
   // SAFETY: WinHTTP session lifecycle managed by RAII `Handle`.
   let session = Handle(unsafe {
      WinHttpOpen(
         agent.as_ptr(),
         WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
         ptr::null(),
         ptr::null(),
         0,
      )
   });
   if session.0.is_null() {
      return Err(os_err(url, "WinHttpOpen"));
   }
   if let Some(limits) = limits {
      set_remaining_timeout(&session, limits, url)?;
   } else {
      // SAFETY: `session.0` is a live session handle.
      unsafe {
         WinHttpSetTimeouts(session.0, TIMEOUT_MS, TIMEOUT_MS, TIMEOUT_MS, TIMEOUT_MS);
      }
   }
   let fast_fallback = 1u32;
   // Older Windows rejects the option, so the result is ignored.
   // SAFETY: `session.0` is a live session handle and `fast_fallback` is a 4-byte BOOL.
   unsafe {
      WinHttpSetOption(
         session.0,
         WINHTTP_OPTION_IPV6_FAST_FALLBACK,
         (&raw const fast_fallback).cast(),
         4,
      );
   }

   // SAFETY: `host_buf` is NUL-terminated UTF-16.
   let conn = Handle(unsafe { WinHttpConnect(session.0, host_buf.as_ptr(), parts.port, 0) });
   if conn.0.is_null() {
      return Err(os_err(url, "WinHttpConnect"));
   }

   let verb = wide(&request.method);
   let flags = if secure { WINHTTP_FLAG_SECURE } else { 0 };
   // SAFETY: `verb` and `full_path` are NUL-terminated UTF-16.
   let req = Handle(unsafe {
      WinHttpOpenRequest(
         conn.0,
         verb.as_ptr(),
         full_path.as_ptr(),
         ptr::null(),
         ptr::null(),
         ptr::null(),
         flags,
      )
   });
   if req.0.is_null() {
      return Err(os_err(url, "WinHttpOpenRequest"));
   }
   if !request.follow_redirects {
      let policy = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
      // SAFETY: `req.0` is a live request handle and `policy` is a DWORD.
      let set = unsafe {
         WinHttpSetOption(
            req.0,
            WINHTTP_OPTION_REDIRECT_POLICY,
            (&raw const policy).cast(),
            4,
         )
      };
      if set == 0 {
         return Err(os_err(url, "WinHttpSetOption"));
      }
   }
   if limits.is_some() {
      let disabled = WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_AUTHENTICATION;
      // SAFETY: this live request accepts a DWORD of feature flags.
      if unsafe { WinHttpSetOption(req.0, WINHTTP_OPTION_DISABLE_FEATURE, (&raw const disabled).cast(), 4) } == 0 {
         return Err(os_err(url, "WinHttpSetOption"));
      }
   }

   for (name, value) in &request.headers {
      let line = wide(&format!("{name}: {value}\r\n"));
      let len = u32::try_from(line.len().saturating_sub(1)).unwrap_or(0);
      // SAFETY: `req.0` is valid and `line` has `len` UTF-16 code units.
      if unsafe {
         WinHttpAddRequestHeaders(
            req.0,
            line.as_ptr(),
            len,
            WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
         )
      } == 0
      {
         return Err(os_err(url, "WinHttpAddRequestHeaders"));
      }
   }

   let (body_ptr, body_len) = match &request.body {
      Some(bytes) => {
         let len = u32::try_from(bytes.len()).map_err(|_| {
            FetchError::TooLarge {
               url: url.to_owned(),
            }
         })?;
         (bytes.as_ptr().cast::<c_void>(), len)
      },
      None => (ptr::null(), 0),
   };
   if let Some(limits) = limits {
      set_remaining_timeout(&req, limits, url)?;
   }
   // SAFETY: `body_ptr` is valid for `body_len` bytes when non-null.
   if unsafe { WinHttpSendRequest(req.0, ptr::null(), 0, body_ptr, body_len, body_len, 0) } == 0 {
      return Err(os_err(url, "WinHttpSendRequest"));
   }
   if let Some(limits) = limits {
      let timeout = set_remaining_timeout(&req, limits, url)?;
      // SAFETY: this live request accepts a DWORD timeout for the entire header block.
      if unsafe { WinHttpSetOption(req.0, WINHTTP_OPTION_RECEIVE_RESPONSE_TIMEOUT, (&raw const timeout).cast(), 4) } == 0 {
         return Err(os_err(url, "WinHttpSetOption"));
      }
   }
   // SAFETY: `req.0` has a sent request.
   if unsafe { WinHttpReceiveResponse(req.0, ptr::null_mut()) } == 0 {
      return Err(os_err(url, "WinHttpReceiveResponse"));
   }

   let mut status = 0u32;
   let mut status_size = u32::try_from(size_of::<u32>()).unwrap_or(4);
   // SAFETY: `status` is 4 bytes matching `status_size`.
   if unsafe {
      WinHttpQueryHeaders(
         req.0,
         WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
         ptr::null(),
         (&raw mut status).cast(),
         &raw mut status_size,
         ptr::null_mut(),
      )
   } == 0
   {
      return Err(os_err(url, "WinHttpQueryHeaders"));
   }

   let mut raw_size = 0u32;
   // SAFETY: a null buffer asks only for the size in bytes, and fails with
   // `ERROR_INSUFFICIENT_BUFFER`.
   unsafe {
      WinHttpQueryHeaders(
         req.0,
         WINHTTP_QUERY_RAW_HEADERS_CRLF,
         ptr::null(),
         ptr::null_mut(),
         &raw mut raw_size,
         ptr::null_mut(),
      );
   }
   let mut raw = vec![0u16; (raw_size as usize).div_ceil(2)];
   // SAFETY: `raw` holds `raw_size` writable bytes.
   if raw_size > 0
      && unsafe {
         WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_RAW_HEADERS_CRLF,
            ptr::null(),
            raw.as_mut_ptr().cast(),
            &raw mut raw_size,
            ptr::null_mut(),
         )
      } == 0
   {
      return Err(os_err(url, "WinHttpQueryHeaders"));
   }
   raw.truncate(raw_size as usize / 2);
   let headers: Vec<_> = String::from_utf16_lossy(&raw)
      .split("\r\n")
      .skip(1)
      .filter_map(|line| line.split_once(':'))
      .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
      .collect();

   let status = i32::try_from(status).unwrap_or(0);
   check_deadline(limits, url)?;
   if limits.is_some() && matches!(status, 301 | 302 | 303 | 307 | 308)
      && headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("location"))
   {
      // The binary reader validates the next hop itself and never uses a redirect body.
      return Ok(Response { status, headers, body: Vec::new() });
   }
   let limit = limits.map_or(LIMIT, |limits| limits.max_bytes.min(LIMIT));
   let mut body = Vec::new();
   loop {
      if let Some(limits) = limits {
         set_remaining_timeout(&req, limits, url)?;
      }
      let mut available = 0u32;
      // SAFETY: `req.0` has a received response.
      if unsafe { WinHttpQueryDataAvailable(req.0, &raw mut available) } == 0 {
         return Err(os_err(url, "WinHttpQueryDataAvailable"));
      }
      if available == 0 {
         break;
      }
      let start = body.len();
      let Some(chunk_len) = bounded_chunk(available as usize, start, limit) else {
         return Err(FetchError::TooLarge {
            url: url.to_owned(),
         });
      };
      if let Some(limits) = limits {
         set_remaining_timeout(&req, limits, url)?;
      }
      body.resize(start + chunk_len, 0);
      let mut read = 0u32;
      // SAFETY: `body[start..]` has `chunk_len` writable bytes.
      if unsafe {
         WinHttpReadData(
            req.0,
            body[start..].as_mut_ptr().cast(),
            u32::try_from(chunk_len).unwrap_or(64 << 10),
            &raw mut read,
         )
      } == 0
      {
         return Err(os_err(url, "WinHttpReadData"));
      }
      body.truncate(start + read as usize);
      if read == 0 {
         break;
      }
   }

   check_deadline(limits, url)?;
   Ok(Response {
      status,
      headers,
      body,
   })
}

fn check_deadline(limits: Option<BinaryLimits>, url: &str) -> Result<(), FetchError> {
   if limits.is_some_and(|limits| Instant::now() >= limits.deadline) {
      return Err(FetchError::Platform { url: url.to_owned(), message: "binary HTTP deadline expired".to_owned() });
   }
   Ok(())
}

fn remaining_ms(deadline: Instant, now: Instant) -> Option<i32> {
   let remaining = deadline.checked_duration_since(now)?;
   if remaining.is_zero() {
      return None;
   }
   Some(i32::try_from(remaining.as_millis().max(1)).unwrap_or(TIMEOUT_MS).min(TIMEOUT_MS))
}

fn set_remaining_timeout(handle: &Handle, limits: BinaryLimits, url: &str) -> Result<i32, FetchError> {
   let timeout = remaining_ms(limits.deadline, Instant::now()).ok_or_else(|| {
      FetchError::Platform { url: url.to_owned(), message: "binary HTTP deadline expired".to_owned() }
   })?;
   // SAFETY: the handle is a live session or request and the timeouts are positive.
   if unsafe { WinHttpSetTimeouts(handle.0, timeout, timeout, timeout, timeout) } == 0 {
      return Err(os_err(url, "WinHttpSetTimeouts"));
   }
   Ok(timeout)
}

fn bounded_chunk(available: usize, received: usize, limit: usize) -> Option<usize> {
   let len = available.min(64 << 10);
   (len <= limit.checked_sub(received)?).then_some(len)
}

#[cfg(test)]
mod tests {
   use std::time::Duration;

   use super::*;

   #[test]
   fn refuses_each_excess_chunk_before_allocating_or_reading_it() {
      assert_eq!(bounded_chunk(4, 12, 16), Some(4));
      assert_eq!(bounded_chunk(5, 12, 16), None);
      assert_eq!(bounded_chunk(1, 16, 16), None);
      assert_eq!(bounded_chunk(1, usize::MAX, 16), None);
      assert_eq!(bounded_chunk(1 << 20, 0, 1 << 20), Some(64 << 10));
   }

   #[test]
   fn slow_progress_cannot_renew_the_absolute_download_budget() {
      let deadline = Instant::now() + Duration::from_secs(60);
      assert_eq!(remaining_ms(deadline, deadline - Duration::from_secs(30)), Some(TIMEOUT_MS));
      assert_eq!(remaining_ms(deadline, deadline - Duration::from_millis(10)), Some(10));
      assert_eq!(remaining_ms(deadline, deadline - Duration::from_nanos(10)), Some(1));
      assert_eq!(remaining_ms(deadline, deadline), None);
      assert_eq!(remaining_ms(deadline, deadline + Duration::from_millis(1)), None);
   }

   #[test]
   fn winhttp_accepts_the_binary_options_before_a_request_is_sent() {
      const WINHTTP_ACCESS_TYPE_NO_PROXY: u32 = 1;
      let agent = wide("fixture");
      let host = wide("127.0.0.1");
      let verb = wide("GET");
      let path = wide("/");
      // SAFETY: strings are NUL-terminated. Handle creation does not send an HTTP request.
      unsafe {
         let session = Handle(WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_NO_PROXY, ptr::null(), ptr::null(), 0));
         assert!(!session.0.is_null());
         let limits = BinaryLimits { max_bytes: 4096, deadline: Instant::now() + Duration::from_secs(60) };
         assert_eq!(set_remaining_timeout(&session, limits, "fixture").unwrap(), TIMEOUT_MS);
         let connection = Handle(WinHttpConnect(session.0, host.as_ptr(), 443, 0));
         assert!(!connection.0.is_null());
         let request = Handle(WinHttpOpenRequest(
            connection.0, verb.as_ptr(), path.as_ptr(), ptr::null(), ptr::null(), ptr::null(), WINHTTP_FLAG_SECURE,
         ));
         assert!(!request.0.is_null());
         let timeout = set_remaining_timeout(&request, limits, "fixture").unwrap();
         let disabled = WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_AUTHENTICATION;
         assert_ne!(WinHttpSetOption(request.0, WINHTTP_OPTION_DISABLE_FEATURE, (&raw const disabled).cast(), 4), 0);
         assert_ne!(WinHttpSetOption(
            request.0, WINHTTP_OPTION_RECEIVE_RESPONSE_TIMEOUT, (&raw const timeout).cast(), 4,
         ), 0);
      }
   }
}
