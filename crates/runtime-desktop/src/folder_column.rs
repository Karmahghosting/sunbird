//! Open server folders in a column beside the server list, for the
//! `folder-column` tweak.
//!
//! While the tweak is held, the list's entry drawer draws an open folder's tile
//! alone: [`Hidden`] zeroes the count of the folder's servers in `Rail` for the
//! one call. The list's render then sets the rail in a row beside a column that
//! draws every open folder's entry again, servers and all, through the same
//! drawer, so clicks, drags and menus there are the rail's own. The workspace
//! boxes the rail's view as wide as the rail, so its call boxing the rail grows
//! by the column, and the call boxing the user panel along with it.
//!
//! The sidebar then publishes its width past the column, for the views placed
//! beside it. The channel list's rows read their own width from that, less the
//! rail, so the published column gives the column back to them, all but the
//! calls that add the rail back for the sidebar's edge.
//!
//! A folder's own drawer opens and closes at once while the tweak is held: the
//! folder drawer's open transition reads as already settled, so neither the
//! rail's tile nor the column's servers slide. In the rail, where an open
//! folder's servers are hidden, its server area is sized as a closed one's,
//! since Discord keeps one gap of it even with no servers.
//!
//! The separate `folder-column-animation` tweak slides the whole column
//! into view without changing individual folders' transitions.

mod slide;

