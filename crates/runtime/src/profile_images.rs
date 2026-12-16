//! Validated image data for the current user's profile update.

use std::num::NonZeroU64;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::fetch::Response;

pub const PATH: &str = "/users/@me";
pub(crate) const MAX_BODY_BYTES: usize = 256 * 1024;
const MAX_IMAGE_BYTES: usize = 190 * 1024;
const MAX_DIMENSION: u32 = 4096;
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

#[derive(Serialize)]
struct Fields {
   #[serde(skip_serializing_if = "Option::is_none")]
   avatar: Option<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   banner: Option<String>,
}

pub struct ProfileImages {
   body: Vec<u8>,
   avatar: bool,
   banner: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct GuildPlace {
   pub guild: NonZeroU64,
   pub channel: NonZeroU64,
}

#[derive(Default, Serialize)]
pub(crate) struct GuildFields {
   #[serde(skip_serializing_if = "Option::is_none")]
   pub(crate) nick: Option<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub(crate) bio: Option<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub(crate) avatar: Option<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub(crate) banner: Option<String>,
}

pub struct GuildProfile {
   place: GuildPlace,
   body: Vec<u8>,
   requested: [bool; 4],
}

impl GuildProfile {
   pub(crate) fn new(place: GuildPlace, fields: GuildFields) -> Option<Self> {
      let requested = [fields.nick.is_some(), fields.bio.is_some(), fields.avatar.is_some(), fields.banner.is_some()];
      if !requested.into_iter().any(|field| field)
         || fields.nick.as_deref().is_some_and(|text| !valid_guild_text(text, false))
         || fields.bio.as_deref().is_some_and(|text| !valid_guild_text(text, true))
         || fields.avatar.iter().chain(&fields.banner).any(|image| !valid_data_uri(image))
      {
         return None;
      }
      let body = serde_json::to_vec(&fields).ok()?;
      (body.len() <= MAX_BODY_BYTES).then_some(Self { place, body, requested })
   }

   pub fn place(&self) -> GuildPlace { self.place }

   pub fn path(&self) -> String { format!("/guilds/{}/members/@me", self.place.guild) }

   pub fn body(&self) -> &[u8] { &self.body }

   pub fn contains_images(&self) -> bool { self.requested[2] || self.requested[3] }

   pub(crate) fn project(&self, account: u64, response: Response) -> Option<Response> {
      let status = response.status;
      if (400..600).contains(&status) {
         return Some(Response { status, headers: Vec::new(), body: b"{}".to_vec() });
      }
      if status != 200 || response.body.len() > MAX_RESPONSE_BYTES {
         return None;
      }
      let value: Value = serde_json::from_slice(&response.body).ok()?;
      let member = value.as_object()?;
      let mut result = Map::new();
      if let Some(user) = member.get("user") {
         let id = user.get("id")?.as_str()?;
         if id != account.to_string() {
            return None;
         }
         result.insert("user".to_owned(), serde_json::json!({"id":id}));
      }
      if let Some(guild) = member.get("guild_id") {
         if guild.as_str()? != self.place.guild.to_string() {
            return None;
         }
         result.insert("guild_id".to_owned(), guild.clone());
      }
      if member.get("pending").is_some_and(|pending| !matches!(pending, Value::Bool(false) | Value::Null)) {
         return None;
      }
      for (field, requested) in ["nick", "bio", "avatar", "banner"].into_iter().zip(self.requested) {
         if !requested {
            continue;
         }
         let Some(text) = member.get(field).and_then(Value::as_str) else { continue };
         if match field {
            "nick" => valid_guild_text(text, false),
            "bio" => valid_guild_text(text, true),
            _ => image_hash(text),
         } {
            result.insert(field.to_owned(), Value::String(text.to_owned()));
         }
      }
      Some(Response { status, headers: Vec::new(), body: serde_json::to_vec(&result).ok()? })
   }
}

fn valid_guild_text(text: &str, bio: bool) -> bool {
   let max = if bio { 190 } else { 32 };
   !text.trim().is_empty() && text.len() <= max * 3 && text.encode_utf16().count() <= max
      && text.chars().all(|c| {
         (bio && matches!(c, '\n' | '\t')) || (!c.is_control() && !matches!(c,
            '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
         ))
      })
}

impl ProfileImages {
   pub(crate) fn new(avatar: Option<String>, banner: Option<String>) -> Option<Self> {
      if avatar.is_none() && banner.is_none()
         || avatar.iter().chain(&banner).any(|image| !valid_data_uri(image))
      {
         return None;
      }
      let fields = Fields { avatar, banner };
      let body = serde_json::to_vec(&fields).ok()?;
      (body.len() <= MAX_BODY_BYTES).then_some(Self {
         body, avatar: fields.avatar.is_some(), banner: fields.banner.is_some(),
      })
   }

