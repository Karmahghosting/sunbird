//! User mentions in the message box, drawn the way Discord draws a role's
//! there: in its color on a fainter one of it.

use std::{
   cell::Cell,
   ffi::c_void,
   sync::OnceLock,
};

use phoenix_hook::image::Image;
use phoenix_runtime::RoleColorPlace;
use phoenix_sigs::locate::role_colors;

/// Discord's `Option` of a color: a tag and four floats.
type RoleColor = [u32; 5];
type Colors = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
type Style = unsafe extern "C" fn(*mut c_void, *const RoleColor, bool, *mut c_void) -> *mut c_void;
type Convert = unsafe extern "C" fn(*mut RoleColor, u32, u32, *mut c_void) -> *mut RoleColor;

struct Hook {
   style:   Style,
   convert: Convert,
}

type Tooltip = unsafe extern "C" fn(*const u64) -> *mut c_void;
static TOOLTIP: OnceLock<Tooltip> = OnceLock::new();
static HOOK: OnceLock<Hook> = OnceLock::new();
/// What the two calls went to, at rest and under the pointer. One stays hooked
/// when the other fails.
static PLAIN: [OnceLock<Colors>; 2] = [const { OnceLock::new() }; 2];

thread_local! {
   /// The color of the user whose pill is being built.
   static USER: Cell<Option<u32>> = const { Cell::new(None) };
}

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = match crate::located::get("role_colors::composer_mention", || {
      role_colors::composer_mention(ix)
   }) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("role colors: {err}, mentions in the message box keep their color");
         return;
      },
   };
   // SAFETY: the tooltip call takes a three-word capture and returns its Arc.
   let Some(tooltip) = (unsafe {
      crate::hook_call::<Tooltip>(
         image,
         found.tooltip,
         tooltip_detour as *const () as usize,
         "role colors: mention tooltip",
      )
   }) else {
      return;
   };
   let _ = TOOLTIP.set(tooltip);
   let hooked = [rest_detour as Colors, hovered_detour]
      .into_iter()
      .zip(found.colors)
      .zip(&PLAIN)
      .all(|((detour, site), plain)| {
         // SAFETY: runs before Discord's threads; the detour has the ABI of
         // both calls.
         let original = unsafe {
            crate::hook_call::<Colors>(
               image,
               site,
               detour as *const () as usize,
               "role colors: message box mentions",
            )
         };
         original.is_some_and(|original| plain.set(original).is_ok())
      });
   if hooked {
      // SAFETY: the locator decoded what Discord's role pills pass to both.
      let (style, convert) = unsafe {
         (
            std::mem::transmute::<usize, Style>(found.style),
            std::mem::transmute::<usize, Convert>(found.color),
         )
      };
      let _ = HOOK.set(Hook { style, convert });
      log::info!(
         "role colors: hooked message box mentions @ {:#x}",
         found.tooltip
      );
   }
}

unsafe extern "C" fn tooltip_detour(fields: *const u64) -> *mut c_void {
   let mut color = None;
   if super::shows(RoleColorPlace::Mentions) && HOOK.get().is_some() {
      // SAFETY: the tooltip captures (Option<guild>, user). The guild payload
      // is initialized only when its tag is Some.
      unsafe {
         if fields.read() == 1 {
            color = super::Label::Member(fields.add(1).read(), fields.add(2).read())
               .color()
               .map(|role| super::mention(role, 0));
         }
      }
   }
   USER.set(color);
   // SAFETY: the original capture is passed through unchanged.
   unsafe { TOOLTIP.wait()(fields) }
}

unsafe extern "C" fn rest_detour(out: *mut c_void, cx: *mut c_void) -> *mut c_void {
   // SAFETY: the call's own arguments.
   unsafe { colors(0, out, cx) }
}

unsafe extern "C" fn hovered_detour(out: *mut c_void, cx: *mut c_void) -> *mut c_void {
   // SAFETY: the call's own arguments.
   unsafe { colors(1, out, cx) }
}

unsafe fn colors(state: usize, out: *mut c_void, cx: *mut c_void) -> *mut c_void {
   const SOME: u32 = 1;
   let (Some(hook), Some(rgb)) = (HOOK.get(), USER.get()) else {
      // SAFETY: the call's own arguments.
      return unsafe { (PLAIN[state].wait())(out, cx) };
   };
   let mut color = RoleColor::default();
   // SAFETY: what Discord's role pills do with a role's color, with the same
   // `out` and context. A setting that hides role colors leaves no color,
   // which Discord styles as a plain pill.
   unsafe {
      (hook.convert)(&raw mut color, SOME, rgb, cx);
      (hook.style)(out, &raw const color, state == 1, cx)
   }
}
