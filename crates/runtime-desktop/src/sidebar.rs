//! Collapsing the channel sidebar, for `phoenix.ui.collapseChannels`.
//!
//! The workspace sizes the sidebar from `SidebarResize`'s width, which the
//! resize handle clamps to 264..432 px, so the width itself can't reach the
//! server rail. While collapsed, the width getter answers the rail plus its
//! 1 px border inside the two functions that read it for layout, which leaves
//! the channel column 0 px wide and tells other views the sidebar ends at the
//! rail. The stored width stays, so restoring brings back the user's own width,
//! and the resize handle is left out as when an overlay covers the workspace.

use std::{
   cell::Cell,
   ffi::c_void,
   sync::{
      Mutex,
      OnceLock,
      PoisonError,
      atomic::{
         AtomicBool,
         AtomicU32,
         Ordering,
      },
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::locate::{
   CodePatch,
   apply_all,
   channel::HandleGate,
};

/// `f32 width(&RootModel, &App)`, and `column`'s same signature.
type WidthFn = unsafe extern "C" fn(*const c_void, *const c_void) -> f32;
/// `publish(&RootModel, target, &App)`.
type PublishFn = unsafe extern "C" fn(*const c_void, *const c_void, *const c_void);
/// `f32 rail()`.
type RailFn = unsafe extern "C" fn() -> f32;
/// `bool covered(&RootModel, ..)`. Linux builds take a second argument, which
/// the detour passes along.
type CoveredFn = unsafe extern "C" fn(*const c_void, *const c_void) -> bool;

/// Where the render puts the resize handle, from the sidebar's width.
type HandleFn = unsafe extern "C" fn(f32) -> f32;

/// The server rail's right border, which the column's width leaves out.
const RAIL_BORDER: f32 = 1.0;

static COLLAPSED: AtomicBool = AtomicBool::new(false);
/// What the last publish added past the sidebar for the folder column, as
/// `f32` bits.
static PUBLISHED_EXTRA: AtomicU32 = AtomicU32::new(0);
static WIDTH: OnceLock<WidthFn> = OnceLock::new();
static COLUMN: OnceLock<WidthFn> = OnceLock::new();
static PUBLISH: OnceLock<PublishFn> = OnceLock::new();
static RAIL: OnceLock<RailFn> = OnceLock::new();
static HANDLE: OnceLock<HandleFn> = OnceLock::new();
static COVERED: OnceLock<CoveredFn> = OnceLock::new();
/// The flag load to rewrite on builds that inline the gate into the render.
static FLAG: OnceLock<CodePatch> = OnceLock::new();
/// Whether every function was hooked, so collapsing can take effect.
static READY: AtomicBool = AtomicBool::new(false);
/// Plugins holding the sidebar collapsed.
static HOLDERS: Mutex<usize> = Mutex::new(0);

#[derive(Clone, Copy)]
enum Layout {
   Column,
   Publish,
}

thread_local! {
   // Settings reads must always see the saved width.
   static LAYOUT: Cell<Option<Layout>> = const { Cell::new(None) };
}

impl Layout {
   fn during<R>(self, work: impl FnOnce() -> R) -> R {
      let outer = LAYOUT.replace(Some(self));
      let result = work();
      LAYOUT.set(outer);
      result
   }
}

/// Hooks the width getter, its two layout callers and the handle's gate from
/// [`crate::prepare`], before Discord's threads run.
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = match crate::located::CHANNEL_SIDEBAR.get(ix) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("channel sidebar: {err}, it stays");
         return;
      },
   };
   // SAFETY: `rail` is a small function taking no arguments and returning an
   // `f32`, which the locator checked by the column width calling it alone.
   let _ = RAIL.set(unsafe { std::mem::transmute::<usize, RailFn>(found.rail) });
   let column = hook(
      image,
      &COLUMN,
      found.column,
      column_detour as *const () as usize,
   ) || hook_width_call(
      image,
      found.column_site,
      column_width_detour as *const () as usize,
   );
   let hooked = hook(
      image,
      &WIDTH,
      found.width,
      width_detour as *const () as usize,
   ) && column
      && hook(
         image,
         &PUBLISH,
         found.publish,
         publish_detour as *const () as usize,
      )
      && found.publish_site.is_none_or(|site| {
         hook_width_call(image, site, publish_width_detour as *const () as usize)
      })
      && match found.gate {
         HandleGate::Call { covered, site } => hook_covered(image, covered, site),
         HandleGate::Field(patch) => FLAG.set(patch).is_ok(),
      };
   READY.store(hooked, Ordering::Release);
   match found.handle {
      Some(handle) => {
         hook(
            image,
            &HANDLE,
            handle,
            handle_detour as *const () as usize,
         );
      },
      None => log::warn!("channel sidebar: inlined resize handle, server row unavailable"),
   }
}

