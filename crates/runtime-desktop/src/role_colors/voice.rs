//! People in voice, under their channel in the channel list.

use std::{
   ffi::c_void,
   sync::OnceLock,
};

use phoenix_hook::image::Image;
use phoenix_runtime::RoleColorPlace;
use phoenix_sigs::locate::{
   Frame,
   role_colors::{
      self,
      VoiceName,
   },
};

/// What the row picks the color of a name's box by, as far as it is read.
#[repr(C)]
struct State {
   colored: *const bool,
   color:   *const u32,
}

type PickColor = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut State) -> *mut c_void;

static HOOK: OnceLock<(VoiceName, PickColor)> = OnceLock::new();

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = match crate::located::get("role_colors::voice_name", || role_colors::voice_name(ix))
   {
      Ok(found) => found,
      Err(err) => {
         log::warn!("role colors: {err}, voice users keep their color");
         return;
      },
   };
   let abi = phoenix_hook::x86::Abi::of(image);
   let island = Frame::of(abi).island(abi.arg(3));
   // SAFETY: runs before Discord's threads; the island only sets the fourth
   // argument register, which the three-argument call does not read.
   match unsafe { image.hook_call(found.site, &island, pick_detour as *const () as usize) } {
      Ok(orig) => {
         // SAFETY: the call's own target, whose arguments the locator checked.
         let orig = unsafe { std::mem::transmute::<usize, PickColor>(orig) };
         let _ = HOOK.set((found, orig));
         log::info!("role colors: hooked voice users @ {:#x}", found.site);
      },
      Err(err) => log::warn!("role colors: voice user hook failed: {err}"),
   }
}

pub fn ready() -> bool {
   HOOK.get().is_some()
}

unsafe extern "C" fn pick_detour(
   out: *mut c_void,
   node: *mut c_void,
   state: *mut State,
   frame: *mut u8,
) -> *mut c_void {
   static COLORED: bool = true;
   let (found, orig) = HOOK.wait();
   // SAFETY: the locator decoded the slots from the row's own reads of them.
   // The row makes the state for this one call, and reads the color's slot
   // once more, for the name in the box.
   unsafe {
      let slot = |at: isize| frame.offset(at).cast::<u64>().read_unaligned();
      if super::shows(RoleColorPlace::VoiceUsers)
         && slot(found.server) == 1
         && let Some(color) = super::member_color(slot(found.guild), slot(found.user))
      {
         frame
            .offset(found.color)
            .cast::<u32>()
            .write_unaligned(color);
         (*state).colored = &raw const COLORED;
      }
      orig(out, node, state)
   }
}
