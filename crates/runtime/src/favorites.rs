//! The signed-in account's favorite GIFs.

#[cfg(all(windows, target_arch = "x86_64"))]
pub mod write;

use base64::{
   Engine,
   engine::general_purpose::STANDARD,
};

use crate::{
   discord::DiscordError,
   fetch::Response,
};

#[cfg(all(windows, target_arch = "x86_64"))]
use crate::discord::ForegroundSession;

/// A GIF in the signed-in account's favorites.
#[derive(Debug)]
pub struct FavoriteGif {
   /// What a message sends to show it.
   pub url:    String,
   /// The media file the picker plays.
   pub src:    String,
   pub width:  u32,
   pub height: u32,
   format:     u64,
   order:      u32,
}

#[cfg(all(test, windows, target_arch = "x86_64"))]
impl FavoriteGif {
   pub(crate) fn fixture(name: &str, width: u32) -> Self {
      Self {
         url: format!("https://example.invalid/{name}"),
         src: format!("https://example.invalid/{name}.gif"),
         width,
         height: 24,
         format: 1,
         order: 0,
      }
   }
}

#[derive(Debug, flub::Error)]
pub enum FavoritesError {
   #[error("Phoenix has not made an API request yet, so there is no session")]
   NoSession,
   #[error("Discord's settings could not be fetched")]
   Network,
   #[error("Discord's GIF favorites did not decode")]
   Unreadable,
}

/// `GET /users/@me/settings-proto/2`, the `FrecencyUserSettings` protobuf in
/// base64.
const FAVORITES_PATH: &str = "/users/@me/settings-proto/2";

#[derive(serde::Deserialize)]
struct Settings {
   settings: String,
}

/// The signed-in account's favorite GIFs, in the order its picker shows them.
/// Discord's API answers with what a star in the picker saved a moment ago.
pub fn favorite_gifs() -> Result<Vec<FavoriteGif>, FavoritesError> {
   let platform = crate::platform().ok_or(FavoritesError::NoSession)?;
   read_response(platform.discord("GET", FAVORITES_PATH, Vec::new(), Vec::new()))
}

/// The same native favorites read, pinned to a verified foreground session.
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) fn favorite_gifs_for_session(
   session: &ForegroundSession,
) -> Result<Vec<FavoriteGif>, FavoritesError> {
   let platform = crate::platform().ok_or(FavoritesError::NoSession)?;
   read_response(platform.discord_read_for_session(session, FAVORITES_PATH))
}

fn read_response(response: Result<Response, DiscordError>) -> Result<Vec<FavoriteGif>, FavoritesError> {
   let response = response.map_err(|error| {
      match error {
         DiscordError::NoSession => FavoritesError::NoSession,
         _ => FavoritesError::Network,
      }
   })?;
   if !(200..300).contains(&response.status) {
      return Err(FavoritesError::Network);
   }
   let settings: Settings =
      serde_json::from_slice(&response.body).map_err(|_| FavoritesError::Unreadable)?;
   let frecency = STANDARD
      .decode(settings.settings)
      .map_err(|_| FavoritesError::Unreadable)?;
   let mut gifs = decode_favorite_gifs(&frecency).ok_or(FavoritesError::Unreadable)?;
   gifs.sort_by_key(|gif| gif.order);
   Ok(gifs)
}

/// One field of a protobuf message, by its wire type.
enum Field<'a> {
   Varint(u64),
   Bytes(&'a [u8]),
   Fixed,
}

fn varint(bytes: &mut &[u8]) -> Option<u64> {
   let mut value = 0;
   for shift in (0..64).step_by(7) {
      let (&byte, rest) = bytes.split_first()?;
      if shift == 63 && byte > 1 {
         return None;
      }
      *bytes = rest;
      value |= u64::from(byte & 0x7F) << shift;
      if byte & 0x80 == 0 {
         return Some(value);
      }
   }
   None
}

/// The fields of a protobuf message by number, or `None` when it is cut short
/// or uses a group, which no settings message does.
fn fields(mut bytes: &[u8]) -> Option<Vec<(u64, Field<'_>)>> {
   let mut out = Vec::new();
   while !bytes.is_empty() {
      let key = varint(&mut bytes)?;
      if key < 8 || key > u64::from(u32::MAX) {
         return None;
      }
      let field = match key & 7 {
         0 => Field::Varint(varint(&mut bytes)?),
         1 => {
            bytes = bytes.get(8..)?;
            Field::Fixed
         },
         2 => {
            let len = usize::try_from(varint(&mut bytes)?).ok()?;
            let (value, rest) = bytes.split_at_checked(len)?;
            bytes = rest;
            Field::Bytes(value)
         },
         5 => {
            bytes = bytes.get(4..)?;
            Field::Fixed
         },
         _ => return None,
      };
      out.push((key >> 3, field));
   }
   Some(out)
}

/// `FrecencyUserSettings.favorite_gifs` (2), a `FavoriteGIFs` whose `gifs` (1)
/// map each URL to a `FavoriteGIF { format = 1, src = 2, width = 3,
/// height = 4, order = 5 }`.
fn decode_favorite_gifs(frecency: &[u8]) -> Option<Vec<FavoriteGif>> {
   let mut gifs = Vec::new();
   for (number, field) in fields(frecency)? {
      let (2, Field::Bytes(favorites)) = (number, field) else {
         continue;
      };
      for (number, field) in fields(favorites)? {
         let (1, Field::Bytes(entry)) = (number, field) else {
            continue;
         };
         let mut url = None;
         let mut gif = None;
         for (number, field) in fields(entry)? {
            match (number, field) {
               (1, Field::Bytes(key)) => url = Some(String::from_utf8(key.to_vec()).ok()?),
               (2, Field::Bytes(value)) => gif = Some(value),
               _ => {},
            }
         }
         let mut favorite = FavoriteGif {
            url:    url?,
            src:    String::new(),
            width:  0,
            height: 0,
            format: 0,
            order:  0,
         };
         for (number, field) in fields(gif.unwrap_or_default())? {
            match (number, field) {
               (1, Field::Varint(format)) => favorite.format = format,
               (2, Field::Bytes(src)) => favorite.src = String::from_utf8(src.to_vec()).ok()?,
               (3, Field::Varint(width)) => favorite.width = u32::try_from(width).ok()?,
               (4, Field::Varint(height)) => favorite.height = u32::try_from(height).ok()?,
               (5, Field::Varint(order)) => favorite.order = u32::try_from(order).ok()?,
               _ => {},
            }
         }
         gifs.push(favorite);
      }
   }
   Some(gifs)
}
