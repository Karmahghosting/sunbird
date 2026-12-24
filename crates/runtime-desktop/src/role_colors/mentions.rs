//! User mentions in messages. Discord draws a role's mention in its color and
//! a user's in none, so a user's mention style is handed over as a role's,
//! and Discord works the text and pill out itself, keeping to the user's own
//! role color setting.

use std::sync::OnceLock;

use phoenix_hook::image::Image;
use phoenix_runtime::RoleColorPlace;
use phoenix_sigs::locate::role_colors::{
   self,
   MentionStyle,
};

/// The tags of a style's mention.
const ROLE: u32 = 0;
const PLAIN: u32 = 2;

type StyleAt = unsafe extern "C" fn(*mut u8, *const u8, usize) -> *mut u8;

static HOOK: OnceLock<(MentionStyle, StyleAt)> = OnceLock::new();

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = match crate::located::get("role_colors::mention_style", || {
      role_colors::mention_style(ix)
   }) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("role colors: {err}, mentions keep their color");
         return;
      },
   };
   // SAFETY: runs before Discord's threads; the detour has the target's ABI.
   let orig = unsafe {
      crate::hook::<StyleAt>(
         image,
         found.style_at,
         style_at_detour as *const () as usize,
         "role colors: mentions",
      )
   };
   if let Some(orig) = orig {
      let _ = HOOK.set((found, orig));
      log::info!("role colors: hooked mention styles @ {:#x}", found.style_at);
   }
}

pub fn ready() -> bool {
   HOOK.get().is_some()
}

unsafe extern "C" fn style_at_detour(out: *mut u8, markup: *const u8, at: usize) -> *mut u8 {
   let (found, orig) = HOOK.wait();
   // SAFETY: the caller's own arguments.
   let style = unsafe { orig(out, markup, at) };
   if !super::shows(RoleColorPlace::Mentions) {
      return style;
   }
   // SAFETY: the original just filled `out`, and the locator decoded these
   // fields from Discord's own reads and writes of them.
   unsafe {
      if out.offset(found.tag).cast::<u32>().read_unaligned() == PLAIN
         && let Some(user) = user_at(found, markup, at)
         && let message = crate::accessories::current_rendering_message_id()
         && message != 0
         && let Some(color) = super::Label::Mention(message, user).color()
      {
         out.offset(found.tag).cast::<u32>().write_unaligned(ROLE);
         out.offset(found.color)
            .cast::<u32>()
            .write_unaligned(super::mention(color, message));
      }
   }
   style
}

/// The user whose mention covers byte `at` of `markup`.
///
/// # Safety
///
/// `markup` is the live markup the style was asked of.
unsafe fn user_at(found: &MentionStyle, markup: *const u8, at: usize) -> Option<u64> {
   // SAFETY: the links are a live `Vec` of `stride`-sized records, each a
   // range, a kind and what the kind carries.
   unsafe {
      let [links, count] = markup
         .offset(found.links)
         .cast::<[usize; 2]>()
         .read_unaligned();
      if links == 0 || count > 16_384 {
         return None;
      }
      let links = std::ptr::with_exposed_provenance::<u8>(links);
      (0..count)
         .map(|i| links.add(i * found.stride))
         .find(|link| {
            let [start, end] = link.cast::<[usize; 2]>().read_unaligned();
            (start..end).contains(&at)
         })
         .and_then(|link| {
            let [kind, id] = link.offset(found.kind).cast::<[u64; 2]>().read_unaligned();
            (kind == found.user).then_some(id)
         })
   }
}