   pub fn body(&self) -> &[u8] {
      &self.body
   }

   pub(crate) fn project(&self, account: u64, response: Response) -> Option<Response> {
      let status = response.status;
      let body = if (400..600).contains(&status) {
         b"{}".to_vec()
      } else {
         if !(200..300).contains(&status) || response.body.len() > MAX_RESPONSE_BYTES {
            return None;
         }
         let value: Value = serde_json::from_slice(&response.body).ok()?;
         let id = value.get("id")?.as_str()?;
         if id != account.to_string() {
            return None;
         }
         let mut result = Map::new();
         result.insert("id".to_owned(), Value::String(id.to_owned()));
         for (field, requested) in [("avatar", self.avatar), ("banner", self.banner)] {
            match value.get(field) {
               Some(Value::String(hash)) if image_hash(hash) => {
                  result.insert(field.to_owned(), Value::String(hash.clone()));
               },
               _ if requested => return None,
               Some(Value::Null) => { result.insert(field.to_owned(), Value::Null); },
               _ => (),
            }
         }
         serde_json::to_vec(&result).ok()?
      };
      Some(Response { status, headers: Vec::new(), body })
   }
}

fn image_hash(hash: &str) -> bool {
   let hash = hash.strip_prefix("a_").unwrap_or(hash);
   hash.len() == 32 && hash.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn valid_data_uri(uri: &str) -> bool {
   let Some((kind, encoded)) = uri.split_once(',') else { return false };
   if encoded.is_empty() || encoded.len() > MAX_IMAGE_BYTES.div_ceil(3) * 4 {
      return false;
   }
   let dimensions: fn(&[u8]) -> Option<(u32, u32)> = match kind {
      "data:image/png;base64" => |bytes| png_dimensions(bytes, false),
      "data:image/gif;base64" => gif_dimensions,
      "data:image/jpeg;base64" => jpeg_dimensions,
      _ => return false,
   };
   STANDARD.decode(encoded).ok().filter(|bytes| bytes.len() <= MAX_IMAGE_BYTES)
      .and_then(|bytes| dimensions(&bytes))
      .is_some_and(|(width, height)| (1..=MAX_DIMENSION).contains(&width) && (1..=MAX_DIMENSION).contains(&height))
}

pub(crate) fn png_dimensions(bytes: &[u8], strict_static: bool) -> Option<(u32, u32)> {
   let policy = if strict_static { PngPolicy::Static } else { PngPolicy::Profile };
   inspect_png(bytes, policy).map(|(dimensions, _)| dimensions)
}

pub(crate) fn apng_dimensions(bytes: &[u8]) -> Option<((u32, u32), u32)> {
   let (dimensions, frames) = inspect_png(bytes, PngPolicy::Animated)?;
   Some((dimensions, frames?))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PngPolicy { Profile, Static, Animated }

fn inspect_png(bytes: &[u8], policy: PngPolicy) -> Option<((u32, u32), Option<u32>)> {
   let mut rest = bytes.strip_prefix(b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR")?;
   let width = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?);
   let height = u32::from_be_bytes(rest.get(4..8)?.try_into().ok()?);
   if policy != PngPolicy::Profile && crc32fast::hash(bytes.get(12..29)?) != u32::from_be_bytes(bytes.get(29..33)?.try_into().ok()?) {
      return None;
   }
   rest = rest.get(17..)?;
   let mut image_data = false;
   let mut seen_idat = false;
   let mut animation = None;
   let mut frame_controls = 0_u32;
   let mut sequence = 0_u32;
   while let Some(header) = rest.get(..8) {
      let length = usize::try_from(u32::from_be_bytes(header[..4].try_into().ok()?)).ok()?;
      let end = length.checked_add(12)?;
      let next = rest.get(end..)?;
      if policy != PngPolicy::Profile && crc32fast::hash(&rest[4..end - 4]) != u32::from_be_bytes(rest[end - 4..end].try_into().ok()?) {
         return None;
      }
      match &header[4..] {
         b"IEND" => return (image_data && rest == b"\0\0\0\0IEND\xae\x42\x60\x82"
            && (policy != PngPolicy::Animated || animation == Some(frame_controls)))
            .then_some(((width, height), animation)),
         b"IDAT" => {
            seen_idat = true;
            image_data |= length != 0;
         },
         b"IHDR" => return None,
         b"acTL" | b"fcTL" | b"fdAT" if policy == PngPolicy::Static => return None,
         b"acTL" if policy == PngPolicy::Animated => {
            if animation.is_some() || seen_idat || length != 8 {
               return None;
            }
            let frames = u32::from_be_bytes(rest.get(8..12)?.try_into().ok()?);
            if frames == 0 {
               return None;
            }
            animation = Some(frames);
         },
         chunk @ (b"fcTL" | b"fdAT") if policy == PngPolicy::Animated => {
            let frames = animation?;
            if length < 4 || u32::from_be_bytes(rest.get(8..12)?.try_into().ok()?) != sequence {
               return None;
            }
            sequence = sequence.checked_add(1)?;
            if chunk == b"fcTL" {
               frame_controls = frame_controls.checked_add(1)?;
               if length != 26 || frame_controls > frames {
                  return None;
               }
            } else if !seen_idat || frame_controls == 0 {
               return None;
            }
         },
         _ => (),
      }
      rest = next;
   }
   None
}

pub(crate) fn gif_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
   if !(bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
      return None;
   }
   let size = gif_size(bytes.get(6..10)?)?;
   let mut rest = bytes.get(13 + gif_palette_length(*bytes.get(10)?)..)?;
   let mut has_frame = false;
   loop {
      let (&kind, block) = rest.split_first()?;
      match kind {
         0x3B => return (has_frame && block.is_empty()).then_some(size),
         0x21 => rest = gif_sub_blocks(block.get(1..)?)?,
         0x2C => {
            let (width, height) = gif_size(block.get(4..8)?)?;
            if !(1..=MAX_DIMENSION).contains(&width) || !(1..=MAX_DIMENSION).contains(&height) {
               return None;
            }
            let data = block.get(9 + gif_palette_length(*block.get(8)?)..)?;
            let (&code_size, frames) = data.split_first()?;
            if !(2..=8).contains(&code_size) || frames.first().copied()? == 0 {
               return None;
            }
            rest = gif_sub_blocks(frames)?;
            has_frame = true;
         },
         _ => return None,
      }
   }
}

fn gif_size(bytes: &[u8]) -> Option<(u32, u32)> {
   Some((u16::from_le_bytes(bytes.get(..2)?.try_into().ok()?).into(), u16::from_le_bytes(bytes.get(2..4)?.try_into().ok()?).into()))
}

fn gif_palette_length(flags: u8) -> usize {
   if flags & 0x80 != 0 { 3 * (2 << (flags & 7)) } else { 0 }
}

fn gif_sub_blocks(mut rest: &[u8]) -> Option<&[u8]> {
   loop {
      let (&length, next) = rest.split_first()?;
      if length == 0 {
         return Some(next);
      }
      rest = next.get(usize::from(length)..)?;
   }
}

fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
   let mut rest = bytes.strip_prefix(b"\xff\xd8")?.strip_suffix(b"\xff\xd9")?;
   let mut size = None;
   while rest.first() == Some(&0xff) {
      let marker = rest.iter().position(|&byte| byte != 0xff)?;
      let kind = rest[marker];
      rest = rest.get(marker + 1..)?;
      let length = usize::from(u16::from_be_bytes(rest.get(..2)?.try_into().ok()?));
      let segment = rest.get(2..length)?;
      if kind == 0xda {
         let components = usize::from(*segment.first()?);
         return (components != 0 && length == 6 + 2 * components && rest.len() > length).then_some(size).flatten();
      }
      if matches!(kind, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
         let height = u16::from_be_bytes(segment.get(1..3)?.try_into().ok()?);
         let width = u16::from_be_bytes(segment.get(3..5)?.try_into().ok()?);
         let components = usize::from(*segment.get(5)?);
         if components == 0 || length != 8 + 3 * components || size.is_some() {
            return None;
         }
         size = Some((width.into(), height.into()));
      }
      rest = rest.get(length..)?;
   }
   None
}

#[cfg(test)]
mod tests {
   use serde_json::json;

