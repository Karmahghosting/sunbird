//! Windows save dialog for the WASM soundboard media capability.

use std::{path::{Path, PathBuf}, time::{Duration, Instant}};

use phoenix_runtime::{
   SoundboardSaveRequest, SoundboardSaveResult as ResultKind,
   fetch::{BinaryLimits, FetchError, Request, Response},
   store::SessionSelection,
};

use super::{
   current_place::{canonical, verified_guild_voice_place},
   local_file::{OpenDialog, SaveResult, choose_and_save},
   soundboard_preview::decode_wav,
};

const MAX_BYTES: usize = 1 << 20;
const FETCH_TIME: Duration = Duration::from_secs(12);
const CDN: &str = "https://cdn.discordapp.com/soundboard-sounds/";

pub(super) struct DownloadedSound {
   pub bytes: Vec<u8>,
   pub extension: &'static str,
}

#[derive(Clone, Copy)]
pub(super) enum DownloadError { Stale, InvalidAudio, Failed }

#[derive(Clone, Copy)]
pub(crate) enum SaveFormat { Original, Wav }

pub(super) fn foreground_matches(files: &Path, selection: &SessionSelection, clip: SoundboardSaveRequest) -> bool {
   verified_guild_voice_place(files).is_some_and(|(current, room)| {
      current == *selection && current.account == clip.account
         && room.channel.as_deref().and_then(canonical) == Some(clip.channel)
         && room.guild.as_deref().and_then(canonical) == Some(clip.guild)
   })
}

pub(crate) fn save(
   clip: SoundboardSaveRequest, selection: &SessionSelection, deadline: Instant, ticket_live: &dyn Fn() -> bool,
   format: SaveFormat,
) -> ResultKind {
   let Some(state) = phoenix_runtime::state() else { return ResultKind::Unavailable };
   let files = state.files_dir();
   let live = || ticket_live() && Instant::now() < deadline && foreground_matches(&files, selection, clip) && ticket_live();
   if !live() {
      return ResultKind::Stale;
   }
   // The same lease used by other Sunbird file dialogs stays held from the fetch through the modal.
   let Some(_dialog) = OpenDialog::acquire() else { return ResultKind::Unavailable };
   save_clip(clip.sound_id, format, deadline, live, crate::fetch::send_bounded, |filename| {
      phoenix_ui_desktop::pick_save_path("Sunbird – Save Discord soundboard sound", filename)
         .map_err(|_| SaveResult::Failed)
   })
}

fn save_clip(
   sound_id: u64,
   format: SaveFormat,
   deadline: Instant,
   still_current: impl Fn() -> bool,
   send: impl FnOnce(&Request, BinaryLimits) -> Result<Response, FetchError>,
   select: impl FnOnce(&str) -> Result<Option<PathBuf>, SaveResult>,
) -> ResultKind {
   if sound_id == 0 {
      return ResultKind::Unavailable;
   }
   let live = || Instant::now() < deadline && still_current();
   let sound = download_sound(sound_id, deadline, &live, send).and_then(|sound| match format {
      SaveFormat::Original => Ok(sound),
      SaveFormat::Wav => decode_wav(sound, &live),
   });
   let DownloadedSound { bytes, extension } = match sound {
      Ok(sound) => sound,
      Err(DownloadError::Stale) => return ResultKind::Stale,
      Err(DownloadError::InvalidAudio) => return ResultKind::InvalidAudio,
      Err(DownloadError::Failed) => return ResultKind::Failed,
   };
   let filename = format!("sound-{sound_id}.{extension}");
   let result = choose_and_save(&bytes, &live, || {
      let selected = select(&filename)?;
      if selected.as_ref().is_some_and(|path| !path.extension().and_then(|value| value.to_str())
         .is_some_and(|value| value.eq_ignore_ascii_case(extension)))
      {
         return Err(SaveResult::InvalidLocation);
      }
      Ok(selected)
   });
   match result {
      SaveResult::Saved => ResultKind::Saved,
      SaveResult::Cancelled if !live() => ResultKind::Stale,
      SaveResult::Cancelled => ResultKind::Cancelled,
      SaveResult::Exists => ResultKind::Exists,
      SaveResult::InvalidLocation => ResultKind::InvalidLocation,
      SaveResult::Unavailable => ResultKind::Unavailable,
      SaveResult::Failed => ResultKind::Failed,
   }
}

pub(super) fn download_sound(
   sound_id: u64, deadline: Instant, live: &dyn Fn() -> bool,
   send: impl FnOnce(&Request, BinaryLimits) -> Result<Response, FetchError>,
) -> Result<DownloadedSound, DownloadError> {
   if sound_id == 0 {
      return Err(DownloadError::Failed);
   }
   if Instant::now() >= deadline || !live() {
      return Err(DownloadError::Stale);
   }
   let request = Request {
      url: format!("{CDN}{sound_id}"),
      method: "GET".to_owned(),
      headers: Vec::new(),
      body: None,
      follow_redirects: false,
   };
   let response = send(&request, BinaryLimits { max_bytes: MAX_BYTES, deadline: deadline.min(Instant::now() + FETCH_TIME) });
   if Instant::now() >= deadline || !live() {
      return Err(DownloadError::Stale);
   }
   let response = response.map_err(|_| DownloadError::Failed)?;
   if response.status != 200 {
      return Err(DownloadError::Failed);
   }
   if response.body.len() > MAX_BYTES {
      return Err(DownloadError::InvalidAudio);
   }
   let extension = audio_extension(&response.body).ok_or(DownloadError::InvalidAudio)?;
   Ok(DownloadedSound { bytes: response.body, extension })
}

