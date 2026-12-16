//! Decodes a verified public soundboard clip for private local playback.

mod output;
mod wav;

use std::{
   cell::Cell, io::Cursor, sync::{LazyLock, atomic::{AtomicBool, Ordering}}, time::{Duration, Instant},
};

use phoenix_runtime::{SoundboardPreviewResult as ResultKind, SoundboardSaveRequest, store::SessionSelection};
use symphonia::core::{
   codecs::{audio::{AudioDecoderOptions, well_known::{CODEC_ID_MP3, CODEC_ID_OPUS, CODEC_ID_VORBIS}}, registry::CodecRegistry},
   common::Limit,
   formats::{TrackType, probe::Hint},
   io::MediaSourceStream,
   meta::MetadataOptions,
};

use super::soundboard_media::{DownloadError, DownloadedSound, download_sound, foreground_matches};

const MAX_VOLUME: u8 = 20;
// Discord's published limit is 5.2 seconds. Leave room for codec padding.
const MAX_SECONDS: usize = 6;
const MAX_RATE: u32 = 96_000;
const MAX_PACKETS: usize = 1024;
const DECODE_TIME: Duration = Duration::from_secs(2);
const ROOM_CHECK_INTERVAL: Duration = Duration::from_millis(75);

static PREVIEWING: AtomicBool = AtomicBool::new(false);
static CODECS: LazyLock<CodecRegistry> = LazyLock::new(|| {
   let mut codecs = CodecRegistry::new();
   symphonia::default::register_enabled_codecs(&mut codecs);
   codecs.register_audio_decoder::<symphonia_opus::OpusDecoder>();
   codecs
});

struct Preview;

impl Preview {
   fn acquire() -> Option<Self> {
      PREVIEWING.compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed).ok().map(|_| Self)
   }
}

impl Drop for Preview {
   fn drop(&mut self) {
      PREVIEWING.store(false, Ordering::Release);
   }
}

pub(crate) fn preview(
   clip: SoundboardSaveRequest, volume: u8, selection: &SessionSelection, deadline: Instant, ticket_live: &dyn Fn() -> bool,
) -> ResultKind {
   if volume == 0 {
      return ResultKind::Cancelled;
   }
   let Some(state) = phoenix_runtime::state() else { return ResultKind::Unavailable };
   let files = state.files_dir();
   let current = || ticket_live() && Instant::now() < deadline && foreground_matches(&files, selection, clip) && ticket_live();
   if !current() {
      return ResultKind::Stale;
   }
   let Some(_preview) = Preview::acquire() else { return ResultKind::Unavailable };
   let sound = match download_sound(clip.sound_id, deadline, &current, crate::fetch::send_bounded) {
      Ok(sound) => sound,
      Err(DownloadError::Stale) => return ResultKind::Stale,
      Err(DownloadError::InvalidAudio) => return ResultKind::InvalidAudio,
      Err(DownloadError::Failed) => return ResultKind::Failed,
   };
   let next_check = Cell::new(Instant::now());
   let checked = Cell::new(true);
   let live = || {
      let now = Instant::now();
      if now >= deadline || !ticket_live() || !checked.get() {
         return false;
      }
      if now >= next_check.get() {
         checked.set(current());
         next_check.set(now + ROOM_CHECK_INTERVAL);
      }
      checked.get()
   };
   let pcm = match decode_preview(sound, volume, &live) {
      Ok(pcm) => pcm,
      Err(reason) => return reason,
   };
   if !current() {
      return ResultKind::Stale;
   }
   output::play(&pcm, &current, &live)
}

struct Pcm {
   samples: Vec<f32>,
   rate: u32,
   channels: u16,
}

impl Pcm {
   fn new(rate: u32, channels: usize) -> Option<Self> {
      if (8_000..=MAX_RATE).contains(&rate) && matches!(channels, 1 | 2) {
         Some(Self { samples: Vec::new(), rate, channels: u16::try_from(channels).ok()? })
      } else {
         None
      }
   }

   fn append(&mut self, audio: symphonia::core::audio::GenericAudioBufferRef<'_>) -> Result<(), ResultKind> {
      let channels = usize::from(self.channels);
      let start = self.samples.len();
      let length = audio.frames().checked_mul(channels).and_then(|length| start.checked_add(length))
         .ok_or(ResultKind::InvalidAudio)?;
      if audio.spec().rate() != self.rate || audio.spec().channels().count() != channels
         || length > self.rate as usize * channels * MAX_SECONDS
      {
         return Err(ResultKind::InvalidAudio);
      }
      self.samples.resize(length, 0.0);
      audio.copy_to_slice_interleaved(&mut self.samples[start..]);
      for sample in &mut self.samples[start..] {
         *sample = if sample.is_finite() { sample.clamp(-1.0, 1.0) } else { 0.0 };
      }
      Ok(())
   }
}

fn decode_preview(sound: DownloadedSound, volume: u8, live: &dyn Fn() -> bool) -> Result<Pcm, ResultKind> {
   let mut pcm = decode(sound, live)?;
   let gain = f32::from(volume.min(MAX_VOLUME)) / 100.0;
   for sample in &mut pcm.samples {
      *sample *= gain;
   }
   Ok(pcm)
}

/// Shares the bounded decoder with saving without applying the preview volume.
pub(super) fn decode_wav(sound: DownloadedSound, live: &dyn Fn() -> bool) -> Result<DownloadedSound, DownloadError> {
   let pcm = decode(sound, live).map_err(|error| match error {
      ResultKind::Stale => DownloadError::Stale,
      _ => DownloadError::InvalidAudio,
   })?;
   let bytes = wav::encode(&pcm).ok_or(DownloadError::InvalidAudio)?;
   if !live() {
      return Err(DownloadError::Stale);
   }
   Ok(DownloadedSound { bytes, extension: "wav" })
}

