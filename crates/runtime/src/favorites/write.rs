//! Additive, version-checked updates of FrecencyUserSettings.favorite_gifs.
//! Retain the original bytes of the map, categories, tooltip and unknown fields.
//! No caller can replace a map, provide protobuf bytes or choose a route.

use std::{
   collections::{BTreeMap, BTreeSet},
   sync::Mutex,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;

use super::{Field, FavoriteGif, decode_favorite_gifs, fields};
use crate::fetch::Response;

/// The only route a favorites patch may target.
pub const PATH: &str = super::FAVORITES_PATH;
pub(crate) const BATCH: usize = 12;
const MAX_SECTION: usize = 762_880;
const MAX_BASE64: usize = 5_242_880;
const MAX_URL: usize = 2_048;
static WRITES: Mutex<()> = Mutex::new(());

/// Constructed only from a freshly read, versioned snapshot and validated additions.
pub struct Patch(Vec<u8>);

impl Patch {
   #[must_use]
   pub fn body(&self) -> &[u8] {
      &self.0
   }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
   url:    String,
   src:    String,
   width:  u32,
   height: u32,
   format: u8,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Status {
   Added,
   Present,
   Unsupported,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Error {
   Cancelled,
   Conflict,
   Unconfirmed,
   Unreadable,
}

impl Error {
   pub(crate) const fn message(self) -> &'static str {
      match self {
         Self::Cancelled => "The GIF favorites request is no longer active",
         Self::Conflict => "Discord discarded an outdated GIF favorites update",
         Self::Unconfirmed => "Discord did not confirm the GIF favorites update",
         Self::Unreadable => "A versioned GIF favorites snapshot is unavailable",
      }
   }
}

fn media_link(text: &str, source: bool) -> bool {
   if text.len() > MAX_URL || !text.bytes().all(|c| c.is_ascii_graphic())
      || text.contains(['\\', '#', '"', '<', '>'])
   {
      return false;
   }
   let Some((host, rest)) = text.strip_prefix("https://").and_then(|s| s.split_once('/')) else {
      return false;
   };
   let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
   if path.is_empty() || path.starts_with('/') || path.split('/').any(|p| matches!(p, "." | ".."))
      || ["%2e", "%2f", "%5c", "%25"].iter().any(|escape| path.to_ascii_lowercase().contains(escape))
      || query.split('&').any(|part| {
         let key = part.split('=').next().unwrap_or("").to_ascii_lowercase();
         key.contains('%') || matches!(key.as_str(), "ex" | "is" | "hm" | "token" | "signature" | "auth" | "key")
      })
   {
      return false;
   }
   let known = matches!(host,
      "media.tenor.com" | "c.tenor.com" | "giphy.com" | "i.imgur.com" | "gif.fxtwitter.com"
      | "cdn.discordapp.com" | "media.discordapp.net"
   ) || host.strip_suffix(".giphy.com").is_some_and(|label| {
      !label.is_empty() && label.len() <= 63
         && label.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
   });
   if matches!(host, "cdn.discordapp.com" | "media.discordapp.net")
      && !path.starts_with("attachments/")
   {
      return false;
   }
   known || (!source && matches!(host, "tenor.com" | "www.tenor.com") && path.starts_with("view/"))
}

impl Input {
   fn valid(&self) -> bool {
      (1..=16_384).contains(&self.width) && (1..=16_384).contains(&self.height)
         && matches!(self.format, 1 | 2)
         && media_link(&self.url, false) && media_link(&self.src, true)
   }

   fn entry(&self, order: u32) -> Vec<u8> {
      let mut gif = Vec::new();
      number(&mut gif, 1, self.format.into());
      bytes(&mut gif, 2, self.src.as_bytes());
      number(&mut gif, 3, self.width);
      number(&mut gif, 4, self.height);
      number(&mut gif, 5, order);
      let mut pair = Vec::new();
      bytes(&mut pair, 1, self.url.as_bytes());
      bytes(&mut pair, 2, &gif);
      pair
   }
}

fn varint(out: &mut Vec<u8>, mut n: u64) {
   while n >= 128 {
      out.push((n as u8 & 127) | 128);
      n >>= 7;
   }
   out.push(n as u8);
}

fn number(out: &mut Vec<u8>, key: u8, value: u32) {
   out.push(key << 3);
   varint(out, value.into());
}

fn bytes(out: &mut Vec<u8>, key: u8, value: &[u8]) {
   out.push((key << 3) | 2);
   varint(out, value.len() as u64);
   out.extend_from_slice(value);
}

struct Snapshot {
   version: u32,
   section: Vec<u8>,
   gifs:    BTreeMap<String, FavoriteGif>,
}

#[derive(Deserialize)]
struct Reply {
   settings: Option<String>,
   #[serde(default)]
   out_of_date: bool,
}

fn response(response: Response) -> Result<Reply, Error> {
   if response.status != 200 || response.body.len() > MAX_BASE64 + 4096 {
      return Err(Error::Unconfirmed);
   }
   let result: Reply = serde_json::from_slice(&response.body).map_err(|_| Error::Unconfirmed)?;
   if result.out_of_date {
      return Err(Error::Conflict);
   }
   Ok(result)
}

fn snapshot(response_body: Response) -> Result<Snapshot, Error> {
   let reply = response(response_body)?;
   let encoded = reply.settings.filter(|text| text.len() <= MAX_BASE64).ok_or(Error::Unreadable)?;
   let raw = STANDARD.decode(encoded).map_err(|_| Error::Unreadable)?;
   parse(&raw).ok_or(Error::Unreadable)
}

fn parse(raw: &[u8]) -> Option<Snapshot> {
   let mut versions = None;
   let mut section = None;
   for (tag, field) in fields(raw)? {
      match (tag, field) {
         (1, Field::Bytes(data)) if versions.is_none() => versions = Some(data),
         (2, Field::Bytes(data)) if section.is_none() && data.len() <= MAX_SECTION => section = Some(data),
         (1 | 2, _) => return None,
         _ => {}
      }
   }
   // Do not guess a data_version when Discord omits it.
   let mut version = None;
   for (tag, field) in fields(versions?)? {
      if tag == 3 {
         let Field::Varint(n) = field else { return None };
         if version.replace(u32::try_from(n).ok()?).is_some() {
            return None;
         }
      }
   }
   let section = section.unwrap_or_default();
   for (tag, field) in fields(section)? {
      if tag != 1 {
         continue;
      }
      let Field::Bytes(pair) = field else { return None };
      let mut key = false;
      let mut value = false;
      for (part, item) in fields(pair)? {
         match (part, item) {
            (1, Field::Bytes(k)) if !key && !k.is_empty() => key = true,
            (2, Field::Bytes(_)) if !value => value = true,
            (1 | 2, _) => return None,
            _ => {}
         }
      }
      if !key || !value {
         return None;
      }
   }
   let mut gifs = BTreeMap::new();
   for gif in decode_favorite_gifs(raw)? {
      if gifs.insert(gif.url.clone(), gif).is_some() {
         return None;
      }
   }
   Some(Snapshot { version: version?, section: section.to_vec(), gifs })
}

impl Snapshot {
   fn plan(&self, items: &[Option<Input>]) -> (Vec<Status>, Option<Patch>) {
      let mut result = Vec::with_capacity(items.len());
      let mut section = self.section.clone();
      let mut order = self.gifs.values().map(|gif| gif.order).max().unwrap_or_default();
      let mut added = BTreeSet::new();
      for input in items {
         let Some(gif) = input.as_ref().filter(|v| v.valid()) else {
            result.push(Status::Unsupported);
            continue;
         };
         if self.gifs.contains_key(&gif.url) || added.contains(gif.url.as_str()) {
            result.push(Status::Present);
            continue;
         }
         let Some(next) = order.checked_add(1) else {
            result.push(Status::Unsupported);
            continue;
         };
         let before = section.len();
         bytes(&mut section, 1, &gif.entry(next));
         if section.len() > MAX_SECTION {
            section.truncate(before);
            result.push(Status::Unsupported);
            continue;
         }
         order = next;
         added.insert(gif.url.as_str());
         result.push(Status::Added);
      }
      if added.is_empty() {
         return (result, None);
      }
      let mut partial = Vec::new();
      bytes(&mut partial, 2, &section);
      let body = serde_json::json!({
         "settings": STANDARD.encode(partial),
         "required_data_version": self.version
      });
      (result, Some(Patch(body.to_string().into_bytes())))
   }
}

/// Runs only on a background worker. Serialize the entire read/merge/write/read cycle
/// across plugins. Never hold a JS engine lock while waiting for the writer.
pub(crate) fn apply(
   items: &[Option<Input>],
   live: impl Fn() -> bool,
   mut read: impl FnMut() -> Result<Response, Error>,
   write: impl FnOnce(&Patch) -> Result<Response, Error>,
) -> Result<Vec<Status>, Error> {
   if !(1..=BATCH).contains(&items.len()) {
      return Err(Error::Unreadable);
   }
   let _guard = WRITES.lock().map_err(|_| Error::Cancelled)?;
   if !live() {
      return Err(Error::Cancelled);
   }
   if !items.iter().flatten().any(Input::valid) {
      return Ok(vec![Status::Unsupported; items.len()]);
   }
   let before = snapshot(read()?)?;
   let (results, patch) = before.plan(items);
   if !live() {
      return Err(Error::Cancelled);
   }
   let Some(patch) = patch else { return Ok(results) };
   response(write(&patch)?)?;
   if !live() {
      return Err(Error::Unconfirmed);
   }
   let after = snapshot(read()?)?;
   if !live() || after.version <= before.version
      || before.gifs.keys().any(|key| !after.gifs.contains_key(key))
   {
      return Err(Error::Unconfirmed);
   }
   for (input, status) in items.iter().zip(&results) {
      if *status == Status::Added {
         let gif = input.as_ref().ok_or(Error::Unconfirmed)?;
         let saved = after.gifs.get(&gif.url).ok_or(Error::Unconfirmed)?;
         if (saved.src.as_str(), saved.width, saved.height, saved.format)
            != (gif.src.as_str(), gif.width, gif.height, gif.format.into())
         {
            return Err(Error::Unconfirmed);
         }
      }
   }
   Ok(results)
}

#[cfg(test)]
mod tests;
