//! RIFF/WAVE PCM16 serialization of a bounded soundboard clip.

use super::{MAX_RATE, MAX_SECONDS, Pcm};

pub(super) fn encode(pcm: &Pcm) -> Option<Vec<u8>> {
   let channels = usize::from(pcm.channels);
   if !matches!(channels, 1 | 2) || !(8_000..=MAX_RATE).contains(&pcm.rate)
      || pcm.samples.is_empty() || !pcm.samples.len().is_multiple_of(channels)
      || pcm.samples.len() > pcm.rate as usize * channels * MAX_SECONDS
   {
      return None;
   }
   let data_bytes = u32::try_from(pcm.samples.len().checked_mul(2)?).ok()?;
   let riff_bytes = data_bytes.checked_add(36)?;
   let align = pcm.channels.checked_mul(2)?;
   let byte_rate = pcm.rate.checked_mul(u32::from(align))?;
   let mut bytes = Vec::with_capacity(riff_bytes.checked_add(8)? as usize);
   bytes.extend_from_slice(b"RIFF");
   bytes.extend_from_slice(&riff_bytes.to_le_bytes());
   bytes.extend_from_slice(b"WAVEfmt ");
   bytes.extend_from_slice(&16_u32.to_le_bytes());
   bytes.extend_from_slice(&1_u16.to_le_bytes());
   bytes.extend_from_slice(&pcm.channels.to_le_bytes());
   bytes.extend_from_slice(&pcm.rate.to_le_bytes());
   bytes.extend_from_slice(&byte_rate.to_le_bytes());
   bytes.extend_from_slice(&align.to_le_bytes());
   bytes.extend_from_slice(&16_u16.to_le_bytes());
   bytes.extend_from_slice(b"data");
   bytes.extend_from_slice(&data_bytes.to_le_bytes());
   for &sample in &pcm.samples {
      let quantized = (sample * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
      bytes.extend_from_slice(&quantized.to_le_bytes());
   }
   Some(bytes)
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn writes_pcm16_fields_and_preserves_full_scale_signed_samples() {
      let pcm = Pcm { rate: 44_100, channels: 2, samples: vec![-1.0, 1.0, -0.5, 0.5] };
      let wav = encode(&pcm).unwrap();
      assert_eq!(&wav[..4], b"RIFF");
      assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()) as usize, wav.len() - 8);
      assert_eq!(&wav[8..16], b"WAVEfmt ");
      assert_eq!(u32::from_le_bytes(wav[16..20].try_into().unwrap()), 16);
      assert_eq!(u16::from_le_bytes(wav[20..22].try_into().unwrap()), 1);
      assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 2);
      assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 44_100);
      assert_eq!(u32::from_le_bytes(wav[28..32].try_into().unwrap()), 176_400);
      assert_eq!(u16::from_le_bytes(wav[32..34].try_into().unwrap()), 4);
      assert_eq!(u16::from_le_bytes(wav[34..36].try_into().unwrap()), 16);
      assert_eq!(&wav[36..40], b"data");
      assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 8);
      let samples = wav[44..].chunks_exact(2).map(|pair| i16::from_le_bytes(pair.try_into().unwrap())).collect::<Vec<_>>();
      assert_eq!(samples, [i16::MIN, i16::MAX, -16_384, 16_384]);
   }

   #[test]
   fn refuses_empty_oversize_or_incomplete_frames() {
      for (channels, count) in [(1, 0), (1, 48_001), (2, 1)] {
         assert!(encode(&Pcm { rate: 8_000, channels, samples: vec![0.0; count] }).is_none());
      }
   }
}
