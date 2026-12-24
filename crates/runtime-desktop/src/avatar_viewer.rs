//! Avatars in the media viewer with copy and save, for
//! `phoenix.ui.unlockAvatarViewer`, and any picture in it, for
//! `ui.open-image`.
//!
//! libdiscord builds the `ViewerStart` an avatar opens with copying and
//! saving turned off and the viewer's options hidden, where an attachment has
//! them on. While a plugin holds the unlock, a detour on that builder turns
//! them on once it returns, so the viewer's menu and buttons offer what they
//! do for an attachment.
//!
//! A picture opens as the user's own avatar whose URL the same detour swaps,
//! which the builder names its one item by.

use std::{
   cell::RefCell,
   ffi::c_void,
   sync::{
      Mutex,
      OnceLock,
      PoisonError,
      atomic::{
         AtomicBool,
         Ordering,
      },
   },
};

use phoenix_hook::image::Image;
use phoenix_runtime::UiRefusal;
use phoenix_sigs::locate::media_viewer::{
   AvatarViewer,
   Opener,
};

/// `fn(out: &mut ViewerStart, url, len, animated, options) -> out`. The small
/// arguments ride in whole registers or stack slots, so they pass through as
/// `usize`.
type BuildFn = unsafe extern "C" fn(*mut u8, usize, usize, usize, usize) -> *mut u8;

static ORIGINAL: OnceLock<BuildFn> = OnceLock::new();
static FOUND: OnceLock<AvatarViewer> = OnceLock::new();
static UNLOCKED: AtomicBool = AtomicBool::new(false);

/// `fn(source, layers, window, app) -> bool`.
type OpenFn = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void) -> bool;

static OPENER: OnceLock<(Opener, OpenFn)> = OnceLock::new();
/// The picture waiting for the main window's next render.
static WAITING: Mutex<Option<String>> = Mutex::new(None);

thread_local! {
   /// The picture opening on this thread right now.
   static OPENING: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Room for a `ViewerSource`, 0x60 bytes on 2.0.101321.
#[cfg(any(x86_desktop, target_os = "macos"))]
const SOURCE: usize = 0x100;

/// Hooks the avatar viewer's builder from [`crate::prepare`].
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = match crate::located::AVATAR_VIEWER.get(ix) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("avatar viewer: {err}, avatars stay locked");
         return;
      },
   };
   let _ = FOUND.set(found);
   // SAFETY: runs before Discord's threads, and `build` has the builder's ABI
   // with the return slot first.
   if let Some(original) = unsafe {
      crate::hook_sret::<BuildFn>(
         image,
         found.build,
         build as *const () as usize,
         "avatar viewer",
      )
   } {
      let _ = ORIGINAL.set(original);
      log::info!("avatar viewer: hooked the builder @ {:#x}", found.build);
      #[cfg(all(x86_desktop, any(windows, target_os = "linux")))]
      match crate::located::VIEWER_OPENER.get(ix) {
         Ok(opener) if opener.user.max(opener.guild) + 8 <= SOURCE => {
            // SAFETY: `sigs` found the opener, whose signature `OpenFn` spells.
            let open = unsafe { std::mem::transmute::<usize, OpenFn>(opener.open) };
            let _ = OPENER.set((opener, open));
         },
         Ok(opener) => log::warn!("avatar viewer: {opener:x?} is no source, pictures stay shut"),
         Err(err) => log::warn!("avatar viewer: {err}, pictures stay shut"),
      }
   }
}

/// Opens the picture at `url` at the main window's next render, which it asks
/// for.
pub fn open(url: &str) -> Result<(), UiRefusal> {
   if OPENER.get().is_none() {
      return Err(UiRefusal::NotFoundInThisBuild);
   }
   *WAITING.lock().unwrap_or_else(PoisonError::into_inner) = Some(url.to_owned());
   crate::modal::refresh_overlays();
   Ok(())
}

/// Opens the picture waiting for the main window.
///
/// # Safety
///
/// `window` and `app` are the main window's live `&mut Window` and `&mut App`
/// in its overlay render, on GPUI's UI thread.
#[cfg(any(x86_desktop, target_os = "macos"))]
pub unsafe fn deliver(window: *mut c_void, app: *mut c_void) {
   let Some((opener, open)) = OPENER.get() else {
      return;
   };
   if window.is_null() || app.is_null() {
      return;
   }
   let waiting = WAITING
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .take();
   let Some(url) = waiting else {
      return;
   };
   let Some(me) = phoenix_runtime::account::current_user() else {
      log::warn!("avatar viewer: no account is signed in, the picture stays shut");
      return;
   };
   let mut source = [0u64; SOURCE / 8];
   source[0] = opener.avatar;
   source[opener.user / 8] = me;
   // An empty `Vec`: no capacity, a dangling pointer, no items.
   let mut layers = [0usize, std::ptr::dangling::<u64>().addr(), 0];
   OPENING.set(Some(url));
   // SAFETY: the caller's live Window and App, an avatar source whose guild is
   // `None` and which owns nothing, and a `Vec` without an allocation.
   let shown = unsafe {
      open(
         source.as_mut_ptr().cast(),
         layers.as_mut_ptr().cast(),
         window,
         app,
      )
   };
   OPENING.set(None);
   if !shown {
      log::warn!("avatar viewer: Discord did not open the picture");
   }
}

/// Whether the builder is hooked.
pub fn ready() -> bool {
   ORIGINAL.get().is_some()
}

/// Turns the unlock on or off for the avatars opened from now on.
pub fn unlock(on: bool) {
   UNLOCKED.store(on, Ordering::Release);
}

extern "C" fn build(
   out: *mut u8,
   url: usize,
   len: usize,
   animated: usize,
   options: usize,
) -> *mut u8 {
   // The jump is written just before `ORIGINAL` is set, all before Discord
   // runs.
   let original = *ORIGINAL.wait();
   let picture = OPENING.take();
   let (url, len) = picture.as_ref().map_or((url, len), |picture| {
      (picture.as_ptr().addr(), picture.len())
   });
   // SAFETY: the trampoline runs the original with Phoenix's arguments, or a
   // URL of ours it copies before `picture` is dropped.
   let returned = unsafe { original(out, url, len, animated, options) };
   if (picture.is_some() || UNLOCKED.load(Ordering::Acquire))
      && !returned.is_null()
      && let Some(found) = FOUND.get()
   {
      // SAFETY: `returned` is the `ViewerStart` just built, whose one item
      // the builder allocated, at the offsets the locator read.
      unsafe { open_up(returned, found) };
   }
   returned
}

/// Shows the viewer's options and lets the avatar be copied and saved.
///
/// # Safety
///
/// `start` is a live `ViewerStart` laid out as `found` says.
const unsafe fn open_up(start: *mut u8, found: &AvatarViewer) {
   // SAFETY: forwarded from the caller. The flags are `bool`s, and the items
   // pointer is the `Vec`'s, never null once built.
   unsafe {
      start.offset(found.hide_options).write(0);
      let item = start.offset(found.items).cast::<*mut u8>().read_unaligned();
      if !item.is_null() {
         item.offset(found.copy).write(1);
         item.offset(found.save).write(1);
      }
   }
}
