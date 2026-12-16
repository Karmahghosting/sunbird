//! Validated request and confirmed result for creating a guild emoji.

use std::{io::Cursor, num::NonZeroU64};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{fetch::Response, profile_images::{GuildPlace, gif_dimensions, png_dimensions}};

pub(crate) const MAX_BYTES: usize = 256 * 1024;
const MAX_SIDE: u32 = 128;
const MAX_FRAME_PIXELS: u64 = (MAX_SIDE * MAX_SIDE) as u64;
const MAX_GIF_PIXELS: u64 = 512 * MAX_FRAME_PIXELS;
const MAX_RESPONSE: usize = 64 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format { Png, Gif }

impl Format {
   pub(crate) fn parse(text: &str) -> Option<Self> {
      match text {
         "png" => Some(Self::Png),
         "gif" => Some(Self::Gif),
         _ => None,
      }
   }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Refusal { Invalid, Permission, RateLimited, Unavailable, Stale, Busy }

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct CreatedEmoji {
   id: String,
   name: String,
   animated: bool,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum Result {
   Created { emoji: CreatedEmoji },
   Refused { reason: Refusal },
   Unconfirmed,
}

impl Result {
   pub fn refused(reason: Refusal) -> Self { Self::Refused { reason } }

   pub(crate) fn after_scope_changed(self) -> Self {
      match self {
         Self::Refused { .. } => Self::refused(Refusal::Stale),
         Self::Created { .. } | Self::Unconfirmed => Self::Unconfirmed,
      }
   }
}

pub struct GuildEmoji {
   place: GuildPlace,
   name: String,
   format: Format,
   body: Vec<u8>,
}

impl GuildEmoji {
   pub(crate) fn new(place: GuildPlace, name: String, format: Format, bytes: &[u8]) -> Option<Self> {
      if !valid_name(&name) || bytes.is_empty() || bytes.len() > MAX_BYTES {
         return None;
      }
      let mime = match format {
         Format::Png if static_png(bytes).is_some() => "png",
         Format::Gif if animated_gif(bytes).is_some() => "gif",
         _ => return None,
      };
      let image = format!("data:image/{mime};base64,{}", STANDARD.encode(bytes));
      let body = serde_json::to_vec(&json!({"name": name, "image": image})).ok()?;
      Some(Self { place, name, format, body })
   }

   pub fn place(&self) -> GuildPlace { self.place }

   pub fn path(&self) -> String { format!("/guilds/{}/emojis", self.place.guild) }

   pub fn body(&self) -> &[u8] { &self.body }

   pub fn confirm(&self, account: u64, response: Response) -> Result {
      match response.status {
         400 | 413 | 415 | 422 => return Result::refused(Refusal::Invalid),
         401 | 403 => return Result::refused(Refusal::Permission),
         404 => return Result::refused(Refusal::Unavailable),
         429 => return Result::refused(Refusal::RateLimited),
         200 | 201 => (),
         _ => return Result::Unconfirmed,
      }
      self.confirmed_emoji(account, &response.body)
         .map_or(Result::Unconfirmed, |emoji| Result::Created { emoji })
   }

   fn confirmed_emoji(&self, account: u64, bytes: &[u8]) -> Option<CreatedEmoji> {
      if bytes.len() > MAX_RESPONSE {
         return None;
      }
      let value: Value = serde_json::from_slice(bytes).ok()?;
      let id = value.get("id")?.as_str()?;
      let parsed = id.parse::<NonZeroU64>().ok()?;
      let guild = self.place.guild.to_string();
      let account = account.to_string();
      if id != parsed.to_string() || value.get("name")?.as_str()? != self.name
         || value.get("guild_id").is_some_and(|value| value.as_str() != Some(guild.as_str()))
         || value.get("user").is_some_and(|user| user.get("id").and_then(Value::as_str) != Some(account.as_str()))
      {
         return None;
      }
      let animated = value.get("animated").map_or(Some(false), Value::as_bool)?;
      (animated == (self.format == Format::Gif)).then(|| CreatedEmoji { id: id.to_owned(), name: self.name.clone(), animated })
   }
}

pub(crate) fn valid_name(name: &str) -> bool {
   (2..=32).contains(&name.len()) && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn bounded_dimensions((width, height): (u32, u32)) -> bool {
   (1..=MAX_SIDE).contains(&width) && (1..=MAX_SIDE).contains(&height)
}

fn static_png(bytes: &[u8]) -> Option<()> {
   if !bounded_dimensions(png_dimensions(bytes, true)?) {
      return None;
   }
   let mut decoder = png::Decoder::new_with_limits(Cursor::new(bytes), png::Limits { bytes: 512 * 1024 });
   decoder.set_ignore_text_chunk(true);
   decoder.set_ignore_iccp_chunk(true);
   let mut image = decoder.read_info().ok()?;
   let capacity = image.output_buffer_size()?;
   if image.info().animation_control.is_some() || capacity > usize::try_from(MAX_FRAME_PIXELS).ok()? * 8 {
      return None;
   }
   image.next_frame(&mut vec![0; capacity]).ok()?;
   image.finish().ok()
}

fn animated_gif(bytes: &[u8]) -> Option<()> {
   let dimensions = gif_dimensions(bytes)?;
   if !bounded_dimensions(dimensions) {
      return None;
   }
   (decode_gif_frames(bytes, dimensions, MAX_GIF_PIXELS, u64::MAX, usize::MAX)? >= 2).then_some(())
}

pub(crate) fn decode_gif_frames(
   bytes: &[u8], (width, height): (u32, u32), max_pixels: u64, max_centiseconds: u64, max_frames: usize,
) -> Option<usize> {
   let mut decoder = gif::DecodeOptions::new();
   decoder.check_frame_consistency(true);
   decoder.check_lzw_end_code(true);
   decoder.set_memory_limit(gif::MemoryLimit::Bytes(NonZeroU64::new(u64::from(width) * u64::from(height))?));
   let mut image = decoder.read_info(bytes).ok()?;
   if (u32::from(image.width()), u32::from(image.height())) != (width, height) {
      return None;
   }
   let global_colors = image.global_palette().map_or(0, |palette| palette.len() / 3);
   let mut frames = 0;
   let mut total_pixels = 0_u64;
   let mut total_delay = 0_u64;
   while let Some(frame) = image.read_next_frame().ok()? {
      let pixels = u64::from(frame.width) * u64::from(frame.height);
      let colors = frame.palette.as_deref().map_or(global_colors, |palette| palette.len() / 3);
      total_pixels = total_pixels.checked_add(pixels)?;
      total_delay = total_delay.checked_add(u64::from(frame.delay))?;
      if pixels == 0 || total_pixels > max_pixels || total_delay > max_centiseconds || frames >= max_frames
         || frame.buffer.len() as u64 != pixels
         || frame.buffer.iter().any(|&index| usize::from(index) >= colors)
      {
         return None;
      }
      frames += 1;
   }
   Some(frames)
}

#[cfg(test)]
mod tests {
   use super::*;

   fn png(side: u32) -> Vec<u8> {
      let mut bytes = Vec::new();
      let mut encoder = png::Encoder::new(&mut bytes, side, side);
      encoder.set_color(png::ColorType::Grayscale);
      encoder.set_depth(png::BitDepth::Eight);
      encoder.write_header().unwrap().write_image_data(&vec![128; (side * side) as usize]).unwrap();
      bytes
   }

   fn apng() -> Vec<u8> {
      let mut bytes = Vec::new();
      let mut encoder = png::Encoder::new(&mut bytes, 2, 2);
      encoder.set_color(png::ColorType::Grayscale);
      encoder.set_depth(png::BitDepth::Eight);
      encoder.set_animated(2, 0).unwrap();
      let mut frame = encoder.write_header().unwrap();
      frame.write_image_data(&[0; 4]).unwrap();
      frame.write_image_data(&[255; 4]).unwrap();
      frame.finish().unwrap();
      bytes
   }

   fn gif(frames: usize) -> Vec<u8> {
      let mut bytes = Vec::new();
      let mut encoder = gif::Encoder::new(&mut bytes, 2, 1, &[0, 0, 0, 255, 255, 255]).unwrap();
      for index in 0..frames {
         let frame = gif::Frame {
            width: 2, height: 1, delay: 5,
            buffer: std::borrow::Cow::Owned(vec![(index % 2) as u8; 2]), ..gif::Frame::default()
         };
         encoder.write_frame(&frame).unwrap();
      }
      drop(encoder);
      bytes
   }

   fn place() -> GuildPlace {
      GuildPlace { guild: 42_u64.try_into().unwrap(), channel: 43_u64.try_into().unwrap() }
   }

   fn response(status: i32, body: Value) -> Response {
      Response {
         status,
         headers: vec![("set-cookie".to_owned(), "fixture-discarded".to_owned())],
         body: serde_json::to_vec(&body).unwrap(),
      }
   }

   #[test]
   fn creates_only_the_bounded_fixed_emoji_body_for_the_exact_guild() {
      for (format, mime, bytes) in [(Format::Png, "png", png(128)), (Format::Gif, "gif", gif(2))] {
         let create = GuildEmoji::new(place(), "two_frames_42".to_owned(), format, &bytes).unwrap();
         assert_eq!(create.path(), "/guilds/42/emojis");
         assert_eq!(create.place().channel.get(), 43);
         assert_eq!(serde_json::from_slice::<Value>(create.body()).unwrap(), json!({
            "name":"two_frames_42", "image":format!("data:image/{mime};base64,{}", STANDARD.encode(bytes)),
         }));
      }
      for name in ["", "a", "a b", "a-b", "émoji", "../../emojis", &"a".repeat(33)] {
         assert!(GuildEmoji::new(place(), name.to_owned(), Format::Png, &png(1)).is_none());
      }
   }

   #[test]
   fn rejects_corruption_animation_mismatches_and_out_of_range_images() {
      let mut damaged_png = png(2);
      let marker = damaged_png.windows(4).position(|bytes| bytes == b"IDAT").unwrap();
      damaged_png[marker + 4] ^= 0x7F;
      let mut damaged_gif = gif(2);
      let descriptor = damaged_gif.iter().position(|&byte| byte == 0x2C).unwrap();
      damaged_gif[descriptor + 12] = 0xFF;
      for (format, input) in [
         (Format::Png, png(129)), (Format::Png, damaged_png), (Format::Png, gif(2)), (Format::Png, apng()),
         (Format::Gif, gif(1)), (Format::Gif, png(2)), (Format::Gif, damaged_gif),
         (Format::Png, vec![0_u8; MAX_BYTES + 1]),
      ] {
         assert!(GuildEmoji::new(place(), "valid".to_owned(), format, &input).is_none());
      }
   }

   #[test]
   fn confirms_only_matching_emoji_metadata_and_never_treats_uncertainty_as_a_refusal() {
      let request = GuildEmoji::new(place(), "valid".to_owned(), Format::Gif, &gif(2)).unwrap();
      let projected = |status, body| request.confirm(44, response(status, body));
      let expected = json!({"id":"55", "name":"valid", "animated":true});
      let created = projected(201, json!({"id":"55", "name":"valid", "animated":true,
         "guild_id":"42", "user":{"id":"44", "email":"fixture@example.invalid"}, "roles":["1"]}));
      assert_eq!(serde_json::to_value(&created).unwrap(), json!({"status":"created","emoji":expected}));
      assert_eq!(created.after_scope_changed(), Result::Unconfirmed);
      for (status, body) in [
         (500, expected.clone()), (302, expected.clone()), (201, json!({"id":"55", "name":"other", "animated":true})),
         (201, json!({"id":"55", "name":"valid", "animated":true, "guild_id":"43"})),
         (201, json!({"id":"55", "name":"valid", "animated":true, "user":{"id":"43"}})),
         (201, json!({"id":"055", "name":"valid", "animated":true})),
         (201, json!({"id":"55", "name":"valid", "animated":false})),
         (201, json!({"id":"55", "name":"valid"})),
      ] {
         assert_eq!(projected(status, body), Result::Unconfirmed);
      }
      for (status, reason) in [(400, Refusal::Invalid), (403, Refusal::Permission), (404, Refusal::Unavailable), (429, Refusal::RateLimited)] {
         assert_eq!(projected(status, json!({"name":"never exposed"})), Result::refused(reason));
      }
      let static_request = GuildEmoji::new(place(), "valid".to_owned(), Format::Png, &png(2)).unwrap();
      assert!(matches!(static_request.confirm(44, response(201, json!({"id":"55", "name":"valid"}))), Result::Created { .. }));
      assert_eq!(static_request.confirm(44, response(201, expected)), Result::Unconfirmed);
   }
}
