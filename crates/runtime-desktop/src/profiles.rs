//! Member name decorations (`Decoration::MemberName`) beside the display name
//! in profiles (mini-profile popouts, the DM side profile, the full profile
//! modal) and in the friends widget (`overlay-friends-widget`, not the
//! Friends page, which renders its rows elsewhere). Both views register as
//! [`Target::Profiles`], which [`crate::members::Place::redraw`] repaints.

use std::{
   ffi::c_void,
   sync::OnceLock,
};

use phoenix_hook::image::Image;
use phoenix_sigs::locate::{
   Frame,
   profiles::{
      FriendRow,
      ProfileAt,
      ProfileName,
   },
};

use crate::{
   members::{
      MEMBERS,
      MIN_SNOWFLAKE,
      callee_at,
      decorate,
   },
   redraw::{
      self,
      Target,
   },
};

const PROFILE_ICON_SIZE: f32 = 18.0;
const FRIEND_LEAD: f32 = 0.0;

type NodeAddFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
type ItemsCenterFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type DivChildFn = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void;

static PROFILE: OnceLock<(ProfileName, NodeAddFn)> = OnceLock::new();
static FRIEND: OnceLock<(FriendRow, DivChildFn)> = OnceLock::new();

/// Hooks the profile name and the friend row name.
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   match crate::located::PROFILE_NAME.get(ix) {
      Ok(found) => {
         let kept = match found.profile {
            ProfileAt::Slot(_) => None,
            ProfileAt::Kept(kept) => Some(kept),
         };
         let island = island(image, 2, found.frame, kept);
         let detour = profile_detour as *const () as usize;
         // SAFETY: runs from `prepare` before Discord threads execute. The add
         // reads only its first two arguments, so the island may fill the next
         // two, and the detour forwards both to the original, which `keep`
         // stores as the call's own `(node, child) -> node` first.
         let hooked = unsafe {
            hook(image, found.site, &island, detour, |orig| {
               let _ = PROFILE.set((found, std::mem::transmute::<usize, NodeAddFn>(orig)));
            })
         };
         if hooked {
            log::info!(
               "desktop profiles: hooked the profile name @ {:#x}",
               found.site
            );
         }
      },
      Err(err) => log::warn!("desktop profiles: profile name unavailable: {err}"),
   }
   match crate::located::FRIEND_ROW.get(ix) {
      Ok(found) => {
         let island = island(image, 3, found.frame, None);
         let detour = friend_detour as *const () as usize;
         // SAFETY: as above, for `Div::child`'s `(out, div, child) -> out` and
         // the frame in the fourth argument.
         let hooked = unsafe {
            hook(image, found.site, &island, detour, |orig| {
               let _ = FRIEND.set((found, std::mem::transmute::<usize, DivChildFn>(orig)));
            })
         };
         if hooked {
            log::info!(
               "desktop profiles: hooked the friend name @ {:#x}",
               found.site
            );
         }
      },
      Err(err) => log::warn!("desktop profiles: friend row unavailable: {err}"),
   }
}

/// Island code handing the detour `frame` after the target's `args`
/// arguments, then `kept`.
fn island(image: &Image<'_>, args: usize, frame: Frame, kept: Option<Frame>) -> Vec<u8> {
   let abi = phoenix_hook::x86::Abi::of(image);
   let mut code = frame.island(abi.arg(args));
   if let Some(kept) = kept {
      code.extend(kept.island(abi.arg(args + 1)));
   }
   code
}

/// Points the call at `site` to `detour` once `keep` has stored the call's
/// original target.
///
/// # Safety
///
/// As [`Image::hook_call`], and `keep` may transmute the target to the
/// detour's original.
unsafe fn hook(
   image: &Image<'static>,
   site: usize,
   island: &[u8],
   detour: usize,
   keep: impl FnOnce(usize),
) -> bool {
   let Some(target) = callee_at(image, site) else {
      log::warn!("desktop profiles: call @ {site:#x} not decoded");
      return false;
   };
   keep(target);
   // SAFETY: forwarded from the caller.
   match unsafe { image.hook_call(site, island, detour) } {
      Ok(_) => true,
      Err(err) => {
         log::warn!("desktop profiles: hook @ {site:#x} failed: {err}");
         false
      },
   }
}

