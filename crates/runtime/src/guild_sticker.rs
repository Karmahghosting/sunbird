//! Validated in-memory multipart creation for a selected guild's sticker.

use std::{collections::BTreeMap, io::{Cursor, Write as _}, num::NonZeroU64, time::Instant};

use serde::Serialize;
use serde_json::Value;

use crate::{
   fetch::Response,
   guild_emoji::{Refusal, decode_gif_frames},
   profile_images::{GuildPlace, apng_dimensions, gif_dimensions, png_dimensions},
};

pub(crate) const MAX_BYTES: usize = 512 * 1024;
pub(crate) const MAX_REMAINING_MS: u64 = 30_000;
const SIDE: u32 = 320;
const FRAME_PIXELS: usize = (SIDE * SIDE) as usize;
const MAX_FRAMES: usize = 1024;
const MAX_PIXELS: u64 = 64_000_000;
const MAX_DURATION_NS: u64 = 5_000_000_000;
const MAX_RESPONSE: usize = 64 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Format { Png, Apng, Gif }

impl Format {
   pub(crate) fn parse(text: &str) -> Option<Self> {
      match text {
         "png" => Some(Self::Png),
         "apng" => Some(Self::Apng),
         "gif" => Some(Self::Gif),
         _ => None,
      }
   }

   fn discord_type(self) -> u64 {
      match self { Self::Png => 1, Self::Apng => 2, Self::Gif => 4 }
   }

   fn file(self) -> (&'static str, &'static str) {
      match self {
         Self::Png | Self::Apng => ("sticker.png", "image/png"),
         Self::Gif => ("sticker.gif", "image/gif"),
      }
   }

   fn validates(self, bytes: &[u8]) -> bool {
      match self {
         Self::Png => png_dimensions(bytes, true) == Some((SIDE, SIDE)) && decode_png(bytes, None).is_some(),
         Self::Apng => apng_dimensions(bytes).is_some_and(|(dimensions, frames)| {
            dimensions == (SIDE, SIDE) && decode_png(bytes, Some(frames)).is_some()
         }),
         Self::Gif => gif_dimensions(bytes) == Some((SIDE, SIDE))
            && decode_gif_frames(bytes, (SIDE, SIDE), MAX_PIXELS, 500, MAX_FRAMES).is_some_and(|frames| frames != 0),
      }
   }
}

#[derive(Serialize)]
pub struct CreatedSticker {
   id: String,
   name: String,
   format: Format,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum Result {
   Created { sticker: CreatedSticker },
   Refused { reason: Refusal },
   Unconfirmed,
}

impl Result {
   pub fn refused(reason: Refusal) -> Self { Self::Refused { reason } }

   pub(crate) fn after_scope_changed(&self) -> Self {
      if matches!(self, Self::Refused { .. }) { Self::refused(Refusal::Stale) } else { Self::Unconfirmed }
   }
}

pub(crate) struct StickerInput {
   pub(crate) name: String,
   pub(crate) description: String,
   pub(crate) tags: String,
   pub(crate) format: Format,
}

impl StickerInput {
   pub(crate) fn text_is_valid(&self) -> bool {
      valid_text(&self.name, 2, 30) && (self.description.is_empty() || valid_text(&self.description, 2, 100))
         && valid_text(&self.tags, 1, 200)
   }
}

pub struct GuildSticker {
   place: GuildPlace,
   deadline: Instant,
   name: String,
   format: Format,
   boundary: String,
   body: Vec<u8>,
}

impl GuildSticker {
   pub(crate) fn new(place: GuildPlace, deadline: Instant, input: StickerInput, bytes: &[u8]) -> Option<Self> {
      if !input.text_is_valid() || bytes.len() > MAX_BYTES || !input.format.validates(bytes) {
         return None;
      }
      // The boundary is generated on the host. A collision never becomes an extra part.
      let boundary = format!("SunbirdSticker{}", crate::remote::random_token());
      let body = multipart(&boundary, &input, bytes)?;
      Some(Self { place, deadline, name: input.name, format: input.format, boundary, body })
   }

