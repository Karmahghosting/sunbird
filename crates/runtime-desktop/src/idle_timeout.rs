//! The go-idle timeout the `idle-timeout-<minutes>` tweak sets, on Windows.
//!
//! Discord's input watcher asks `GetLastInputInfo` every 10 seconds whether
//! there was input since it last looked, and goes idle 10 minutes after the
//! last time there was. The detour reports the last input later than it was:
//! by the held timeout less those 10 minutes, so the watcher still sees input
//! until then, or as just now for 0, so it never stops seeing it.

use std::sync::atomic::{
   AtomicBool,
   AtomicU32,
   Ordering,
};

use phoenix_runtime::Tweak;

const MINUTE_MS: u32 = 60_000;

/// What the detour takes off the time since the last input, in milliseconds:
/// the held timeout less Discord's own, all of it for a timeout of 0, and
/// nothing while no plugin holds one.
static EXTRA_MS: AtomicU32 = AtomicU32::new(0);
static HOOKED: AtomicBool = AtomicBool::new(false);

pub fn ready() -> bool {
   HOOKED.load(Ordering::Acquire)
}

/// Goes idle after the longest of `held`, each in minutes and 0 meaning
/// never, or after Discord's own 10 minutes when it is empty.
pub fn set(held: impl IntoIterator<Item = u16>) {
   EXTRA_MS.store(delay(held), Ordering::Release);
}

fn delay(held: impl IntoIterator<Item = u16>) -> u32 {
   held
      .into_iter()
      .map(|minutes| {
         match minutes {
            0 => u32::MAX,
            _ => u32::from(minutes.saturating_sub(Tweak::DISCORD_IDLE_MINUTES)) * MINUTE_MS,
         }
      })
      .max()
      .unwrap_or(0)
}

/// Both Windows tick counts wrap after about 49.7 days.
#[cfg(any(windows, test))]
const fn reported(now: u32, last: u32, extra: u32) -> u32 {
   now.wrapping_sub(now.wrapping_sub(last).saturating_sub(extra))
}

#[cfg(windows)]
pub mod windows {
   use std::{
      ffi::c_void,
      ptr::{
         NonNull,
         null_mut,
      },
      sync::atomic::{
         AtomicPtr,
         Ordering,
      },
   };

   use phoenix_hook::Inline;

   use super::{
      EXTRA_MS,
      HOOKED,
      reported,
   };

   static ORIGINAL: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

   /// `LASTINPUTINFO`.
   #[repr(C)]
   struct LastInputInfo {
      size: u32,
      time: u32,
   }

   type GetLastInputInfo = unsafe extern "system" fn(info: *mut LastInputInfo) -> i32;

   #[link(name = "kernel32")]
   unsafe extern "system" {
      fn GetModuleHandleA(name: *const u8) -> *mut c_void;
      fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
      fn GetTickCount() -> u32;
   }

   /// Hooks `GetLastInputInfo` from [`crate::prepare`], before Discord's
   /// threads run.
   pub fn install() {
      // SAFETY: Discord imports user32 and its module name is NUL-terminated.
      let module = unsafe { GetModuleHandleA(c"user32.dll".as_ptr().cast()) };
      if module.is_null() {
         log::warn!("idle timeout: user32 is not loaded, Discord keeps its own");
         return;
      }
      // SAFETY: a live module and a NUL-terminated name.
      let target =
         NonNull::new(unsafe { GetProcAddress(module, c"GetLastInputInfo".as_ptr().cast()) });
      let detour = NonNull::new((detour as *const ()).cast_mut().cast());
      let (Some(target), Some(detour)) = (target, detour) else {
         log::warn!("idle timeout: no GetLastInputInfo in user32, Discord keeps its own");
         return;
      };
      // SAFETY: before Discord's threads run; the detour has
      // GetLastInputInfo's signature and reads the original from the slot
      // sunhook fills first.
      match unsafe { Inline::attach_into(target, detour, &ORIGINAL) } {
         Ok(_) => {
            HOOKED.store(true, Ordering::Release);
         },
         Err(err) => log::warn!("idle timeout: {err}, Discord keeps its own"),
      }
   }

   unsafe extern "system" fn detour(info: *mut LastInputInfo) -> i32 {
      // SAFETY: sunhook stores the original before the jump goes in.
      let original = unsafe {
         std::mem::transmute::<*mut c_void, GetLastInputInfo>(ORIGINAL.load(Ordering::Acquire))
      };
      // SAFETY: the caller's argument, as GetLastInputInfo takes it.
      let got = unsafe { original(info) };
      let extra = EXTRA_MS.load(Ordering::Acquire);
      if got != 0 && extra != 0 {
         // SAFETY: the original just filled the caller's LASTINPUTINFO.
         unsafe { (*info).time = reported(GetTickCount(), (*info).time, extra) };
      }
      got
   }
}

#[cfg(test)]
mod tests {
   use super::{
      MINUTE_MS,
      delay,
      reported,
   };

   #[test]
   fn never_beats_the_longest_finite_timeout() {
      assert_eq!(delay([15, 30]), 20 * MINUTE_MS);
      assert_eq!(delay([0, u16::MAX]), u32::MAX);
      assert_eq!(delay([u16::MAX, 0]), u32::MAX);
      assert!(delay([u16::MAX]) < u32::MAX);
      assert_eq!(delay([10]), 0);
      assert_eq!(delay([]), 0);
   }

   #[test]
   fn reports_input_until_the_extra_time_elapses_even_across_tick_wrap() {
      let extra = delay([25]);
      let last = u32::MAX - 4 * MINUTE_MS;
      let until = last.wrapping_add(extra);
      assert_eq!(reported(0, last, extra), 0);
      assert_eq!(reported(until, last, extra), until);
      assert_eq!(reported(until + MINUTE_MS, last, extra), until);
      assert_eq!(reported(until, last, delay([])), last);
      assert_eq!(reported(until, last, delay([0])), until);
   }
}