/// Hooks the gate's call in `Workspace::render`, since build 2383 also calls
/// the gate elsewhere. arm64 has no call-site hooks and hooks the gate, which
/// its locator checked has no other caller.
#[cfg(arm64_desktop)]
fn hook_covered(image: &Image<'static>, covered: usize, _site: usize) -> bool {
   hook(
      image,
      &COVERED,
      covered,
      covered_detour as *const () as usize,
   )
}

#[cfg(not(arm64_desktop))]
fn hook_covered(image: &Image<'static>, _covered: usize, site: usize) -> bool {
   // SAFETY: runs from `prepare` before Discord's threads; the detour takes the
   // gate's exact arguments and calls it through `COVERED`.
   match unsafe { image.hook_call(site, &[], covered_detour as *const () as usize) } {
      Ok(original) => {
         // SAFETY: the call's original target is the gate, of `CoveredFn`'s
         // signature.
         let _ = COVERED.set(unsafe { std::mem::transmute::<usize, CoveredFn>(original) });
         log::info!("channel sidebar: hooked the handle's gate call @ {site:#x}");
         true
      },
      Err(err) => {
         log::warn!("channel sidebar: handle gate call @ {site:#x}: {err}");
         false
      },
   }
}

/// Points a layout call of the width getter, `column`'s or the render's
/// inlined `publish`'s, at `detour`.
fn hook_width_call(image: &Image<'static>, site: usize, detour: usize) -> bool {
   // SAFETY: runs from `prepare` before Discord's threads; the detour takes the
   // getter's exact arguments and calls the getter through `WIDTH`.
   match unsafe { image.hook_call(site, &[], detour) } {
      Ok(_) => {
         log::info!("channel sidebar: hooked a layout width call @ {site:#x}");
         true
      },
      Err(err) => {
         log::warn!("channel sidebar: column width call @ {site:#x}: {err}");
         false
      },
   }
}

/// Hooks `target` with `detour` and stores its original in `slot`.
fn hook<F: Copy>(image: &Image<'static>, slot: &OnceLock<F>, target: usize, detour: usize) -> bool {
   // SAFETY: runs from `prepare` before Discord's threads; each detour has its
   // target's signature as `F` and waits for `slot` before it calls the
   // original.
   let Some(original) = (unsafe { crate::hook::<F>(image, target, detour, "channel sidebar") })
   else {
      return false;
   };
   let _ = slot.set(original);
   log::info!("channel sidebar: hooked @ {target:#x}");
   true
}

/// Holds the sidebar collapsed until the matching `collapse(false)`. False when
/// this build's sidebar was not found.
pub fn collapse(hold: bool) -> bool {
   if !ready() {
      return false;
   }
   let mut holders = HOLDERS.lock().unwrap_or_else(PoisonError::into_inner);
   *holders = if hold {
      *holders + 1
   } else {
      holders.saturating_sub(1)
   };
   let collapsed = *holders > 0;
   let changed = COLLAPSED.swap(collapsed, Ordering::AcqRel) != collapsed;
   if changed && let (Some(patch), Some(state)) = (FLAG.get(), phoenix_runtime::state()) {
      // SAFETY: the patch is one aligned arm64 load or one x86 immediate
      // byte, so a thread there runs the old or the new one whole, and both
      // keep the render's own paths.
      let written = unsafe { apply_all(&state.image, std::slice::from_ref(patch), collapsed) };
      if let Err(err) = written {
         log::error!("channel sidebar: handle flag: {err}");
      }
   }
   drop(holders);
   if changed {
      crate::accessories::invalidate_discord_windows();
   }
   true
}