   pub fn place(&self) -> GuildPlace { self.place }

   pub fn deadline(&self) -> Instant { self.deadline }

   pub fn path(&self) -> String { format!("/guilds/{}/stickers", self.place.guild) }

   pub fn content_type(&self) -> String { format!("multipart/form-data; boundary={}", self.boundary) }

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
      self.confirmed_sticker(account, &response.body)
         .map_or(Result::Unconfirmed, |sticker| Result::Created { sticker })
   }

   fn confirmed_sticker(&self, account: u64, bytes: &[u8]) -> Option<CreatedSticker> {
      if bytes.len() > MAX_RESPONSE {
         return None;
      }
      let value: Value = serde_json::from_slice(bytes).ok()?;
      let id = value.get("id")?.as_str()?;
      let parsed = id.parse::<NonZeroU64>().ok()?;
      let guild = self.place.guild.to_string();
      let account = account.to_string();
      if id != parsed.to_string() || value.get("name")?.as_str()? != self.name
         || value.get("format_type")?.as_u64()? != self.format.discord_type() || value.get("type")?.as_u64()? != 2
         || value.get("guild_id").is_some_and(|value| value.as_str() != Some(guild.as_str()))
         || value.get("user").is_some_and(|user| user.get("id").and_then(Value::as_str) != Some(account.as_str()))
      {
         return None;
      }
      Some(CreatedSticker { id: id.to_owned(), name: self.name.clone(), format: self.format })
   }
}

fn valid_text(text: &str, min: usize, max: usize) -> bool {
   text.len() <= max * 3 && text == text.trim() && (min..=max).contains(&text.encode_utf16().count())
      && text.chars().all(|c| !c.is_control() && !matches!(c,
         '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
      ))
}

fn multipart(boundary: &str, input: &StickerInput, file: &[u8]) -> Option<Vec<u8>> {
   if boundary.is_empty() || boundary.len() > 70 || !boundary.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
      return None;
   }
   let fields = [("name", &input.name), ("description", &input.description), ("tags", &input.tags)];
   let delimiter = format!("--{boundary}");
   if file.windows(delimiter.len()).any(|window| window == delimiter.as_bytes())
      || fields.iter().any(|(_, value)| value.contains(&delimiter))
   {
      return None;
   }
   let mut body = Vec::with_capacity(file.len() + 1536);
   for (name, value) in fields {
      write!(body, "{delimiter}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").ok()?;
   }
   let (filename, mime) = input.format.file();
   write!(body, "{delimiter}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: {mime}\r\n\r\n").ok()?;
   body.extend_from_slice(file);
   write!(body, "\r\n{delimiter}--\r\n").ok()?;
   Some(body)
}

fn decode_png(bytes: &[u8], frames: Option<u32>) -> Option<()> {
   let mut decoder = png::Decoder::new_with_limits(Cursor::new(bytes), png::Limits { bytes: 4 * 1024 * 1024 });
   decoder.set_ignore_text_chunk(true);
   decoder.set_ignore_iccp_chunk(true);
   let mut reader = decoder.read_info().ok()?;
   if reader.info().animation_control.as_ref().map(|control| control.num_frames) != frames {
      return None;
   }
   let fallback = frames.is_some() && reader.info().frame_control.is_none();
   let total_frames = usize::try_from(frames.unwrap_or(1)).ok()?.checked_add(usize::from(fallback))?;
   let capacity = reader.output_buffer_size()?;
   if !(1..=MAX_FRAMES).contains(&total_frames) || capacity > FRAME_PIXELS * 8 {
      return None;
   }
   let mut pixels = vec![0; capacity];
   let mut decoded_pixels = 0_u64;
   let mut delays = BTreeMap::<u16, u64>::new();
   for frame in 0..total_frames {
      let decoded = reader.next_frame(&mut pixels).ok()?;
      if !(1..=SIDE).contains(&decoded.width) || !(1..=SIDE).contains(&decoded.height) {
         return None;
      }
      decoded_pixels = decoded_pixels.checked_add(u64::from(decoded.width) * u64::from(decoded.height))?;
      if decoded_pixels > MAX_PIXELS {
         return None;
      }
      if frames.is_some() && !(fallback && frame == 0) {
         let control = reader.info().frame_control.as_ref()?;
         let denominator = if control.delay_den == 0 { 100 } else { control.delay_den };
         *delays.entry(denominator).or_default() += u64::from(control.delay_num);
      }
   }
   let duration = delays.into_iter().try_fold(0_u64, |total, (denominator, ticks)| {
      total.checked_add((ticks * 1_000_000_000).div_ceil(u64::from(denominator)))
   })?;
   (duration <= MAX_DURATION_NS).then_some(())?;
   reader.finish().ok()
}

