//! Owns only the preview's PCM stream. No Discord controls or capture devices are involved.

use std::{mem::size_of_val, ptr, thread, time::Duration};

use windows::{
   Win32::{
      Media::{Audio::{
         AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_NOPERSIST,
         AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient, IAudioRenderClient,
         IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eMultimedia, eRender,
      }, Multimedia::WAVE_FORMAT_IEEE_FLOAT},
      System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize},
   },
   core::GUID,
};

use super::{Pcm, ResultKind};

/// A separate session for this WASAPI client, with no persisted volume or mute state.
const PREVIEW_SESSION: GUID = GUID::from_u128(0x53006fbf_c87f_438a_8588_4b9873088524);
const BUFFER_DURATION_100_NS: i64 = 400_000;
const QUEUE_MILLIS: u32 = 40;
const POLL: Duration = Duration::from_millis(6);

struct Apartment;

impl Apartment {
   fn enter() -> Option<Self> {
      // SAFETY: executed on the worker owning all COM objects below; Drop balances this call.
      unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok().ok()?;
      Some(Self)
   }
}

impl Drop for Apartment {
   fn drop(&mut self) {
      // SAFETY: this worker owns the apartment and its audio interfaces have been released.
      unsafe { CoUninitialize() };
   }
}

trait PcmOutput {
   fn capacity(&self) -> u32;
   fn pending(&self) -> Option<u32>;
   fn submit(&self, frames: u32, samples: &[f32]) -> Option<()>;
   fn start(&self) -> Option<()>;
}

struct WasapiOutput {
   render: IAudioRenderClient,
   client: IAudioClient,
   capacity: u32,
   channels: usize,
}

impl WasapiOutput {
   fn open(pcm: &Pcm) -> Option<Self> {
      let align = pcm.channels.checked_mul(4)?;
      let format = WAVEFORMATEX {
         wFormatTag: u16::try_from(WAVE_FORMAT_IEEE_FLOAT).ok()?,
         nChannels: pcm.channels,
         nSamplesPerSec: pcm.rate,
         nAvgBytesPerSec: pcm.rate.checked_mul(u32::from(align))?,
         nBlockAlign: align,
         wBitsPerSample: 32,
         cbSize: 0,
      };
      let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY | AUDCLNT_STREAMFLAGS_NOPERSIST;
      // SAFETY: the calling worker has initialized COM. All structures are valid for their calls.
      // Only a new shared-mode render stream is initialized. No system or Discord setting is modified.
      unsafe {
         let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER).ok()?;
         let device = devices.GetDefaultAudioEndpoint(eRender, eMultimedia).ok()?;
         let client: IAudioClient = device.Activate(CLSCTX_INPROC_SERVER, None).ok()?;
         client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER_DURATION_100_NS, 0, &format, Some(&PREVIEW_SESSION)).ok()?;
         let capacity = client.GetBufferSize().ok()?;
         if capacity == 0 {
            return None;
         }
         let render = client.GetService().ok()?;
         Some(Self { render, client, capacity, channels: pcm.channels.into() })
      }
   }
}

impl PcmOutput for WasapiOutput {
   fn capacity(&self) -> u32 { self.capacity }

   fn pending(&self) -> Option<u32> {
      // SAFETY: the stream is initialized and all calls are on its worker thread.
      unsafe { self.client.GetCurrentPadding() }.ok()
   }

   fn submit(&self, frames: u32, samples: &[f32]) -> Option<()> {
      if frames == 0 || frames as usize * self.channels != samples.len() {
         return None;
      }
      // SAFETY: GetBuffer returns space for exactly these frames in the initialized float format.
      // The Windows render buffer is separate from the caller's samples and must be released here.
      unsafe {
         let buffer = self.render.GetBuffer(frames).ok()?;
         if buffer.is_null() {
            let _ = self.render.ReleaseBuffer(0, 0);
            return None;
         }
         ptr::copy_nonoverlapping(samples.as_ptr().cast::<u8>(), buffer, size_of_val(samples));
         self.render.ReleaseBuffer(frames, 0).ok()
      }
   }

   fn start(&self) -> Option<()> {
      // SAFETY: the stream is initialized, prefilled and owned by this worker.
      unsafe { self.client.Start() }.ok()
   }
}