fn decode(sound: DownloadedSound, live: &dyn Fn() -> bool) -> Result<Pcm, ResultKind> {
   let expires = Instant::now() + DECODE_TIME;
   check_decode(live, expires)?;
   let mut hint = Hint::new();
   hint.with_extension(sound.extension);
   let stream = MediaSourceStream::new(Box::new(Cursor::new(sound.bytes)), Default::default());
   let metadata = MetadataOptions::default().limit_tag_bytes(Limit::Maximum(32 << 10)).limit_visual_bytes(Limit::Maximum(0));
   let mut format = symphonia::default::get_probe().probe(&hint, stream, Default::default(), metadata)
      .map_err(|_| ResultKind::InvalidAudio)?;
   check_decode(live, expires)?;
   let track = format.default_track(TrackType::Audio).ok_or(ResultKind::InvalidAudio)?;
   let track_id = track.id;
   let params = track.codec_params.as_ref().and_then(|params| params.audio()).ok_or(ResultKind::InvalidAudio)?;
   if !matches!((sound.extension, params.codec), ("mp3", CODEC_ID_MP3) | ("ogg", CODEC_ID_OPUS | CODEC_ID_VORBIS))
      || params.sample_rate.is_some_and(|rate| !(8_000..=MAX_RATE).contains(&rate))
      || params.channels.as_ref().is_some_and(|channels| !matches!(channels.count(), 1 | 2))
   {
      return Err(ResultKind::InvalidAudio);
   }
   let mut decoder = CODECS.make_audio_decoder(params, &AudioDecoderOptions::default()).map_err(|_| ResultKind::InvalidAudio)?;
   let mut output = None;
   for _ in 0..MAX_PACKETS {
      check_decode(live, expires)?;
      let packet = format.next_packet().map_err(|_| ResultKind::InvalidAudio)?;
      check_decode(live, expires)?;
      let Some(packet) = packet else {
         return output.filter(|pcm: &Pcm| !pcm.samples.is_empty()).ok_or(ResultKind::InvalidAudio);
      };
      if packet.track_id != track_id {
         return Err(ResultKind::InvalidAudio);
      }
      let frame = decoder.decode(&packet).map_err(|_| ResultKind::InvalidAudio)?;
      check_decode(live, expires)?;
      if output.is_none() {
         output = Pcm::new(frame.spec().rate(), frame.spec().channels().count());
      }
      output.as_mut().ok_or(ResultKind::InvalidAudio)?.append(frame)?;
   }
   Err(ResultKind::InvalidAudio)
}

fn check_decode(live: &dyn Fn() -> bool, expires: Instant) -> Result<(), ResultKind> {
   if !live() {
      return Err(ResultKind::Stale);
   }
   if Instant::now() >= expires {
      return Err(ResultKind::InvalidAudio);
   }
   Ok(())
}

#[cfg(test)]
mod tests {
   use super::*;

   const MP3: &[u8] = include_bytes!("soundboard_preview/fixtures/tone.mp3");
   const VORBIS: &[u8] = include_bytes!("soundboard_preview/fixtures/tone-vorbis.ogg");
   const OPUS: &[u8] = include_bytes!("soundboard_preview/fixtures/tone-opus.ogg");

   fn download_fixture(bytes: &[u8]) -> DownloadedSound {
      download_sound(1, Instant::now() + Duration::from_secs(2), &|| true, |_, _| Ok(phoenix_runtime::fetch::Response {
         status: 200, headers: vec![], body: bytes.to_vec(),
      })).ok().expect("recognized audio fixture")
   }

   #[test]
   fn decodes_mp3_ogg_vorbis_and_ogg_opus_in_memory_at_limited_volume() {
      // FFmpeg generated a 100 ms, 440 Hz, mono tone for each codec without opening audio output.
      for input in [MP3, VORBIS, OPUS] {
         let capped = decode_preview(download_fixture(input), 255, &|| true).ok().expect("supported audio fixture");
         let lower = decode_preview(download_fixture(input), 10, &|| true).ok().expect("supported audio fixture");
         assert_eq!(capped.channels, 1);
         assert_eq!(capped.rate, 48_000);
         assert!((1_000..8_000).contains(&capped.samples.len()));
         assert!(capped.samples.iter().any(|sample| sample.abs() > 0.001));
         assert!(capped.samples.iter().all(|sample| sample.is_finite() && sample.abs() <= 0.2));
         assert_eq!(capped.samples.len(), lower.samples.len());
         assert!(capped.samples.iter().zip(lower.samples).all(|(capped, lower)| *capped == lower * 2.0));
      }
   }

   #[test]
   fn stops_decoding_a_valid_clip_when_the_lease_is_revoked() {
      let checks = Cell::new(0);
      let result = decode(download_fixture(OPUS), &|| {
         checks.set(checks.get() + 1);
         checks.get() < 6
      });
      assert!(matches!(result, Err(ResultKind::Stale)));
      assert_eq!(check_decode(&|| true, Instant::now()), Err(ResultKind::InvalidAudio));
   }

   #[test]
   fn refuses_unsupported_stream_shape_and_multiple_previews() {
      assert!(Pcm::new(0, 1).is_none());
      assert!(Pcm::new(192_000, 1).is_none());
      assert!(Pcm::new(48_000, 8).is_none());
      let first = Preview::acquire().unwrap();
      assert!(Preview::acquire().is_none());
      drop(first);
      assert!(Preview::acquire().is_some());
   }
}