#[cfg(test)]
pub(crate) mod tests {
   use std::{borrow::Cow, time::Duration};

   use serde_json::json;

   use super::*;

   pub(crate) fn png_sticker(side: u32) -> Vec<u8> {
      let mut bytes = Vec::new();
      let mut encoder = png::Encoder::new(&mut bytes, side, side);
      encoder.set_color(png::ColorType::Grayscale);
      encoder.set_depth(png::BitDepth::Eight);
      let mut writer = encoder.write_header().unwrap();
      writer.write_image_data(&vec![128; (side * side) as usize]).unwrap();
      writer.finish().unwrap();
      bytes
   }

   fn apng(frames: u32, ticks: u16, denominator: u16, fallback: bool) -> Vec<u8> {
      let mut bytes = Vec::new();
      let mut encoder = png::Encoder::new(&mut bytes, SIDE, SIDE);
      encoder.set_color(png::ColorType::Grayscale);
      encoder.set_depth(png::BitDepth::Eight);
      encoder.set_animated(frames, 0).unwrap();
      encoder.set_sep_def_img(fallback).unwrap();
      encoder.set_frame_delay(ticks, denominator).unwrap();
      let mut writer = encoder.write_header().unwrap();
      writer.write_image_data(&vec![128; FRAME_PIXELS]).unwrap();
      writer.set_frame_dimension(1, 1).unwrap();
      for _ in 1..frames + u32::from(fallback) {
         writer.write_image_data(&[127]).unwrap();
      }
      writer.finish().unwrap();
      bytes
   }

   fn gif(delays: &[u16]) -> Vec<u8> {
      let mut bytes = Vec::new();
      let mut encoder = gif::Encoder::new(&mut bytes, SIDE as u16, SIDE as u16, &[0, 0, 0, 255, 255, 255]).unwrap();
      for &delay in delays {
         let frame = gif::Frame { width: 1, height: 1, delay, buffer: Cow::Borrowed(&[1]), ..gif::Frame::default() };
         encoder.write_frame(&frame).unwrap();
      }
      drop(encoder);
      bytes
   }

   fn place() -> GuildPlace {
      GuildPlace { guild: 72_u64.try_into().unwrap(), channel: 73_u64.try_into().unwrap() }
   }

   fn input(format: Format) -> StickerInput {
      StickerInput { name: "Salut Noël".to_owned(), description: "Un sticker".to_owned(), tags: "👋".to_owned(), format }
   }

   fn response(status: i32, body: Value) -> Response {
      Response { status, headers: vec![ ("set-cookie".to_owned(), "fixture-discarded".to_owned()) ], body: serde_json::to_vec(&body).unwrap() }
   }