   use super::*;

   const PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aNS0AAAAASUVORK5CYII=";
   const GIF: &str = "data:image/gif;base64,R0lGODlhAQABAIEAAP8AAAAAAAAAAAAAACH/C05FVFNDQVBFMi4wAwEAAAAh+QQACgAAACwAAAAAAQABAAAIBAABBAQAIfkEAQoAAQAsAAAAAAEAAQCBAAD/AAAAAAAAAAAACAQAAQQEADs=";
   const JPEG: &str = "data:image/jpeg;base64,/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAgGBgcGBQgHBwcJCQgKDBQNDAsLDBkSEw8UHRofHh0aHBwgJC4nICIsIxwcKDcpLDAxNDQ0Hyc5PTgyPC4zNDL/wAALCAABAAEBAREA/8QAHwAAAQUBAQEBAQEAAAAAAAAAAAECAwQFBgcICQoL/8QAtRAAAgEDAwIEAwUFBAQAAAF9AQIDAAQRBRIhMUEGE1FhByJxFDKBkaEII0KxwRVS0fAkM2JyggkKFhcYGRolJicoKSo0NTY3ODk6Q0RFRkdISUpTVFVWV1hZWmNkZWZnaGlqc3R1dnd4eXqDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uHi4+Tl5ufo6erx8vP09fb3+Pn6/9oACAEBAAA/APn+v//Z";
   const JPEG_HEADER: &[u8] = b"\xff\xd8\xff\xc0\x00\x0b\x08\x00\x01\x00\x01\x01\x01\x11\x00\xff\xda\x00\x08\x01\x01\x00\x00\x3f\x00\x01\xff\xd9";
   const HASH: &str = "0123456789abcdef0123456789abcdef";