/// Identifies the audio container for the filename without decoding untrusted media.
fn audio_extension(bytes: &[u8]) -> Option<&'static str> {
   if bytes.starts_with(b"OggS") {
      let head = bytes.get(..27)?;
      if head[4] != 0 || head[5] & 2 == 0 {
         return None;
      }
      let start = 27 + usize::from(head[26]);
      let segments = bytes.get(27..start)?;
      let len = segments.iter().map(|&size| usize::from(size)).sum::<usize>();
      let payload = bytes.get(start..start + len)?;
      return (payload.starts_with(b"OpusHead") || payload.starts_with(b"\x01vorbis")).then_some("ogg");
   }
   let offset = if bytes.starts_with(b"ID3") {
      let tag = bytes.get(..10)?;
      if !(2..=4).contains(&tag[3]) || tag[6..10].iter().any(|byte| byte & 0x80 != 0) {
         return None;
      }
      let size = tag[6..10].iter().fold(0, |size, &byte| (size << 7) | usize::from(byte));
      let footer = if tag[3] == 4 && tag[5] & 0x10 != 0 { 10 } else { 0 };
      10 + size + footer
   } else {
      0
   };
   let frame = bytes.get(offset..offset + 5)?;
   let version = (frame[1] >> 3) & 3;
   let layer = (frame[1] >> 1) & 3;
   let bitrate = frame[2] >> 4;
   let sample_rate = (frame[2] >> 2) & 3;
   (frame[0] == 0xff && frame[1] & 0xe0 == 0xe0 && version != 1 && layer == 1
      && (1..=14).contains(&bitrate) && sample_rate != 3).then_some("mp3")
}

#[cfg(test)]
mod tests {
   use std::cell::Cell;
   use super::*;
   use SaveFormat::{Original, Wav};

   const MP3: &[u8] = &[0xff, 0xfb, 0x90, 0x00, 0x00];

   fn response(status: i32, body: &[u8]) -> Response {
      Response { status, headers: vec![], body: body.to_vec() }
   }

   fn deadline() -> Instant {
      Instant::now() + Duration::from_secs(60)
   }

   #[test]
   fn validates_the_documented_audio_formats_for_the_filename() {
      let mut opus = [0; 27].to_vec();
      opus[..4].copy_from_slice(b"OggS");
      opus[5] = 2;
      opus[26] = 1;
      opus.extend_from_slice(b"\x08OpusHead");
      assert_eq!(audio_extension(&opus), Some("ogg"));
      assert_eq!(audio_extension(&opus[..opus.len() - 1]), None);
      assert_eq!(audio_extension(MP3), Some("mp3"));
      let tagged = [b"ID3\x04\x00\x00\x00\x00\x00\x00", MP3].concat();
      assert_eq!(audio_extension(&tagged), Some("mp3"));
      assert_eq!(audio_extension(b"ID3<not audio>"), None);
      assert_eq!(audio_extension(b"<html>invalid</html>"), None);
   }

   #[test]
   fn only_uses_an_anonymous_bounded_get_and_the_explicit_file_chooser() {
      let stop = deadline();
      let result = save_clip(42, Original, stop, || true, |request, limits| {
         assert_eq!(request.url, "https://cdn.discordapp.com/soundboard-sounds/42");
         assert_eq!(request.method, "GET");
         assert_eq!(limits.max_bytes, MAX_BYTES);
         assert!(limits.deadline < stop);
         assert!(request.headers.is_empty() && request.body.is_none() && !request.follow_redirects);
         Ok(response(200, MP3))
      }, |name| {
         assert_eq!(name, "sound-42.mp3");
         Ok(None)
      });
      assert_eq!(result, ResultKind::Cancelled);
   }

   #[test]
   fn redirects_errors_and_non_audio_never_open_a_picker() {
      for (status, body, expected) in [(302, MP3, ResultKind::Failed), (404, MP3, ResultKind::Failed),
         (200, b"this is text".as_slice(), ResultKind::InvalidAudio)]
      {
         let result = save_clip(1, Original, deadline(), || true, |_, _| Ok(response(status, body)), |_| panic!("unexpected picker"));
         assert_eq!(result, expected);
      }
      let oversize = vec![0; MAX_BYTES + 1];
      let result = save_clip(1, Original, deadline(), || true, |_, _| Ok(response(200, &oversize)), |_| panic!("unexpected picker"));
      assert_eq!(result, ResultKind::InvalidAudio);
   }