   #[test]
   fn sticker_dimensions_formats_and_animation_timing_are_bounded() {
      assert!(Format::Png.validates(&png_sticker(320)));
      assert!(!Format::Png.validates(&png_sticker(319)));
      assert!(!Format::Png.validates(&png_sticker(321)));
      assert!(!Format::Png.validates(&apng(2, 1, 60, false)));
      assert!(!Format::Apng.validates(&png_sticker(320)));
      assert!(Format::Apng.validates(&apng(300, 1, 60, false)));
      assert!(!Format::Apng.validates(&apng(301, 1, 60, false)));
      assert!(Format::Apng.validates(&apng(2, 250, 0, true)));
      assert!(!Format::Apng.validates(&apng(2, 251, 0, true)));
      assert!(Format::Gif.validates(&gif(&[250, 250])));
      assert!(!Format::Gif.validates(&gif(&[251, 250])));
      let mut bad = apng(2, 1, 60, false);
      let chunk = bad.windows(4).position(|bytes| bytes == b"fcTL").unwrap();
      bad[chunk + 4..chunk + 8].fill(0xff);
      let crc = crc32fast::hash(&bad[chunk..chunk + 30]);
      bad[chunk + 30..chunk + 34].copy_from_slice(&crc.to_be_bytes());
      assert!(!Format::Apng.validates(&bad));
      assert!(GuildSticker::new(place(), Instant::now(), input(Format::Png), &vec![0; MAX_BYTES + 1]).is_none());
   }

   #[test]
   fn multipart_contains_only_immutable_form_names_and_bounded_utf8_values() {
      let good = input(Format::Apng);
      let binary = b"\x00\xff\x01";
      let body = multipart("Boundary123", &good, binary).unwrap();
      let expected = [
         "--Boundary123\r\nContent-Disposition: form-data; name=\"name\"\r\n\r\nSalut Noël\r\n".as_bytes(),
         b"--Boundary123\r\nContent-Disposition: form-data; name=\"description\"\r\n\r\nUn sticker\r\n",
         "--Boundary123\r\nContent-Disposition: form-data; name=\"tags\"\r\n\r\n👋\r\n".as_bytes(),
         b"--Boundary123\r\nContent-Disposition: form-data; name=\"file\"; filename=\"sticker.png\"\r\nContent-Type: image/png\r\n\r\n",
         binary,
         b"\r\n--Boundary123--\r\n",
      ].concat();
      assert_eq!(body, expected);
      assert!(multipart("Boundary123", &good, b"binary\r\n--Boundary123\r\nfile").is_none());
      let collision = StickerInput { tags: "contains --Boundary123".to_owned(), ..input(Format::Png) };
      assert!(multipart("Boundary123", &collision, binary).is_none());
      assert!(multipart("bad;\r\nname", &good, binary).is_none());
      for fields in [
         StickerInput { name: "x".to_owned(), ..input(Format::Gif) },
         StickerInput { description: "x".to_owned(), ..input(Format::Gif) },
         StickerInput { description: "line\r\nnext".to_owned(), ..input(Format::Gif) },
         StickerInput { tags: "x\u{202e}".to_owned(), ..input(Format::Gif) },
         StickerInput { tags: " ".to_owned(), ..input(Format::Gif) },
      ] {
         assert!(!fields.text_is_valid());
      }
      assert!(StickerInput { description: String::new(), ..input(Format::Gif) }.text_is_valid());
   }

   #[test]
   fn only_a_matching_guild_sticker_is_confirmed() {
      let deadline = Instant::now() + Duration::from_secs(2);
      let request = GuildSticker::new(place(), deadline, input(Format::Gif), &gif(&[30, 30])).unwrap();
      assert_eq!(request.path(), "/guilds/72/stickers");
      assert_eq!(request.place().channel.get(), 73);
      assert_eq!(request.deadline(), deadline);
      assert!(request.content_type().starts_with("multipart/form-data; boundary=SunbirdSticker"));
      let result = |status, object| serde_json::to_value(request.confirm(74, response(status, object))).unwrap();
      let mut correct = json!({"id":"55","name":"Salut Noël","format_type":4,"type":2,"guild_id":"72","user":{"id":"74","secret":"fixture"}});
      assert_eq!(result(201, correct.clone()), json!({"status":"created","sticker":{"id":"55","name":"Salut Noël","format":"gif"}}));
      assert_eq!(result(503, correct.clone()), json!({"status":"unconfirmed"}));
      assert_eq!(result(429, correct.clone()), json!({"status":"refused","reason":"rate-limited"}));
      correct["type"] = json!(1);
      assert_eq!(result(201, correct), json!({"status":"unconfirmed"}));
   }
}
