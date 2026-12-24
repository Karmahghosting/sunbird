//! Voice channel join requests for `ui.hook-voice-join-requests`.
//!
//! Hooks the functions a sidebar voice channel click reaches before Discord
//! connects. They return `()` and own nothing, so skipping one cancels the
//! join, and they carry the channel id at `arg1` from 2.0 and at `arg4` before.

use std::sync::{
   OnceLock,
   atomic::{
      AtomicBool,
      AtomicUsize,
      Ordering,
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::locate::voice_join;

/// Detour slots; builds have one join function from 2.0 and two before.
const MAX_SLOTS: usize = 4;
/// Argument words each detour forwards.
const ARGS: usize = 6;

/// A join function, five or six arguments with the channel id at
/// [`CHANNEL_ARG`]. Forwarding six words to a five-argument join is safe.
type JoinFn = unsafe extern "C" fn(usize, usize, usize, usize, usize, usize);

static WASM_ACTIVE: AtomicBool = AtomicBool::new(false);
static READY: AtomicBool = AtomicBool::new(false);
static CHANNEL_ARG: AtomicUsize = AtomicUsize::new(1);
static ORIG_JOINS: [OnceLock<JoinFn>; MAX_SLOTS] = [const { OnceLock::new() }; MAX_SLOTS];
/// The 2.0 join, `(window, channel, select, flag, cx)`, which plugins call.
#[cfg(all(windows, x86_desktop))]
static ENTRY: OnceLock<usize> = OnceLock::new();

/// Hooks the join functions from [`crate::prepare`], before Discord's threads
/// run.
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = match crate::located::get("voice_join::voice_join", || voice_join::voice_join(ix)) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("voice join: {err}");
         return;
      },
   };
   if found.channel_arg >= ARGS || found.joins.len() > MAX_SLOTS {
      log::warn!(
         "voice join: {} joins with the channel at argument {} do not fit the detours",
         found.joins.len(),
         found.channel_arg
      );
      return;
   }
   CHANNEL_ARG.store(found.channel_arg, Ordering::Relaxed);
   #[cfg(all(windows, x86_desktop))]
   if found.channel_arg == 1 && found.joins.len() == 1 {
      let _ = ENTRY.set(found.joins[0]);
   }

   let mut hooked = 0;
   for (slot, &addr) in found.joins.iter().enumerate() {
      // SAFETY: runs before Discord's threads, and each detour forwards six
      // argument words, at least as many as the join reads.
      if let Some(orig) =
         unsafe { crate::hook::<JoinFn>(image, addr, DETOURS[slot] as usize, "voice join") }
      {
         let _ = ORIG_JOINS[slot].set(orig);
         hooked += 1;
      }
   }
   if hooked != found.joins.len() {
      log::warn!(
         "voice join: hooked {hooked}/{} joins, leaving it off",
         found.joins.len()
      );
      return;
   }
   READY.store(true, Ordering::Release);
   log::info!("voice join: hooked {hooked} joins");
}

pub fn ready() -> bool {
   READY.load(Ordering::Acquire)
}

/// Joins `channel` the way a channel list click does, without opening its
/// view. Goes through the detour, so join handlers still see it.
#[cfg(all(windows, x86_desktop))]
pub fn join(channel: u64) -> Result<(), phoenix_runtime::discord::DiscordError> {
   type EntryFn = unsafe extern "C" fn(*mut std::ffi::c_void, u64, bool, bool, *mut std::ffi::c_void);
   let entry = *ENTRY.get().ok_or(phoenix_runtime::discord::DiscordError::NotInBuild {
      what: "the voice channel join",
   })?;
   crate::gpui_actions::with_window(move |window, app| {
      // SAFETY: the located 2.0 join with the main window's live Window and
      // App in its overlay render, as its own click listeners pass them.
      unsafe { std::mem::transmute::<usize, EntryFn>(entry)(window, channel, false, false, app) };
      Ok(())
   })
}

pub fn set_wasm_active(active: bool) {
   WASM_ACTIVE.store(active, Ordering::Release);
}

fn allow(channel_id: u64) -> bool {
   if !WASM_ACTIVE.load(Ordering::Acquire) {
      return true;
   }
   std::panic::catch_unwind(|| phoenix_runtime::wasm_voice_join(channel_id)).unwrap_or(true)
}

fn run_join(slot: usize, args: [usize; ARGS]) {
   let original = *ORIG_JOINS[slot].wait();
   let channel_id = args[CHANNEL_ARG.load(Ordering::Relaxed)] as u64;
   if !allow(channel_id) {
      return;
   }
   let [a0, a1, a2, a3, a4, a5] = args;
   // SAFETY: the trampoline runs the join with Phoenix's arguments.
   unsafe { original(a0, a1, a2, a3, a4, a5) }
}

macro_rules! detours {
   ($($join:ident => $slot:expr),+ $(,)?) => {
      $(
         extern "C" fn $join(a0: usize, a1: usize, a2: usize, a3: usize, a4: usize, a5: usize) {
            run_join($slot, [a0, a1, a2, a3, a4, a5]);
         }
      )+

      const DETOURS: [*const (); MAX_SLOTS] = [$($join as *const (),)+];
   };
}

detours! {
   join_0 => 0,
   join_1 => 1,
   join_2 => 2,
   join_3 => 3,
}