   #[test]
   fn stale_requests_never_fetch_open_or_commit_the_selected_file() {
      let expired = save_clip(42, Original, Instant::now(), || true, |_, _| panic!("unexpected network"), |_| panic!("unexpected picker"));
      assert_eq!(expired, ResultKind::Stale);
      let live = Cell::new(false);
      assert_eq!(save_clip(42, Original, deadline(), || live.get(), |_, _| panic!("unexpected network"), |_| panic!("unexpected picker")), ResultKind::Stale);
      live.set(true);
      let result = save_clip(42, Original, deadline(), || live.get(), |_, _| {
         live.set(false);
         Ok(response(200, MP3))
      }, |_| panic!("unexpected picker"));
      assert_eq!(result, ResultKind::Stale);

      let folder = std::env::temp_dir();
      let output = folder.join(format!("sunbird-test-stale-{}.mp3", std::process::id()));
      assert!(!output.exists());
      live.set(true);
      let result = save_clip(42, Original, deadline(), || live.get(), |_, _| Ok(response(200, MP3)), |_| {
         live.set(false);
         Ok(Some(output.clone()))
      });
      assert_eq!(result, ResultKind::Stale);
      assert!(!output.exists());
   }

   #[test]
   fn writes_only_the_chosen_audio_file_and_refuses_overwrite() {
      let folder = std::env::temp_dir().join(format!("sunbird-test-sound-save-{}", std::process::id()));
      std::fs::create_dir(&folder).unwrap();
      let wrong = folder.join("different.txt");
      let selected = folder.join("chosen.MP3");
      let send = |_: &Request, _| Ok(response(200, MP3));
      let invalid = save_clip(42, Original, deadline(), || true, send, |_| Ok(Some(wrong.clone())));
      let saved = save_clip(42, Original, deadline(), || true, send, |_| Ok(Some(selected.clone())));
      let replacement = save_clip(42, Original, deadline(), || true, |_, _| Ok(response(200, &[0xff, 0xfb, 0x90, 0x00, 0x01])),
         |_| Ok(Some(selected.clone())));
      let bytes = std::fs::read(&selected);
      let wrong_exists = wrong.exists();
      if selected.exists() {
         std::fs::remove_file(selected).unwrap();
      }
      std::fs::remove_dir(folder).unwrap();
      assert_eq!(invalid, ResultKind::InvalidLocation);
      assert_eq!(saved, ResultKind::Saved);
      assert_eq!(replacement, ResultKind::Exists);
      assert_eq!(bytes.unwrap(), MP3);
      assert!(!wrong_exists);
   }

   #[test]
   fn wav_uses_the_same_picker_and_writes_the_decoded_amplitude() {
      const TONE: &[u8] = include_bytes!("soundboard_preview/fixtures/tone-opus.ogg");
      let folder = std::env::temp_dir().join(format!("sunbird-test-wav-save-{}", std::process::id()));
      std::fs::create_dir(&folder).unwrap();
      let target = folder.join("selected.WAV");
      let send = |_: &Request, _| Ok(response(200, TONE));
      let select = |name: &str| {
         assert_eq!(name, "sound-42.wav");
         Ok(Some(target.clone()))
      };
      let result = save_clip(42, Wav, deadline(), || true, send, select);
      let second = save_clip(42, Wav, deadline(), || true, send, select);
      let bytes = std::fs::read(&target);
      if target.exists() {
         std::fs::remove_file(target).unwrap();
      }
      std::fs::remove_dir(folder).unwrap();
      assert_eq!(result, ResultKind::Saved);
      assert_eq!(second, ResultKind::Exists);
      let bytes = bytes.unwrap();
      assert_eq!(&bytes[..4], b"RIFF");
      assert_eq!(&bytes[8..12], b"WAVE");
      assert_eq!(u32::from_le_bytes(bytes[24..28].try_into().unwrap()), 48_000);
      let peak = bytes[44..].chunks_exact(2)
         .map(|pair| i16::from_le_bytes(pair.try_into().unwrap()).unsigned_abs()).max().unwrap();
      assert!(peak > 1_000, "the preview gain must not carry over to WAV");
   }

   #[test]
   fn wave_decode_failure_or_revocation_never_creates_a_file() {
      let result = save_clip(42, Wav, deadline(), || true, |_, _| Ok(response(200, MP3)), |_| panic!("unexpected picker"));
      assert_eq!(result, ResultKind::InvalidAudio);
      let live = Cell::new(true);
      let output = std::env::temp_dir().join(format!("sunbird-test-wav-stale-{}.wav", std::process::id()));
      let result = save_clip(42, Wav, deadline(), || live.get(), |_, _| {
         Ok(response(200, include_bytes!("soundboard_preview/fixtures/tone-vorbis.ogg")))
      }, |_| {
         live.set(false);
         Ok(Some(output.clone()))
      });
      assert_eq!(result, ResultKind::Stale);
      assert!(!output.exists());
   }
}