#[cfg(arm64_desktop)] use std::sync::atomic::AtomicUsize;
use std::{
   cell::Cell,
   ffi::c_void,
   mem::MaybeUninit,
   sync::{
      OnceLock,
      atomic::{
         AtomicBool,
         AtomicU32,
         AtomicU64,
         Ordering,
      },
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::locate::{
   channel::PublishedColumn,
   rail::{
      FolderArea,
      Folders,
   },
};

use crate::gpui::{
   self,
   RawAnyElement,
   RawDiv,
   W_FULL,
   gpui_px,
   push_any,
   push_div,
   style_div,
   v_stack,
};
#[cfg(x86_desktop)] use crate::hook_call as hook_drawer;
#[cfg(arm64_desktop)] use crate::hook_sret as hook_drawer;

/// `fn(&HashSet<u64>, &u64) -> bool`.
pub type ContainsFn = unsafe extern "C" fn(*const u8, *const u64) -> bool;
/// `fn(out, &AnyView, &mut StyleRefinement, cached: bool) -> out`, which
/// boxes a view in the workspace.
type BoxFn = unsafe extern "C" fn(*mut u8, *const u8, *mut u8, usize) -> *mut u8;
/// `f32 column(&RootModel, &App)` reading the published width. The reader it
/// calls gets its argument registers as they came, so the detour passes three.
#[cfg(not(arm64_desktop))]
type ColumnFn = unsafe extern "C" fn(usize, usize, usize) -> f32;
/// [`ColumnFn`] behind an sret caller, return slot first.
#[cfg(arm64_desktop)]
type ColumnFn = unsafe extern "C" fn(*mut u8, usize, usize, usize) -> f32;
/// `fn(out, id, open: bool, cx, window, config) -> out`, the folder drawer's
/// open transition, forwarded as its six argument words.
type TransitionFn = unsafe extern "C" fn(*mut u8, usize, usize, usize, usize, usize) -> *mut u8;
/// `fn(out, div, sliding: bool, height: &f32, progress: &f32) -> out`, which
/// sizes an open folder's server area.
type AreaFn = unsafe extern "C" fn(*mut u8, usize, usize, *const f32, *const f32) -> *mut u8;

/// The same operation with all three parameters borrowed in a closure.
#[repr(C)]
struct Captures {
   sliding:  *const u8,
   height:   *const f32,
   progress: *const f32,
}

type ClosureFn = unsafe extern "C" fn(*mut u8, usize, *const Captures) -> *mut u8;

/// A tile's servers' capacity for a lone server, and for no tile at all.
const LONE: u64 = u64::MAX;
const NO_TILE: u64 = u64::MAX - 1;
/// Where a `Vec`'s count sits past its capacity.
const VEC_LEN: isize = 16;
/// More entries or tiles than any account has servers means `Rail` was not
/// read right.
const MOST: usize = 1 << 16;
/// Space between the folders, and above and below them.
const GAP_PX: f32 = 8.0;
const PAD_PX: f32 = 12.0;
/// `AlignItems::Center`.
const ALIGN_CENTER: u8 = 4;
const OVERFLOW_SCROLL: u8 = 3;
const OVERFLOW_HIDDEN: u8 = 2;
static ANIMATE: AtomicBool = AtomicBool::new(false);
thread_local! {
   static SLIDE: Cell<slide::Slide> = Cell::default();
}
/// How long the column asks for frames after its folders change, so the
/// drawer's 150 ms open transitions run to the end.
const SETTLE_MS: u64 = 600;

static FOLDERS: OnceLock<Folders> = OnceLock::new();
static CONTAINS: OnceLock<ContainsFn> = OnceLock::new();
static BOXED: OnceLock<BoxFn> = OnceLock::new();
static COLUMN: OnceLock<ColumnFn> = OnceLock::new();
static TRANSITION: OnceLock<TransitionFn> = OnceLock::new();
static AREA: OnceLock<AreaFn> = OnceLock::new();
static CLOSURE: OnceLock<ClosureFn> = OnceLock::new();
/// Whether the published column and every call adding the rail back to it are
/// hooked, so the sidebar may publish its width past the column.
static SPANS: AtomicBool = AtomicBool::new(false);
/// The calls adding the rail back to the published column return here on
/// arm64, where the column itself is hooked.
#[cfg(arm64_desktop)]
static EDGE_RETURNS: OnceLock<Vec<usize>> = OnceLock::new();
/// The calls boxing the rail and the user panel return here on arm64, where
/// the box function itself is hooked.
#[cfg(arm64_desktop)]
static RAIL_RETURN: AtomicUsize = AtomicUsize::new(0);
#[cfg(arm64_desktop)]
static PANEL_RETURN: AtomicUsize = AtomicUsize::new(0);
/// Whether the user panel's box is hooked too.
static PANEL_BOXED: AtomicBool = AtomicBool::new(false);
/// Whether a plugin holds the tweak.
static HELD: AtomicBool = AtomicBool::new(false);
/// The column's width in pixels as `f32` bits, 0 while no column is drawn.
/// The workspace boxes the rail before the rail draws, so it reads what the
/// last render drew.
static SHOWN: AtomicU32 = AtomicU32::new(0);
/// The open folders the column drew last, and when that changed in
/// [`gpui::now_ms`].
static DRAWN: AtomicU64 = AtomicU64::new(0);
static DRAWN_AT: AtomicU64 = AtomicU64::new(0);

thread_local! {
   /// Inside a column entry, which keeps its servers.
   static IN_COLUMN: Cell<bool> = const { Cell::new(false) };
   /// While a [`Hidden`] lives, the rail draws an open folder without its
   /// servers.
   static HIDING: Cell<bool> = const { Cell::new(false) };
}

/// Finds the folders and hooks the workspace's rail box from
/// `server_list::install`, once the entries and the list render are hooked.
/// Without the box the column would draw over the channel list, so any miss
/// leaves the tweak unavailable.
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = crate::located::RAIL_FOLDERS
      .get(ix)
      .and_then(|folders| Ok((folders, crate::located::RAIL_BOXES.get(ix)?)));
   let (folders, boxes) = match found {
      Ok(found) => found,
      Err(err) => {
         log::warn!("folder column: {err}, folders stay in the rail");
         return;
      },
   };
   if !hook_boxes(image, boxes) {
      return;
   }
   hook_transition(image, ix);
   hook_area(image, ix);
   match crate::located::PUBLISHED_COLUMN.get(ix) {
      Ok(column) => SPANS.store(hook_column(image, &column), Ordering::Release),
      Err(err) => {
         log::warn!(
            "folder column: {err}, the views past the sidebar keep its width without the column"
         );
      },
   }
   // SAFETY: the locator found `contains` as the call the folder drawer asks
   // with the open set and a folder id, returning a `bool`.
   let _ = CONTAINS.set(unsafe { std::mem::transmute::<usize, ContainsFn>(folders.contains) });
   let _ = FOLDERS.set(folders);
   log::info!("folder column: ready");
}

#[cfg(not(arm64_desktop))]
fn hook_boxes(image: &Image<'static>, found: phoenix_sigs::locate::channel::RailBoxes) -> bool {
   // SAFETY: runs from `prepare` before Discord's threads; each detour takes
   // the box function's four arguments and calls it through `BOXED`.
   let rail = unsafe { image.hook_call(found.rail, &[], rail_box_call as *const () as usize) };
   let boxed = match rail {
      Ok(boxed) => boxed,
      Err(err) => {
         log::warn!("folder column: rail box call @ {:#x}: {err}", found.rail);
         return false;
      },
   };
   // SAFETY: the call's original target is the box function, of `BoxFn`'s
   // signature.
   let _ = BOXED.set(unsafe { std::mem::transmute::<usize, BoxFn>(boxed) });
   // SAFETY: as above, for the panel's call to the same function.
   match unsafe { image.hook_call(found.panel, &[], panel_box_call as *const () as usize) } {
      Ok(_) => PANEL_BOXED.store(true, Ordering::Release),
      Err(err) => log::warn!("folder column: panel box call @ {:#x}: {err}", found.panel),
   }
   true
}

#[cfg(arm64_desktop)]
fn hook_boxes(image: &Image<'static>, found: phoenix_sigs::locate::channel::RailBoxes) -> bool {
   // SAFETY: runs from `prepare` before Discord's threads; the detour takes
   // the box function's arguments, slot first, and the caller's return
   // address after them.
   let hooked =
      unsafe { image.hook_sret_entry(found.boxed, box_detour as *const () as usize, Some(4)) };
   let boxed = match hooked {
      Ok(boxed) => boxed,
      Err(err) => {
         log::warn!("folder column: box function @ {:#x}: {err}", found.boxed);
         return false;
      },
   };
   RAIL_RETURN.store(found.rail + 4, Ordering::Release);
   PANEL_RETURN.store(found.panel + 4, Ordering::Release);
   PANEL_BOXED.store(true, Ordering::Release);
   // SAFETY: the hook returned the box function's original entry behind an
   // sret caller, of `BoxFn`'s signature.
   let _ = BOXED.set(unsafe { std::mem::transmute::<usize, BoxFn>(boxed) });
   true
}

fn hook_transition(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let site = match crate::located::FOLDER_TRANSITION.get(ix) {
      Ok(site) => site,
      Err(err) => {
         log::warn!("folder column: {err}, folders keep their open animation");
         return;
      },
   };
   // SAFETY: runs from `prepare` before Discord's threads; the detour takes
   // the transition's six argument words and calls it through `TRANSITION`.
   if let Some(original) = unsafe {
      hook_drawer::<TransitionFn>(
         image,
         site,
         transition as *const () as usize,
         "folder transition",
      )
   } {
      let _ = TRANSITION.set(original);
   }
}

fn hook_area(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let site = match crate::located::FOLDER_AREA.get(ix) {
      Ok(site) => site,
      Err(err) => {
         log::warn!("folder column: {err}, open folders keep a gap in the rail");
         return;
      },
   };
   match site {
      FolderArea::Wrapper(site) => {
         // SAFETY: during startup, the wrapper receives the five arguments of
         // `area`.
         if let Some(original) =
            unsafe { hook_drawer::<AreaFn>(image, site, area as *const () as usize, "folder area") }
         {
            let _ = AREA.set(original);
         }
      },
      FolderArea::Closure(site) => {
         // SAFETY: during startup, the closure takes a Div and the three
         // references the locator checked. The hook handles the return slot on
         // both ISAs.
         if let Some(original) = unsafe {
            hook_drawer::<ClosureFn>(image, site, closure as *const () as usize, "folder area")
         } {
            let _ = CLOSURE.set(original);
         }
      },
   }
}

unsafe extern "C" fn closure(out: *mut u8, div: usize, args: *const Captures) -> *mut u8 {
   let row = crate::rail_row::drawing();
   // The settled path only checks the flag. The hidden column path also
   // reads the height and progress, both zero.
   let override_args = Captures {
      sliding:  if row { &0 } else { &1 },
      height:   &0.0,
      progress: &0.0,
   };
   let args = if row || collapse_area() {
      &raw const override_args
   } else {
      args
   };
   // SAFETY: forwards the original arguments or three live references read
   // during this call.
   let returned = unsafe { CLOSURE.wait()(out, div, args) };
   if row && !returned.is_null() {
      // SAFETY: the closure just returned the live server area to its drawer.
      unsafe { crate::rail_row::turn_area(returned) };
   }
   returned
}

fn collapse_area() -> bool {
   HIDING.get() && !IN_COLUMN.get()
}

/// Sizes the server area of a rail folder whose servers are hidden as a
/// sliding one's at no progress, so it takes no height.
unsafe extern "C" fn area(
   out: *mut u8,
   div: usize,
   sliding: usize,
   height: *const f32,
   progress: *const f32,
) -> *mut u8 {
   let original = *AREA.wait();
   if crate::rail_row::drawing() {
      // SAFETY: forwards the call's own arguments, the area at rest, then
      // turns the `Div` it returned.
      return unsafe {
         let returned = original(out, div, 0, height, progress);
         if !returned.is_null() {
            crate::rail_row::turn_area(returned);
         }
         returned
      };
   }
   let (sliding, progress) = area_progress(sliding, progress);
   // SAFETY: forwards the call's own arguments, or a live `0.0` the wrapper
   // only reads.
   unsafe { original(out, div, sliding, height, progress) }
}

fn area_progress(sliding: usize, progress: *const f32) -> (usize, *const f32) {
   static NONE: f32 = 0.0;
   if collapse_area() {
      (1, &raw const NONE)
   } else {
      (sliding, progress)
   }
}

/// The folder's open transition, settled at its end while the tweak is held:
/// both progress values at 1 for an open folder or 0 for a closed one, and
/// the state the drawer checks as `open`.
unsafe extern "C" fn transition(
   out: *mut u8,
   id: usize,
   open: usize,
   cx: usize,
   window: usize,
   config: usize,
) -> *mut u8 {
   let original = *TRANSITION.wait();
   // SAFETY: forwards the call's own arguments.
   let returned = unsafe { original(out, id, open, cx, window, config) };
   if (HELD.load(Ordering::Acquire) || crate::rail_row::active()) && !returned.is_null() {
      // `open` is a `bool` in the low byte, the rest of its register stale.
      let open = (open & 0xFF) != 0;
      let at = if open { 1.0_f32 } else { 0.0 };
      // SAFETY: the locator found the transition writing these fields of
      // `out`, which it returns.
      unsafe {
         returned.cast::<f32>().write_unaligned(at);
         returned.add(4).cast::<f32>().write_unaligned(at);
         returned.add(8).write(u8::from(open));
      }
   }
   returned
}

/// Hooks the published column, and on x86 each call adding the rail back,
/// returning whether all of them were.
#[cfg(not(arm64_desktop))]
fn hook_column(image: &Image<'static>, found: &PublishedColumn) -> bool {
   // SAFETY: runs from `prepare` before Discord's threads; the detour takes
   // the column's argument registers and calls it through `COLUMN`.
   let Some(original) = (unsafe {
      crate::hook::<ColumnFn>(
         image,
         found.func,
         column_detour as *const () as usize,
         "folder column",
      )
   }) else {
      return false;
   };
   let _ = COLUMN.set(original);
   found.edges.iter().all(|&site| {
      // SAFETY: as above, for one call to the column, whose detour skips the
      // entry detour through the original in `COLUMN`.
      unsafe {
         crate::hook_call::<usize>(
            image,
            site,
            edge_detour as *const () as usize,
            "folder column",
         )
      }
      .is_some()
   })
}

#[cfg(arm64_desktop)]
fn hook_column(image: &Image<'static>, found: &PublishedColumn) -> bool {
   // SAFETY: runs from `prepare` before Discord's threads; the detour takes
   // the column's argument registers, slot first, and the caller's return
   // address after them.
   let hooked =
      unsafe { image.hook_sret_entry(found.func, column_detour as *const () as usize, Some(4)) };
   match hooked {
      Ok(original) => {
         let _ = EDGE_RETURNS.set(found.edges.iter().map(|site| site + 4).collect());
         // SAFETY: the original entry behind an sret caller, of `ColumnFn`'s
         // signature.
         let _ = COLUMN.set(unsafe { std::mem::transmute::<usize, ColumnFn>(original) });
         true
      },
      Err(err) => {
         log::warn!("folder column: published column @ {:#x}: {err}", found.func);
         false
      },
   }
}

/// The width the sidebar can include when the channel list can subtract it.
pub fn published_width() -> f32 {
   if SPANS.load(Ordering::Acquire) {
      width()
   } else {
      0.0
   }
}

/// Whether the column can be drawn on this build.
pub fn ready() -> bool {
   FOLDERS.get().is_some() && BOXED.get().is_some() && crate::server_list::ready()
}

/// The row also turns open folders and moves the panel and channel list.
pub fn ready_for_row() -> bool {
   ready()
      && (AREA.get().is_some() || CLOSURE.get().is_some())
      && PANEL_BOXED.load(Ordering::Acquire)
      && SPANS.load(Ordering::Acquire)
}

fn width() -> f32 {
   f32::from_bits(SHOWN.load(Ordering::Acquire))
}

/// Whether the column takes the open folders: a plugin holds the tweak, and
/// the rail is no row, which shows their servers itself.
fn held() -> bool {
   HELD.load(Ordering::Acquire) && !crate::rail_row::active()
}

/// What each entry of `rail` is, inside its render.
pub fn kinds(rail: *mut u8) -> Option<Vec<u32>> {
   let folders = FOLDERS.get()?;
   // SAFETY: the render hands its live `Rail`.
   let (entries, count) = unsafe { vec_of(rail, folders.entries) }?;
   // SAFETY: as above, with `index` under the entries' count. Each opens with
   // its kind.
   Some(
      (0..count)
         .map(|index| unsafe {
            entries
               .add(index * folders.entry_size)
               .cast::<u32>()
               .read_unaligned()
         })
         .collect(),
   )
}

/// Whether entry `index` of `rail` is an open folder, inside its render.
pub fn is_open(rail: *mut u8, index: usize) -> bool {
   FOLDERS.get().is_some_and(|folders| {
      // SAFETY: the render hands its live `Rail`, read within its bounds.
      unsafe { open_tile(rail, folders, index) }.is_some()
   })
}

/// Turns the column on or off as the holds say.
pub fn enable(on: bool, animate: bool) {
   let changed = ANIMATE.swap(on && animate, Ordering::AcqRel) != (on && animate);
   if HELD.swap(on, Ordering::AcqRel) != on {
      // The list measured each open folder with or without its servers.
      crate::server_list::remeasure();
      crate::accessories::invalidate_discord_windows();
   } else if changed {
      crate::accessories::invalidate_discord_windows();
   }
}

/// An open folder's servers count, zeroed while the rail draws its tile and
/// put back on drop.
pub struct Hidden {
   len:      *mut u8,
   count:    [u8; 8],
   previous: bool,
}

impl Drop for Hidden {
   fn drop(&mut self) {
      HIDING.set(self.previous);
      // SAFETY: `hide` read the count from this live `Rail` field on this
      // thread, and nothing else runs on `Rail` between.
      unsafe { self.len.cast::<[u8; 8]>().write(self.count) };
   }
}

/// Hides entry `index`'s servers from the rail's drawer when it is an open
/// folder and the tweak is held.
pub fn hide(rail: *mut u8, index: usize) -> Option<Hidden> {
   if !held() || IN_COLUMN.get() || rail.is_null() {
      return None;
   }
   let folders = FOLDERS.get()?;
   // SAFETY: Discord hands the drawer its live `Rail`, which `open_tile`
   // reads only within the bounds it checks.
   let tile = unsafe { open_tile(rail, folders, index) }?;
   // SAFETY: `open_tile` checked the tile lies inside the tiles' buffer.
   unsafe {
      let len = tile.offset(folders.servers + VEC_LEN);
      let count = len.cast::<[u8; 8]>().read();
      len.cast::<[u8; 8]>().write([0; 8]);
      Some(Hidden {
         len,
         count,
         previous: HIDING.replace(true),
      })
   }
}

/// The `Vec` whose pointer is at `base + field`, as that pointer and the
/// count, when the pointer is set and the count plausible.
///
/// # Safety
///
/// `base` is live and holds a `[cap, ptr, len]` `Vec` with its pointer at
/// `field`.
pub unsafe fn vec_of(base: *const u8, field: isize) -> Option<(*const u8, usize)> {
   // SAFETY: as the caller promises.
   let (cap, ptr, len) = unsafe {
      (
         base.offset(field - 8).cast::<usize>().read_unaligned(),
         base.offset(field).cast::<*const u8>().read_unaligned(),
         base.offset(field + 8).cast::<usize>().read_unaligned(),
      )
   };
   (!ptr.is_null() && ptr.addr().is_multiple_of(8) && len <= cap && len <= MOST)
      .then_some((ptr, len))
}

/// Whether `tile` is a folder's, not a lone server's or no tile.
///
/// # Safety
///
/// `tile` is a live tile of `Rail`.
pub const unsafe fn is_folder(tile: *const u8, folders: &Folders) -> bool {
   // SAFETY: as the caller promises, and the servers lie inside the tile.
   let capacity = unsafe { tile.offset(folders.servers).cast::<u64>().read_unaligned() };
   capacity != LONE && capacity != NO_TILE
}

/// The tile entry `index` draws, when it is a folder the user opened.
///
/// # Safety
///
/// `rail` is a live `Rail` on Discord's UI thread.
unsafe fn open_tile(rail: *mut u8, folders: &Folders, index: usize) -> Option<*mut u8> {
   // SAFETY: as the caller promises; every read below is bounded by the
   // vectors' own counts.
   unsafe {
      let (entries, count) = vec_of(rail, folders.entries)?;
      if index >= count {
         return None;
      }
      let entry = entries.add(index * folders.entry_size);
      if entry.cast::<u32>().read_unaligned() != folders.tile_kind {
         return None;
      }
      let at = entry
         .offset(folders.tile_index)
         .cast::<usize>()
         .read_unaligned();
      let (tiles, count) = vec_of(rail, folders.tiles)?;
      if at >= count {
         return None;
      }
      let tile = tiles.add(at * folders.tile_size).cast_mut();
      if !is_folder(tile, folders) {
         return None;
      }
      let id = tile
         .offset(folders.folder_id)
         .cast::<u64>()
         .read_unaligned();
      let contains = CONTAINS.get()?;
      contains(rail.offset(folders.open), &raw const id).then_some(tile)
   }
}

/// The entries that are open folders, in the list's order.
fn open_entries(rail: *mut u8) -> Vec<usize> {
   let Some(folders) = FOLDERS.get() else {
      return Vec::new();
   };
   // SAFETY: the render hands its live `Rail`.
   let Some((_, count)) = (unsafe { vec_of(rail, folders.entries) }) else {
      return Vec::new();
   };
   // SAFETY: as above, with `index` under the entries' count.
   (0..count)
      .filter(|&index| unsafe { open_tile(rail, folders, index) }.is_some())
      .collect()
}

/// Sets the rail's `Div` at `out` in a row beside a column of the open
/// folders, which `draw` draws as the list would, inside the rail's render
/// with its `window` and `cx`.
pub fn wrap(
   out: *mut u8,
   rail: *mut u8,
   window: *mut c_void,
   cx: *mut c_void,
   draw: impl Fn(*mut RawAnyElement, usize) -> bool,
) {
   let open = if held() && !out.is_null() && !rail.is_null() {
      open_entries(rail)
   } else {
      Vec::new()
   };
   let mut slide = SLIDE.get();
   let fraction = slide.sample(gpui::now_ms(), !open.is_empty(), ANIMATE.load(Ordering::Acquire));
   SLIDE.set(slide);
   let width = build(out, rail, &open, &draw, fraction).unwrap_or(0.0);
   show(width);
   settle(&open, window, cx, fraction > 0.0);
}

/// Takes the column's width back when the row stands in for the rail.
pub fn give_way() {
   show(0.0);
}

/// Has the boxes widened by the `width` pixels the column was drawn at, 0
/// for none.
fn show(width: f32) {
   let bits = if width > 0.0 { width.to_bits() } else { 0 };
   if SHOWN.swap(bits, Ordering::AcqRel) != bits {
      // The workspace boxed the rail for the last frame's column.
      crate::accessories::invalidate_discord_windows();
   }
}

/// Keeps frames coming for [`SETTLE_MS`] after the column's folders change.
/// Their servers open with the drawer's transitions, which stayed at their
/// first frame in the column until an input redrew the window. A forced
/// redraw rebuilds every view, so the column's render asks for one while it
/// settles (at most every 100 ms), and for an animation frame too.
fn settle(open: &[usize], window: *mut c_void, cx: *mut c_void, visible: bool) {
   let now = gpui::now_ms();
   let drawn = open.iter().fold(open.len() as u64, |hash, &index| {
      hash.rotate_left(13) ^ (index as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
   });
   if DRAWN.swap(drawn, Ordering::AcqRel) != drawn {
      DRAWN_AT.store(now, Ordering::Release);
   }
   if (open.is_empty() && !visible) || now.saturating_sub(DRAWN_AT.load(Ordering::Acquire)) > SETTLE_MS {
      return;
   }
   let app = if cx.is_null() {
      std::ptr::null_mut()
   } else {
      // SAFETY: `cx` is the render's live `Context<Rail>`, which holds the
      // `&mut App` first, as the workspace's does.
      unsafe { cx.cast::<*mut c_void>().read() }
   };
   // SAFETY: the rail's own render, with its live window and app.
   unsafe { crate::modal::request_animation_frame(window, app) };
   crate::accessories::invalidate_discord_windows();
}

/// Builds the row in place of the rail's `Div` and returns the column's
/// width, or `None` with the rail left alone.
fn build(
   out: *mut u8,
   rail: *mut u8,
   open: &[usize],
   draw: &impl Fn(*mut RawAnyElement, usize) -> bool,
   fraction: f32,
) -> Option<f32> {
   if fraction <= 0.0 || out.is_null() || rail.is_null() {
      return None;
   }
   let size = gpui::layout()?.div.size;
   if size > size_of::<RawDiv>() {
      return None;
   }
   let mut list = RawDiv::zeroed();
   // SAFETY: `out` holds the render's finished `Div`, `size` bytes.
   unsafe { std::ptr::copy_nonoverlapping(out, list.as_mut_ptr(), size) };
   let mut width = None;
   let mut height = None;
   let mut background = None;
   style_div(&mut list, |s| {
      width = s.read::<u64>(s.at.size[0]);
      height = s.read::<u64>(s.at.size[1]);
      background = s.read::<[u8; 0x48]>(s.at.background);
      s.float(s.at.flex_shrink, 0.0);
   });
   let Some(px) = width
      .and_then(crate::rail_row::pixels)
      .filter(|&px| px > 0.0)
   else {
      static WARNED: AtomicBool = AtomicBool::new(false);
      if !WARNED.swap(true, Ordering::Relaxed) {
         log::warn!("folder column: the rail's width is no pixel length, no column");
      }
      return None;
   };
   // The rail and the folder each pad both sides. Share the middle padding.
   let shared = px * crate::rail_row::SIDE;
   let extra = px - shared;
   let mut column = v_stack(GAP_PX)?;
   style_div(&mut column, |s| {
      s.length(s.at.margin[3], gpui_px(-shared));
      s.length(s.at.size[0], gpui_px(px));
      s.length(s.at.size[1], W_FULL);
      s.float(s.at.flex_shrink, 0.0);
      s.set(s.at.align_items, ALIGN_CENTER);
      s.lengths(&[s.at.padding[0], s.at.padding[2]], gpui_px(PAD_PX));
      if let Some(background) = background {
         s.raw(s.at.background, background);
      }
   });
   // A long folder scrolls inside the column. Without the id, which needs the
   // native modal's symbols, it runs past the window's bottom edge, clipped.
   if crate::modal::set_div_id(&mut column, "sunbird-folder-column") {
      style_div(&mut column, |s| s.set(s.at.overflow_y, OVERFLOW_SCROLL));
   }
   for &index in open {
      let mut element = MaybeUninit::<RawAnyElement>::uninit();
      IN_COLUMN.set(true);
      let drawn = draw(element.as_mut_ptr(), index);
      IN_COLUMN.set(false);
      if drawn {
         // SAFETY: the drawer wrote the whole element.
         let mut element = unsafe { element.assume_init() };
         // A `Div` takes any element, so the push only fails without the
         // primitive, which `server_list` checked before hooking.
         let _ = push_any(&mut column, &mut element);
      }
   }
   // Keep the tiles full-sized and clip their container. On close the
   // empty column contracts without redrawing a now-invalid folder index.
   let visible_width = extra * fraction;
   let mut row = gpui::flex(gpui::raw_div()?)?;
   style_div(&mut row, |s| {
      s.length(s.at.size[0], gpui_px(px + visible_width));
      if fraction < 1.0 {
         s.set(s.at.overflow_x, OVERFLOW_HIDDEN);
      }
      if let Some(height) = height {
         s.length(s.at.size[1], height);
      }
   });
   let row = push_div(push_div(row, list), column);
   // SAFETY: the row is a `Div` of the same `size` bytes, which takes the
   // rail's place in the render's return slot.
   unsafe { std::ptr::copy_nonoverlapping(row.as_ptr(), out, size) };
   Some(visible_width)
}

/// The channel list pushes the user panel right by the column's width.
/// Move it back as it widens so its right edge stays over the channel list.
fn widen(style: *mut u8, panel: bool) {
   let px = width();
   if px <= 0.0 || style.is_null() {
      return;
   }
   let Some(layout) = gpui::layout() else {
      return;
   };
   // SAFETY: the workspace passes the box its live `StyleRefinement`.
   let style = unsafe { gpui::Style::at(style, &layout.style) };
   let shift = |field, delta| {
      if let Some(value) = style.read::<u64>(field).and_then(crate::rail_row::pixels) {
         style.length(field, gpui_px(value + delta));
      }
   };
   shift(style.at.size[0], px);
   if panel {
      shift(style.at.inset[3], -px);
   }
}

/// Hooked on the rail's call to the box function.
#[cfg(not(arm64_desktop))]
unsafe extern "C" fn rail_box_call(
   out: *mut u8,
   view: *const u8,
   style: *mut u8,
   cached: usize,
) -> *mut u8 {
   crate::rail_row::place(style);
   widen(style, false);
   // SAFETY: forwards the call's own arguments.
   unsafe { BOXED.wait()(out, view, style, cached) }
}

/// Hooked on the panel's call to the box function.
#[cfg(not(arm64_desktop))]
unsafe extern "C" fn panel_box_call(
   out: *mut u8,
   view: *const u8,
   style: *mut u8,
   cached: usize,
) -> *mut u8 {
   crate::rail_row::place_panel(style);
   widen(style, true);
   // SAFETY: forwards the call's own arguments.
   unsafe { BOXED.wait()(out, view, style, cached) }
}

#[cfg(arm64_desktop)]
unsafe extern "C" fn box_detour(
   out: *mut u8,
   view: *const u8,
   style: *mut u8,
   cached: usize,
   ret: usize,
) -> *mut u8 {
   let boxed = *BOXED.wait();
   if ret == RAIL_RETURN.load(Ordering::Acquire) {
      crate::rail_row::place(style);
      widen(style, false);
   } else if ret == PANEL_RETURN.load(Ordering::Acquire) {
      crate::rail_row::place_panel(style);
      widen(style, true);
   }
   // SAFETY: forwards the call's own arguments.
   unsafe { boxed(out, view, style, cached) }
}

/// The published column, less what the sidebar's published width covers past
/// the channel column.
#[cfg(not(arm64_desktop))]
unsafe extern "C" fn column_detour(a0: usize, a1: usize, a2: usize) -> f32 {
   let column = *COLUMN.wait();
   // SAFETY: forwards the call's own argument registers.
   let width = unsafe { column(a0, a1, a2) };
   width - crate::sidebar::published_extra()
}

/// The published column as Discord reads it, for a call adding the rail back.
#[cfg(not(arm64_desktop))]
unsafe extern "C" fn edge_detour(a0: usize, a1: usize, a2: usize) -> f32 {
   let column = *COLUMN.wait();
   // SAFETY: forwards the call's own argument registers.
   unsafe { column(a0, a1, a2) }
}

#[cfg(arm64_desktop)]
unsafe extern "C" fn column_detour(
   slot: *mut u8,
   a0: usize,
   a1: usize,
   a2: usize,
   ret: usize,
) -> f32 {
   let column = *COLUMN.wait();
   // SAFETY: forwards the call's own argument registers.
   let width = unsafe { column(slot, a0, a1, a2) };
   if EDGE_RETURNS.get().is_some_and(|edges| edges.contains(&ret)) {
      return width;
   }
   width - crate::sidebar::published_extra()
}

#[test]
fn only_the_hidden_rail_area_collapses() {
   let mut len = [0_u8; 8];
   let progress = 1.0_f32;
   let full = (0, &raw const progress);
   let hidden = Hidden {
      len:      len.as_mut_ptr(),
      count:    4_u64.to_ne_bytes(),
      previous: HIDING.replace(true),
   };
   let (sliding, value) = area_progress(full.0, full.1);
   assert_eq!(sliding, 1);
   // SAFETY: both possible results point to a live float for this test.
   assert_eq!(unsafe { value.read() }.to_bits(), 0);
   IN_COLUMN.set(true);
   assert_eq!(area_progress(full.0, full.1), full);
   IN_COLUMN.set(false);
   drop(hidden);
   assert_eq!(u64::from_ne_bytes(len), 4);
   assert_eq!(area_progress(full.0, full.1), full);
}