/// The user id at `[base + offset]`, through the pointer at `[base + slot]`
/// first when there is a slot.
///
/// # Safety
///
/// `base` and the slot's pointer address what the locator decoded.
unsafe fn user_at(base: *const u8, slot: Option<usize>, offset: usize) -> Option<u64> {
   // SAFETY: forwarded from the caller.
   let owner = slot.map_or(base, |slot| unsafe {
      base.add(slot).cast::<*const u8>().read_unaligned()
   });
   if owner.is_null() {
      return None;
   }
   // SAFETY: forwarded from the caller.
   let id = unsafe { owner.add(offset).cast::<u64>().read_unaligned() };
   (id >= MIN_SNOWFLAKE).then_some(id)
}

/// Registers the view rendering now as [`Target::Profiles`].
///
/// # Safety
///
/// On GPUI's UI thread, with `frame` holding the render's Window at `window`.
unsafe fn capture(frame: *const u8, window: Option<usize>) {
   if let Some(slot) = window {
      // SAFETY: forwarded from the caller.
      unsafe {
         let window = frame.add(slot).cast::<*mut c_void>().read_unaligned();
         redraw::capture(Target::Profiles, window);
      }
   }
}

unsafe extern "C" fn profile_detour(
   node: *mut c_void,
   child: *mut c_void,
   frame: *const u8,
   kept: *const u8,
) -> *mut c_void {
   let Some((found, orig)) = PROFILE.get() else {
      return node;
   };
   // SAFETY: forwards the add's own arguments.
   let node = unsafe { orig(node, child) };
   if node.is_null() || frame.is_null() {
      return node;
   }
   // SAFETY: the island hands the render's frame, which holds its Window at
   // the decoded slot, on the UI thread.
   unsafe { capture(frame, found.window) };
   if !MEMBERS.active() {
      return node;
   }
   let (base, slot) = match found.profile {
      ProfileAt::Slot(slot) => (frame, Some(slot)),
      ProfileAt::Kept(_) => (kept, None),
   };
   // SAFETY: the profile pointer is where the locator found it at this call,
   // and the profile keeps its user's id at `user_offset`.
   let Some(user_id) = (unsafe { user_at(base, slot, found.user_offset) }) else {
      return node;
   };
   let Ok(Some(drawn)) = std::panic::catch_unwind(|| MEMBERS.lookup(user_id)) else {
      return node;
   };
   if drawn
      .iter()
      .all(|item| item.text.is_empty() && item.icons.is_empty())
   {
      return node;
   }
   // SAFETY: `items_center` takes the node's handle and returns the one to
   // use from then on, which keeps the icons centered on the name's line.
   let node = found.items_center.map_or(node, |items_center| unsafe {
      std::mem::transmute::<usize, ItemsCenterFn>(items_center)(node)
   });
   if node.is_null() {
      return node;
   }
   // Not under `catch_unwind`: the append consumes the handle as it goes, so
   // after a panic no handle would be safe to return.
   crate::headers::append_to_node(node, drawn, PROFILE_ICON_SIZE, crate::headers::NameRow::Profile)
}

unsafe extern "C" fn friend_detour(
   out: *mut c_void,
   div: *mut c_void,
   child: *mut c_void,
   frame: *const u8,
) -> *mut c_void {
   let Some((found, orig)) = FRIEND.get() else {
      return out;
   };
   // SAFETY: forwards `Div::child`'s own arguments.
   let row = unsafe { orig(out, div, child) };
   if row.is_null() || frame.is_null() {
      return row;
   }
   // SAFETY: the island hands the row render's frame, which holds its Window
   // at the decoded slot, on the UI thread.
   unsafe { capture(frame, found.window) };
   if !MEMBERS.active() {
      return row;
   }
   // SAFETY: the row keeps its props at `props_slot`, and they keep the
   // friend's id at `user_offset`.
   if let Some(user_id) = unsafe { user_at(frame, Some(found.props_slot), found.user_offset) } {
      let _ = std::panic::catch_unwind(|| decorate(row, user_id, FRIEND_LEAD));
   }
   row
}