   fn guild_place() -> GuildPlace {
      GuildPlace { guild: NonZeroU64::new(72).unwrap(), channel: NonZeroU64::new(73).unwrap() }
   }

   fn data_url(kind: &str, bytes: &[u8]) -> String {
      format!("data:image/{kind};base64,{}", STANDARD.encode(bytes))
   }

   fn response(status: i32, body: Value) -> Response {
      Response {
         status,
         headers: vec![("set-cookie".to_owned(), "fixture-discarded".to_owned())],
         body: serde_json::to_vec(&body).unwrap(),
      }
   }

   #[test]
   fn serializes_only_one_or_two_canonical_supported_profile_images() {
      for avatar in [PNG, GIF, JPEG] {
         let request = ProfileImages::new(Some(avatar.to_owned()), None).unwrap();
         assert_eq!(serde_json::from_slice::<Value>(request.body()).unwrap(), json!({"avatar": avatar}));
      }
      let request = ProfileImages::new(Some(JPEG.to_owned()), Some(GIF.to_owned())).unwrap();
      assert_eq!(serde_json::from_slice::<Value>(request.body()).unwrap(), json!({"avatar": JPEG, "banner": GIF}));
      let request = ProfileImages::new(None, Some(PNG.to_owned())).unwrap();
      assert_eq!(serde_json::from_slice::<Value>(request.body()).unwrap(), json!({"banner": PNG}));
      assert!(ProfileImages::new(None, None).is_none());
   }

   #[test]
   fn rejects_noncanonical_wrong_type_truncated_oversize_or_impossible_images() {
      let mut gif = STANDARD.decode(GIF.split_once(',').unwrap().1).unwrap();
      let mut wide_jpeg = JPEG_HEADER.to_vec();
      wide_jpeg[9..11].copy_from_slice(&4097_u16.to_be_bytes());
      let mut zero_png = STANDARD.decode(PNG.split_once(',').unwrap().1).unwrap();
      zero_png[16..20].fill(0);
      for image in [
         String::new(),
         PNG.replace("image/png", "image/svg+xml"),
         GIF.replace("image/gif", "image/png"),
         GIF.replace("ADs=", "ADt="),
         GIF.trim_end_matches('=').to_owned(),
         PNG.replace("base64,", "base64,\n"),
         data_url("jpeg", &JPEG_HEADER[..JPEG_HEADER.len() - 3]),
         data_url("jpeg", &wide_jpeg),
         data_url("png", &zero_png),
      ] {
         assert!(ProfileImages::new(Some(image), None).is_none());
      }
      assert_eq!(gif.pop(), Some(b';'));
      gif.extend_from_slice(b"\x21\xFE");
      let comment_block = [vec![255], vec![b'a'; 255]].concat();
      for _ in 0..424 {
         gif.extend_from_slice(&comment_block);
      }
      gif.extend_from_slice(b"\0;");
      let large = data_url("gif", &gif);
      assert!(ProfileImages::new(Some(large.clone()), None).is_some());
      assert!(ProfileImages::new(Some(large.clone()), Some(large)).is_none());
      gif.truncate(gif.len() - 2);
      for _ in 0..341 {
         gif.extend_from_slice(&comment_block);
      }
      gif.extend_from_slice(b"\0;");
      assert!(ProfileImages::new(Some(data_url("gif", &gif)), None).is_none());
   }