impl Drop for WasapiOutput {
   fn drop(&mut self) {
      // SAFETY: both calls address only the PCM stream initialized by this worker.
      unsafe {
         let _ = self.client.Stop();
         let _ = self.client.Reset();
      }
   }
}

pub(super) fn play(pcm: &Pcm, current: &dyn Fn() -> bool, live: &dyn Fn() -> bool) -> ResultKind {
   if !current() {
      return ResultKind::Stale;
   }
   let Some(_apartment) = Apartment::enter() else { return ResultKind::Unavailable };
   let Some(output) = WasapiOutput::open(pcm) else { return ResultKind::Unavailable };
   feed(pcm, &output, current, live, || thread::sleep(POLL))
}

fn feed(
   pcm: &Pcm, output: &impl PcmOutput, current: &dyn Fn() -> bool, live: &dyn Fn() -> bool, mut wait: impl FnMut(),
) -> ResultKind {
   let channels = usize::from(pcm.channels);
   let queue = output.capacity().min(pcm.rate * QUEUE_MILLIS / 1000);
   let mut cursor = 0;
   while live() {
      let Some(pending) = output.pending() else { return ResultKind::Failed };
      if cursor == pcm.samples.len() && pending == 0 {
         return ResultKind::Played;
      }
      let frames = (queue.saturating_sub(pending) as usize).min((pcm.samples.len() - cursor) / channels);
      if frames != 0 {
         let end = cursor + frames * channels;
         if !live() {
            break;
         }
         let Ok(frames) = u32::try_from(frames) else { return ResultKind::Failed };
         if output.submit(frames, &pcm.samples[cursor..end]).is_none() {
            return ResultKind::Failed;
         }
         if cursor == 0 {
            if !current() {
               break;
            }
            if output.start().is_none() {
               return ResultKind::Failed;
            }
         }
         cursor = end;
      }
      wait();
   }
   ResultKind::Stale
}

#[cfg(test)]
mod tests {
   use std::cell::{Cell, RefCell};
   use super::*;

   #[derive(Default)]
   struct Output {
      pending: Cell<u32>,
      started: Cell<usize>,
      writes: RefCell<Vec<usize>>,
   }

   impl PcmOutput for Output {
      fn capacity(&self) -> u32 { 48_000 }
      fn pending(&self) -> Option<u32> { Some(self.pending.get()) }
      fn submit(&self, frames: u32, samples: &[f32]) -> Option<()> {
         assert_eq!(frames as usize, samples.len());
         self.pending.set(self.pending.get() + frames);
         self.writes.borrow_mut().push(samples.len());
         Some(())
      }
      fn start(&self) -> Option<()> {
         assert!(self.pending.get() > 0);
         self.started.set(self.started.get() + 1);
         Some(())
      }
   }

   fn clip() -> Pcm { Pcm { samples: vec![0.1; 4_000], rate: 48_000, channels: 1 } }

   #[test]
   fn queues_at_most_forty_milliseconds_and_waits_until_playback_drains() {
      let output = Output::default();
      let result = feed(&clip(), &output, &|| true, &|| true, || output.pending.set(0));
      assert_eq!(result, ResultKind::Played);
      assert_eq!(*output.writes.borrow(), [1_920, 1_920, 160]);
      assert_eq!(output.started.get(), 1);
      assert_eq!(output.pending.get(), 0);
   }

   #[test]
   fn invalidation_stops_submitting_and_cancels_even_if_the_render_buffer_has_data() {
      let output = Output::default();
      let live = Cell::new(true);
      let result = feed(&clip(), &output, &|| true, &|| live.get(), || live.set(false));
      assert_eq!(result, ResultKind::Stale);
      assert_eq!(*output.writes.borrow(), [1_920]);
      assert_eq!(output.started.get(), 1);
   }

   #[test]
   fn refuses_to_start_the_stream_if_the_scope_changes_after_prefill() {
      let output = Output::default();
      let result = feed(&clip(), &output, &|| false, &|| true, || panic!("started a stale stream"));
      assert_eq!(result, ResultKind::Stale);
      assert_eq!(output.started.get(), 0);
   }
}