/// Whether a plugin holds the sidebar collapsed.
pub fn collapsed() -> bool {
   COLLAPSED.load(Ordering::Acquire)
}

pub fn ready() -> bool {
   READY.load(Ordering::Acquire)
}

/// The horizontal row also moves the resize handle.
pub fn ready_for_row() -> bool {
   ready() && HANDLE.get().is_some()
}

unsafe extern "C" fn width_detour(root: *const c_void, cx: *const c_void) -> f32 {
   // SAFETY: the getter receives the original arguments.
   let saved = || unsafe { WIDTH.wait()(root, cx) };
   let Some(layout) = LAYOUT.get() else {
      return saved();
   };
   let row = crate::rail_row::active();
   let collapsed = collapsed();
   let width = match layout {
      // Discord subtracts the rail from the column even under a row.
      Layout::Column if collapsed => return rail_width().unwrap_or_else(saved),
      Layout::Column if row => return saved() + rail_width().unwrap_or_default(),
      Layout::Column => return saved(),
      Layout::Publish if collapsed && row => 0.0,
      Layout::Publish if collapsed => rail_width().unwrap_or_else(saved),
      Layout::Publish => saved(),
   };
   // The channel list subtracts this adjustment from its own rows.
   let extra = if row {
      -rail_width().unwrap_or_default()
   } else {
      crate::folder_column::published_width()
   };
   PUBLISHED_EXTRA.store(extra.to_bits(), Ordering::Release);
   if row { width } else { width + extra }
}

/// What the published width covers past the sidebar's own, which the channel
/// list's rows leave out of theirs.
pub fn published_extra() -> f32 {
   f32::from_bits(PUBLISHED_EXTRA.load(Ordering::Acquire))
}

/// The rail's width with its border, or `None` before the hooks are in.
pub fn rail_width() -> Option<f32> {
   // SAFETY: the rail width reads only Discord's density setting.
   RAIL.get().map(|rail| unsafe { rail() } + RAIL_BORDER)
}

unsafe extern "C" fn column_detour(root: *const c_void, cx: *const c_void) -> f32 {
   let column = *COLUMN.wait();
   // SAFETY: forwards the column width's own arguments.
   Layout::Column.during(|| unsafe { column(root, cx) })
}

/// The render takes the rail off the handle's place, which counts from where
/// the column starts. Under a row that is the sidebar's left edge.
unsafe extern "C" fn handle_detour(width: f32) -> f32 {
   let handle = *HANDLE.wait();
   // SAFETY: forwards the function's own argument.
   let left = unsafe { handle(width) };
   match RAIL.get() {
      // SAFETY: the rail width reads only Discord's density setting.
      Some(rail) if crate::rail_row::active() => left + unsafe { rail() },
      _ => left,
   }
}

unsafe extern "C" fn column_width_detour(root: *const c_void, cx: *const c_void) -> f32 {
   // SAFETY: forwards the getter's own arguments.
   Layout::Column.during(|| unsafe { width_detour(root, cx) })
}

/// The render's inlined `publish` reading the width, which publishes as the
/// function does.
unsafe extern "C" fn publish_width_detour(root: *const c_void, cx: *const c_void) -> f32 {
   // SAFETY: forwards the getter's own arguments.
   Layout::Publish.during(|| unsafe { width_detour(root, cx) })
}

unsafe extern "C" fn publish_detour(root: *const c_void, target: *const c_void, cx: *const c_void) {
   let publish = *PUBLISH.wait();
   // SAFETY: forwards the publish's own arguments.
   Layout::Publish.during(|| unsafe { publish(root, target, cx) });
}

unsafe extern "C" fn covered_detour(root: *const c_void, extra: *const c_void) -> bool {
   if COLLAPSED.load(Ordering::Acquire) {
      return true;
   }
   let covered = *COVERED.wait();
   // SAFETY: forwards the predicate's own arguments.
   unsafe { covered(root, extra) }
}
