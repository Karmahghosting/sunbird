//! Discord's own server icon in plugin dialogs: the server's picture, or its
//! acronym in a rounded square, from Discord's `GuildIcon`.

use std::{
   ffi::c_void,
   mem::MaybeUninit,
   sync::{
      OnceLock,
      atomic::{
         AtomicPtr,
         Ordering,
      },
   },
};

use crate::gpui::RawAnyElement;

type ClientFn = unsafe extern "C" fn(*mut c_void) -> *mut u8;
type BuildFn = unsafe extern "C" fn(*mut u8, u64, u8, *const u8, usize) -> *mut u8;
type IntoAnyFn =
   unsafe extern "C" fn(*mut RawAnyElement, *mut u8, *const c_void) -> *mut RawAnyElement;

/// The bytes [`ICON`] holds a `GuildIcon` in.
const ICON_CAP: usize = 0x100;
/// Discord's icon sizes in points, which `build` takes by index.
const SIZES: [u32; 8] = [16, 20, 24, 30, 40, 50, 64, 100];

struct Icon {
   client:   ClientFn,
   build:    BuildFn,
   into_any: IntoAnyFn,
}

static ICON: OnceLock<Icon> = OnceLock::new();
/// What the client accessor returned in the server list's last render: the
/// account's client, whose server store `build` reads.
// ponytail: kept from the last list render, so an account switch is seen only
// once the list draws again.
static CLIENT: AtomicPtr<u8> = AtomicPtr::new(std::ptr::null_mut());

pub fn install(ix: &crate::located::LazyIndex<'_>) {
   let found = crate::located::FOLDER_TOGGLE
      .get(ix)
      .and_then(|toggle| Ok((toggle.client, crate::located::GUILD_ICON.get(ix)?)));
   let (client, found) = match found {
      Ok(found) if found.1.size <= ICON_CAP => found,
      Ok((_, found)) => {
         log::warn!(
            "server icon: a {:#x}-byte GuildIcon doesn't fit",
            found.size
         );
         return;
      },
      Err(err) => {
         log::warn!("server icon: {err}");
         return;
      },
   };
   let thunk = |func: usize| {
      if crate::X86_CODE {
         Some(func)
      } else {
         phoenix_hook::image::sret_caller(func)
      }
   };
   let (Some(build), Some(into_any)) = (thunk(found.build), thunk(found.into_any)) else {
      log::warn!("server icon: no memory for its thunks");
      return;
   };
   // SAFETY: the locators found each function with the signature its type
   // names, the slot-first ones through `sret_caller` thunks on arm64.
   let icon = unsafe {
      Icon {
         client:   std::mem::transmute::<usize, ClientFn>(client),
         build:    std::mem::transmute::<usize, BuildFn>(build),
         into_any: std::mem::transmute::<usize, IntoAnyFn>(into_any),
      }
   };
   let _ = ICON.set(icon);
   log::info!("server icon: ready");
}

pub fn ready() -> bool {
   ICON.get().is_some()
}

/// Keeps the account's client from the server list's render.
///
/// # Safety
///
/// `cx` is the list render's live `Context<Rail>` on Discord's UI thread.
pub unsafe fn capture(cx: *mut c_void) {
   if let Some(icon) = ICON.get()
      && !cx.is_null()
   {
      // SAFETY: as the caller promises; the folder click hands its `cx` to
      // the same accessor.
      CLIENT.store(unsafe { (icon.client)(cx) }, Ordering::Release);
   }
}

/// Server `guild`'s icon at the largest of Discord's sizes up to `px`, in a
/// `Div` for a dialog's tree, built during a frame's render on the UI thread.
pub fn div(guild: u64, px: u32) -> Option<crate::gpui::RawDiv> {
   #[repr(C, align(16))]
   struct Buf([u8; ICON_CAP]);
   let icon = ICON.get()?;
   let client = CLIENT.load(Ordering::Acquire);
   if client.is_null() {
      return None;
   }
   let size = (0u8..)
      .zip(SIZES)
      .filter(|&(_, size)| size <= px)
      .last()
      .map_or(0, |(at, _)| at);
   let mut row = crate::gpui::h_row(0.0, false)?;
   let mut built = Buf([0; ICON_CAP]);
   let mut out = MaybeUninit::<RawAnyElement>::uninit();
   // SAFETY: `build` fills a located-size `GuildIcon`, which `built` holds,
   // from the live client the list's render returned, reading an unknown id
   // as an empty icon; `into_any` moves it into an element on the arena of
   // the frame being rendered. Neither reads the caller location on the
   // builds checked, so any live pointer does.
   unsafe {
      (icon.build)(built.0.as_mut_ptr(), guild, size, client, 0);
      (icon.into_any)(
         out.as_mut_ptr(),
         built.0.as_mut_ptr(),
         std::ptr::from_ref(std::panic::Location::caller()).cast(),
      );
   }
   // SAFETY: `into_any` wrote the element just above.
   crate::gpui::push_any(&mut row, &mut unsafe { out.assume_init() }).then_some(row)
}