   #[test]
   fn only_confirms_the_expected_account_and_requested_image_hashes() {
      let request = ProfileImages::new(Some(PNG.to_owned()), None).unwrap();
      let expected = json!({"id":"42", "avatar":HASH, "banner":null});
      let projected = request.project(42, response(200, json!({
         "id":"42", "avatar":HASH, "banner":null, "email":"fixture@example.invalid", "token":"fixture",
      }))).unwrap();
      assert_eq!(serde_json::from_slice::<Value>(&projected.body).unwrap(), expected);
      assert!(projected.headers.is_empty());
      for (status, body) in [
         (302, expected.clone()),
         (200, json!({"id":"43", "avatar":HASH})),
         (200, json!({"id":42, "avatar":HASH})),
         (200, json!({"id":"42", "banner":HASH})),
         (200, json!({"id":"42", "avatar":null})),
         (200, json!({"id":"42", "avatar":"https://example.invalid"})),
         (200, json!({"id":"42", "avatar":HASH, "excess":"x".repeat(MAX_RESPONSE_BYTES)})),
      ] {
         assert!(request.project(42, response(status, body)).is_none());
      }
      let animated = format!("a_{HASH}");
      let request = ProfileImages::new(None, Some(GIF.to_owned())).unwrap();
      assert!(request.project(42, response(200, json!({"id":"42", "banner":animated}))).is_some());
      let refused = request.project(42, response(429, json!({"details":"fixture"}))).unwrap();
      assert_eq!(refused.status, 429);
      assert_eq!(refused.body, b"{}");
      assert!(refused.headers.is_empty());
   }

   #[test]
   fn guild_profile_keeps_the_endpoint_and_validates_each_field() {
      let bio = "bonjour\n👋\tCoding";
      let fields = GuildFields { nick: Some("Renée".to_owned()), bio: Some(bio.to_owned()), avatar: Some(PNG.to_owned()), banner: Some(GIF.to_owned()) };
      let request = GuildProfile::new(guild_place(), fields).unwrap();
      assert_eq!(request.path(), "/guilds/72/members/@me");
      assert_eq!(request.place().channel.get(), 73);
      assert_eq!(serde_json::from_slice::<Value>(request.body()).unwrap(), json!({
         "nick":"Renée", "bio":bio, "avatar":PNG, "banner":GIF,
      }));
      assert!(GuildProfile::new(guild_place(), GuildFields::default()).is_none());
      assert!(valid_guild_text(&"😀".repeat(16), false));
      assert!(!valid_guild_text(&"😀".repeat(17), false));
      assert!(valid_guild_text(&"a".repeat(190), true));
      assert!(!valid_guild_text(&"a".repeat(191), true));
      for text in [" \t\n", "\u{061c}bio", "nick\u{008f}", "nick\rline", "nick\u{2029}", "nick\u{2069}"] {
         assert!(!valid_guild_text(text, true), "{text:?}");
      }
      assert!(!valid_guild_text("nick\nline", false));
      let fields = GuildFields { nick: Some("valid".to_owned()), banner: Some("https://example.invalid".to_owned()), ..GuildFields::default() };
      assert!(GuildProfile::new(guild_place(), fields).is_none());
   }

   #[test]
   fn guild_profile_projects_only_confirmed_requested_fields_and_present_matching_ids() {
      let fields = GuildFields { nick: Some("Renée".to_owned()), avatar: Some(PNG.to_owned()), ..GuildFields::default() };
      let request = GuildProfile::new(guild_place(), fields).unwrap();
      let projected = |status, body| request.project(42, response(status, body));
      let allowed = projected(200, json!({"user":{"id":"42","email":"fixture@example.invalid"}, "guild_id":"72",
         "nick":"Renée", "bio":"unrequested", "avatar":HASH, "roles":["1"], "pending":false})).unwrap();
      assert_eq!(serde_json::from_slice::<Value>(&allowed.body).unwrap(), json!({"user":{"id":"42"},"guild_id":"72","nick":"Renée","avatar":HASH}));
      assert!(allowed.headers.is_empty());
      let partial = projected(200, json!({"nick":"Renée", "avatar":"invalid"})).unwrap();
      assert_eq!(serde_json::from_slice::<Value>(&partial.body).unwrap(), json!({"nick":"Renée"}));
      for body in [json!({"guild_id":"73"}), json!({"user":{"id":"43"}}), json!({"user":null}), json!({"pending":true}), json!([])] {
         assert!(projected(200, body).is_none());
      }
      for status in [403, 429] {
         let refused = projected(status, json!({"fixture":"private"})).unwrap();
         assert_eq!(refused.status, status);
         assert_eq!(refused.body, b"{}");
         assert!(refused.headers.is_empty());
      }
      assert!(projected(302, json!({"role":"private"})).is_none());
   }
}
