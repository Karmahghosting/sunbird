use std::{
   cell::{
      Cell,
      RefCell,
   },
   collections::{
      HashMap,
      HashSet,
   },
   ffi::c_void,
   ptr,
   sync::{
      Mutex,
      MutexGuard,
      OnceLock,
      PoisonError,
      atomic::{
         AtomicBool,
         Ordering,
      },
   },
};

use phoenix_hook::image::Image;
use phoenix_runtime::{
   DmChannelMove,
   DmListLayoutSpec,
   DmSectionEvent,
   DmSectionMove,
};
use phoenix_sigs::locate::{
   dm_list::DmList,
   scroll::MouseMove,
};

use super::{
   CATEGORY_HEADER_HEIGHT,
   DIRTY,
   HOOKED,
   VirtualRow,
   build_virtual_rows,
   invalidate_dms,
   keybind_ids,
   state_lock,
};
use crate::{
   composer::input,
   double_click::{
      BUTTON,
      LEFT,
      RIGHT,
   },
   gpui::{
      self,
      RawAnyElement,
      RcFnVtbl,
   },
};

const ALIGN_CENTER: u8 = 4;
const OVERFLOW_HIDDEN: u8 = 1;
const POSITION_ABSOLUTE: u8 = 1;
const TOKEN_DM_HEADER: usize = 1;
const TOKEN_SECTION_BASE: usize = 2;
const CHANNEL_TOKEN_BIT: usize = 1usize << (usize::BITS - 1);
const DRAG_THRESHOLD_PX: f32 = 5.0;

type RenderDmListFn = unsafe extern "C" fn(
   *mut RawAnyElement,
   *mut c_void,
   *mut c_void,
   *mut c_void,
   *mut c_void,
) -> *mut RawAnyElement;
type RenderItemFn = unsafe extern "C" fn(
   *mut RawAnyElement,
   *mut c_void,
   *mut c_void,
   usize,
   *const u8,
   *mut c_void,
   *mut c_void,
) -> *mut RawAnyElement;
type SyncListFn = unsafe extern "C" fn(*mut c_void, *mut c_void, u8, *mut c_void, *mut c_void);
type RowHeightFn = unsafe extern "C" fn(usize, *const u8, usize) -> f32;
/// `private_channel_ids` returns its `&[u64]` in two registers, which only the
/// Rust ABI does on every desktop target (Win64's C ABI returns it in memory).
type IdsFn = unsafe fn(*mut c_void, *mut c_void) -> *const [u64];

static INFO: OnceLock<DmList> = OnceLock::new();
static ORIG_RENDER_DM_LIST: OnceLock<RenderDmListFn> = OnceLock::new();
static ORIG_RENDER_ITEM: OnceLock<RenderItemFn> = OnceLock::new();
static ORIG_SYNC_LIST: OnceLock<SyncListFn> = OnceLock::new();
static ORIG_ROW_HEIGHT: OnceLock<RowHeightFn> = OnceLock::new();
static ORIG_IDS: OnceLock<IdsFn> = OnceLock::new();
static KEYBIND_RETURN: OnceLock<usize> = OnceLock::new();
static MOVES: OnceLock<MouseMove> = OnceLock::new();

#[derive(Default)]
struct SectionRegistry {
   by_id: HashMap<String, usize>,
   slots: Vec<Option<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DragSource {
   Category(String),
   Channel {
      id:         u64,
      section_id: Option<String>,
   },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DropPlacement {
   Before,
   After,
   Into,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DropTarget {
   Category {
      section_id: String,
      placement:  DropPlacement,
   },
   Channel {
      id:         u64,
      section_id: Option<String>,
      placement:  DropPlacement,
   },
   DmHeader,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum HoveredRow {
   Category(String),
   DmHeader,
   Channel {
      id:         u64,
      section_id: Option<String>,
   },
}

struct DragState {
   owner:        u64,
   source:       DragSource,
   grab_screen:  Option<(f32, f32)>,
   grab_window:  Option<(f32, f32)>,
   active:       bool,
   target:       Option<DropTarget>,
   target_token: Option<usize>,
}

static SECTION_REGISTRY: Mutex<Option<SectionRegistry>> = Mutex::new(None);
static DRAG_STATE: Mutex<Option<DragState>> = Mutex::new(None);
static DRAG_TRACKING: AtomicBool = AtomicBool::new(false);
static HEADER_PRESS_VTBL: RcFnVtbl = RcFnVtbl::zst(header_press as *const c_void);
static CHANNEL_PRESS_VTBL: RcFnVtbl = RcFnVtbl::zst(channel_press as *const c_void);
static ROW_MOVE_VTBL: RcFnVtbl = RcFnVtbl::zst(row_move as *const c_void);

#[derive(Default)]
struct Snapshot {
   raw_ids:  Vec<u64>,
   revision: u64,
   ids:      Vec<u64>,
   rows:     Vec<VirtualRow>,
   /// 1 when the first row is a category, which takes the native header's
   /// slot instead of a row of its own, so builds whose list sizes its rows
   /// inline still draw no empty header above it.
   skip:     usize,
}

thread_local! {
   static REWRITE_DEPTH: Cell<usize> = const { Cell::new(0) };
   /// No list call has read the ids since the outermost rewrite began. Discord
   /// may still hold a slice an earlier call in the same pass returned, so a
   /// layout change only rebuilds the snapshot on a pass's first read.
   static PASS_START: Cell<bool> = const { Cell::new(false) };
   static SNAPSHOT: RefCell<Snapshot> = RefCell::new(Snapshot::default());
   static KEYBIND_IDS: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

struct RewriteGuard;
impl RewriteGuard {
   fn enter() -> Self {
      if REWRITE_DEPTH.replace(REWRITE_DEPTH.get() + 1) == 0 {
         PASS_START.set(true);
      }
      Self
   }
}
impl Drop for RewriteGuard {
   fn drop(&mut self) {
      REWRITE_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
   }
}

fn drag_lock() -> MutexGuard<'static, Option<DragState>> {
   DRAG_STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn sections_lock() -> MutexGuard<'static, Option<SectionRegistry>> {
   SECTION_REGISTRY
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
}

/// Enters [`ids_detour`] with the caller's return address as a third
/// argument, which tells the list's own prefetch apart.
#[cfg(all(target_arch = "x86_64", windows))]
#[unsafe(naked)]
extern "C" fn ids_shim() {
   core::arch::naked_asm!("mov r8, [rsp]", "jmp {f}", f = sym ids_detour);
}

#[cfg(all(target_arch = "x86_64", not(windows)))]
#[unsafe(naked)]
extern "C" fn ids_shim() {
   core::arch::naked_asm!("mov rdx, [rsp]", "jmp {f}", f = sym ids_detour);
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
extern "C" fn ids_shim() {
   core::arch::naked_asm!("mov x2, x30", "b {f}", f = sym ids_detour);
}

/// The rewritten ids while a list call reads them. The prefetch call in
/// `sync_list` hands its ids on to a fetch, so it gets Discord's own.
unsafe fn ids_detour(channels: *mut c_void, app: *mut c_void, returns_to: usize) -> *const [u64] {
   let (Some(&orig), Some(info)) = (ORIG_IDS.get(), INFO.get()) else {
      return ptr::from_ref::<[u64]>(&[]);
   };
   // SAFETY: `orig` is the trampoline of `private_channel_ids`, called with the
   // arguments Discord passed it.
   let raw = unsafe { orig(channels, app) };
   let keybind = KEYBIND_RETURN.get() == Some(&returns_to) && input::tracks_channel();
   if !keybind && (REWRITE_DEPTH.get() == 0 || returns_to == info.prefetch_return) {
      return raw;
   }
   // SAFETY: Discord's own slice, live while the caller borrows `channels`.
   let raw_ids = unsafe { &*raw };
   if keybind {
      let state = state_lock();
      let Some(layout) = &state.layout else {
         return raw;
      };
      let ids = keybind_ids(raw_ids, layout, input::drawn_channel());
      drop(state);
      // Discord copies the ids into its own list as soon as this returns.
      return KEYBIND_IDS.with_borrow_mut(|held| {
         *held = ids;
         ptr::from_ref(held.as_slice())
      });
   }
   let pass_start = PASS_START.replace(false);
   let state = state_lock();
   let Some(layout) = &state.layout else {
      return raw;
   };
   let out = SNAPSHOT.with_borrow_mut(|snap| {
      if snap.raw_ids != raw_ids || (pass_start && snap.revision != state.revision) {
         let built = build_virtual_rows(raw_ids, layout);
         snap.raw_ids.clear();
         snap.raw_ids.extend_from_slice(raw_ids);
         snap.revision = state.revision;
         snap.skip = usize::from(matches!(
            built.rows.first(),
            Some(VirtualRow::Category { .. })
         ));
         snap.ids = built.ids;
         snap.rows = built.rows;
      }
      ptr::from_ref(&snap.ids[snap.skip..])
   });
   drop(state);
   out
}

/// The rewritten row at list index `index`, past the `top_count` native top
/// items (the last of them the DM header, whose slot a first category takes).
fn row_at(index: usize, top_count: usize) -> Option<VirtualRow> {
   SNAPSHOT.with_borrow(|snap| {
      snap
         .rows
         .get((index + snap.skip).checked_sub(top_count)?)
         .cloned()
   })
}

/// Hooks every list function, keeping each original right after its hook so a
/// later failure leaves the earlier detours passing through.
///
/// # Safety
///
/// Runs from `prepare`, before Discord's threads reach any of `found`.
unsafe fn install_hooks(image: &Image<'static>, found: DmList) -> Option<()> {
   let _ = INFO.set(found);
   // SAFETY: the caller's, and every detour below has its target's ABI.
   unsafe {
      let _ = ORIG_IDS.set(crate::hook(
         image,
         found.private_channel_ids,
         ids_shim as *const () as usize,
         "desktop dm_list: private_channel_ids",
      )?);
      let _ = ORIG_SYNC_LIST.set(crate::hook(
         image,
         found.sync_list,
         sync_list_detour as *const () as usize,
         "desktop dm_list: sync_list",
      )?);
      // Where the list sizes its rows inline, categories keep a DM row's
      // height.
      if let Some(row_height) = found.row_height {
         let _ = ORIG_ROW_HEIGHT.set(crate::hook(
            image,
            row_height,
            row_height_detour as *const () as usize,
            "desktop dm_list: row_height",
         )?);
      }
      let _ = ORIG_RENDER_DM_LIST.set(crate::hook_sret(
         image,
         found.render_dm_list,
         render_dm_list_detour as *const () as usize,
         "desktop dm_list: render_dm_list",
      )?);
      let _ = ORIG_RENDER_ITEM.set(crate::hook_sret(
         image,
         found.render_item,
         render_item_detour as *const () as usize,
         "desktop dm_list: render_item",
      )?);
   }
   Some(())
}

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   if !crate::modal::listens() || !gpui::supports_accessories() {
      log::warn!(
         "desktop dm_list: GPUI builders or mouse-down listeners unavailable; leaving DM list \
          unhooked"
      );
      return;
   }
   let found = match crate::located::DM_LIST.get(ix) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("desktop dm_list: {err}");
         return;
      },
   };
   match crate::located::DM_KEYBIND_RETURN.get(ix) {
      Ok(returns_to) => {
         let _ = KEYBIND_RETURN.set(returns_to);
      },
      Err(err) => log::warn!("desktop dm_list: {err}; keybinds keep Discord's DM order"),
   }
   // SAFETY: runs from `prepare` before Discord UI threads start.
   if unsafe { install_hooks(image, found) }.is_some() {
      // Only x86 builds have a mouse-move locator for dragging rows.
      #[cfg(x86_desktop)]
      if let Ok(moves) = crate::located::get("scroll::mouse_move", || {
         phoenix_sigs::locate::scroll::mouse_move(ix)
      }) && moves.left.is_some()
      {
         let _ = MOVES.set(moves);
      } else {
         log::warn!("desktop dm_list: mouse_move unavailable; drag-and-drop disabled");
      }
      HOOKED.store(true, Ordering::Release);
      log::info!(
         "desktop dm_list: hooked render_dm_list @ {:#x}, render_item @ {:#x}, sync_list @ {:#x}",
         found.render_dm_list,
         found.render_item,
         found.sync_list,
      );
   }
}

unsafe extern "C" fn sync_list_detour(
   channels: *mut c_void,
   view: *mut c_void,
   changed: u8,
   window: *mut c_void,
   cx: *mut c_void,
) {
   let Some(&orig) = ORIG_SYNC_LIST.get() else {
      return;
   };
   let changed = if DIRTY.swap(false, Ordering::AcqRel) {
      1
   } else {
      changed
   };
   let _guard = RewriteGuard::enter();
   // SAFETY: forwards all arguments untouched except `changed` when dirty.
   unsafe { orig(channels, view, changed, window, cx) };
}

unsafe extern "C" fn render_dm_list_detour(
   out: *mut RawAnyElement,
   channels: *mut c_void,
   view: *mut c_void,
   window: *mut c_void,
   cx: *mut c_void,
) -> *mut RawAnyElement {
   // SAFETY: `window` is the live GPUI `&mut Window` handed to `render_dm_list`.
   #[cfg(any(x86_desktop, target_os = "macos"))]
   unsafe {
      crate::redraw::capture(crate::redraw::Target::Dms, window);
   }
   if DIRTY.load(Ordering::Acquire) {
      // SAFETY: called on UI thread before `render_dm_list` borrows VirtualList
      // state.
      unsafe { sync_list_detour(channels, view, 1, window, cx) };
   }
   let Some(&orig) = ORIG_RENDER_DM_LIST.get() else {
      return out;
   };
   // SAFETY: forwards arguments unmodified to Discord's `render_dm_list`.
   unsafe { orig(out, channels, view, window, cx) }
}

unsafe extern "C" fn row_height_detour(
   index: usize,
   top_items: *const u8,
   total_len: usize,
) -> f32 {
   let Some(&orig) = ORIG_ROW_HEIGHT.get() else {
      return 0.0;
   };
   if layout_flags().is_some()
      && let Some(top_count) = read_top_count(top_items)
      && index + 1 < total_len
   {
      match row_at(index, top_count) {
         Some(VirtualRow::Category { .. }) => return CATEGORY_HEADER_HEIGHT,
         Some(VirtualRow::CollapsedEmpty) => return 0.0,
         // SAFETY: the native header's own height, at its own index.
         Some(VirtualRow::DmHeader { .. }) => {
            return unsafe { orig(top_count - 1, top_items, total_len) };
         },
         Some(VirtualRow::Channel { .. }) | None => {},
      }
   }
   // SAFETY: forwards native `row_height` for top items, DM rows, and spacer.
   unsafe { orig(index, top_items, total_len) }
}

unsafe extern "C" fn render_item_detour(
   out: *mut RawAnyElement,
   channels: *mut c_void,
   view: *mut c_void,
   index: usize,
   top_items: *const u8,
   window: *mut c_void,
   cx: *mut c_void,
) -> *mut RawAnyElement {
   let Some(&orig) = ORIG_RENDER_ITEM.get() else {
      return out;
   };
   let (Some((has_sections, dm_collapsible)), Some(top_count)) =
      (layout_flags(), read_top_count(top_items))
   else {
      // SAFETY: no active DM list override or unreadable `top_items`.
      return unsafe { orig(out, channels, view, index, top_items, window, cx) };
   };
   let _guard = RewriteGuard::enter();

   match row_at(index, top_count) {
      Some(VirtualRow::Category { section, count }) => {
         if write_category_header(out, &section, count) || write_empty_div(out) {
            return out;
         }
         // SAFETY: fallback so `out` is always initialized.
         unsafe { orig(out, channels, view, top_count - 1, top_items, window, cx) }
      },
      Some(VirtualRow::DmHeader { collapsible, .. }) => {
         // SAFETY: render native `"dm-header"` row via `index = top_count - 1`.
         let rendered = unsafe { orig(out, channels, view, top_count - 1, top_items, window, cx) };
         wrap_dm_header(rendered, collapsible, true);
         rendered
      },
      Some(VirtualRow::CollapsedEmpty) => {
         if write_empty_div(out) {
            return out;
         }
         // SAFETY: fallback so `out` is always initialized.
         unsafe { orig(out, channels, view, top_count - 1, top_items, window, cx) }
      },
      Some(VirtualRow::Channel { id, .. }) if has_sections => {
         // SAFETY: renders native DM row with rewritten IDs active, then wraps for DnD.
         let rendered = unsafe { orig(out, channels, view, index, top_items, window, cx) };
         wrap_dm_channel(rendered, id);
         rendered
      },
      Some(VirtualRow::Channel { .. }) | None => {
         // SAFETY: renders native top item or DM row with rewritten IDs active.
         let rendered = unsafe { orig(out, channels, view, index, top_items, window, cx) };
         if index + 1 == top_count && dm_collapsible {
            wrap_dm_header(rendered, true, false);
         }
         rendered
      },
   }
}

pub fn dragging() -> bool {
   DRAG_TRACKING.load(Ordering::Acquire)
}

pub fn clear_drag() {
   let mut guard = drag_lock();
   let was_active = guard.as_ref().is_some_and(|s| s.active);
   *guard = None;
   drop(guard);
   DRAG_TRACKING.store(false, Ordering::Release);
   if was_active {
      invalidate_dms();
   }
}

pub fn step_drag() -> bool {
   if !DRAG_TRACKING.load(Ordering::Acquire) {
      return false;
   }
   let pointer = phoenix_ui_desktop::pointer();
   let mut guard = drag_lock();
   let Some(state) = guard.as_mut() else {
      drop(guard);
      DRAG_TRACKING.store(false, Ordering::Release);
      return false;
   };
   if !pointer.is_some_and(|at| at.primary_down) {
      let finished = guard.take();
      drop(guard);
      DRAG_TRACKING.store(false, Ordering::Release);
      if let Some(state) = finished {
         finish_drag(state);
      }
      return false;
   }
   let activated = !state.active
      && state
         .grab_screen
         .zip(pointer)
         .is_some_and(|((gx, gy), at)| (at.x - gx).hypot(at.y - gy) >= DRAG_THRESHOLD_PX);
   if activated {
      state.active = true;
   }
   drop(guard);
   if activated {
      invalidate_dms();
   }
   true
}

fn finish_drag(state: DragState) {
   let owner = state.owner;
   if !state.active {
      if let DragSource::Category(section_id) = state.source {
         phoenix_runtime::wasm_dm_section(Some(owner), DmSectionEvent::Toggle(section_id));
      }
      return;
   }
   invalidate_dms();
   let Some(target) = state.target else {
      return;
   };
   let event = match (state.source, target) {
      (
         DragSource::Category(src),
         DropTarget::Category {
            section_id: tgt,
            placement,
         },
      ) if src != tgt => {
         Some(DmSectionEvent::MoveSection(DmSectionMove {
            section: src,
            target:  tgt,
            after:   placement == DropPlacement::After,
         }))
      },
      (DragSource::Category(src), DropTarget::DmHeader) => {
         let guard = state_lock();
         let last = (guard.owner == Some(owner))
            .then(|| guard.layout.as_ref()?.sections.last().map(|s| s.id.clone()))
            .flatten();
         drop(guard);
         last.filter(|l| l != &src).map(|target| {
            DmSectionEvent::MoveSection(DmSectionMove {
               section: src,
               target,
               after: true,
            })
         })
      },
      (
         DragSource::Channel { id, .. },
         DropTarget::Category {
            section_id: tgt, ..
         },
      ) => {
         Some(DmSectionEvent::MoveChannel(DmChannelMove {
            channel: id,
            section: Some(tgt),
            target:  None,
            after:   false,
         }))
      },
      (
         DragSource::Channel { id, .. },
         DropTarget::Channel {
            id: tgt,
            section_id: Some(sec),
            placement,
         },
      ) if id != tgt => {
         Some(DmSectionEvent::MoveChannel(DmChannelMove {
            channel: id,
            section: Some(sec),
            target:  Some(tgt),
            after:   placement == DropPlacement::After,
         }))
      },
      (
         DragSource::Channel {
            id,
            section_id: Some(_),
         },
         DropTarget::DmHeader,
      ) => {
         Some(DmSectionEvent::MoveChannel(DmChannelMove {
            channel: id,
            section: None,
            target:  None,
            after:   false,
         }))
      },
      _ => None,
   };
   if let Some(ev) = event {
      phoenix_runtime::wasm_dm_section(Some(owner), ev);
   }
}

fn active_drag_visual() -> (Option<DragSource>, Option<DropTarget>) {
   if !DRAG_TRACKING.load(Ordering::Acquire) {
      return (None, None);
   }
   drag_lock()
      .as_ref()
      .filter(|s| s.active)
      .map_or((None, None), |s| (Some(s.source.clone()), s.target.clone()))
}

fn drag_accent_hsla() -> ([f32; 4], [f32; 4]) {
   let pal = crate::mana_theme::sunbird_palette();
   (
      crate::mana_theme::color_to_hsla(pal.accent, None),
      crate::mana_theme::color_to_hsla(pal.accent, Some(0.18)),
   )
}

fn push_drop_bar(parent: gpui::RawDiv, after: bool, accent: [f32; 4]) -> gpui::RawDiv {
   let Some(mut bar) = gpui::raw_div() else {
      return parent;
   };
   gpui::style_div(&mut bar, |s| {
      s.set(s.at.position, POSITION_ABSOLUTE);
      s.length(s.at.inset[if after { 2 } else { 0 }], gpui::gpui_px(0.0));
      s.length(s.at.inset[1], gpui::gpui_px(8.0));
      s.length(s.at.inset[3], gpui::gpui_px(8.0));
      s.length(s.at.size[1], gpui::gpui_px(2.0));
      s.lengths(&s.at.corner_radii, gpui::gpui_px(1.0));
      s.solid_background(accent);
   });
   gpui::push_div(parent, bar)
}

fn attach_row_move(div: &mut gpui::RawDiv, token: usize) {
   let (Some(moves), Some(interactivity)) =
      (MOVES.get().copied(), crate::modal::interactivity(div))
   else {
      return;
   };
   // SAFETY: `interactivity` is the div's live `Interactivity`, and `listeners`
   // the offset of its mouse-move `Vec`, which `sigs` checked against its size.
   let listeners = unsafe { interactivity.add(moves.listeners) };
   if !gpui::holds_listeners(listeners) {
      return;
   }
   // SAFETY: `listeners` is a live `Vec` whose capacity and buffer were just
   // checked, `push` is Discord's own push for it, and `ROW_MOVE_VTBL` is
   // zero-sized, so GPUI neither reads nor frees the token.
   unsafe {
      gpui::push_listener(
         moves.push,
         listeners.cast::<c_void>(),
         token as *mut u8,
         &raw const ROW_MOVE_VTBL,
      );
   }
}

fn layout_flags() -> Option<(bool, bool)> {
   state_lock()
      .layout
      .as_ref()
      .map(|l| (!l.sections.is_empty(), l.dm_section_collapsible))
}

fn read_top_count(top_items: *const u8) -> Option<usize> {
   let info = INFO.get()?;
   if top_items.is_null() || info.top_nav_len < 0 || info.top_has_req < 0 {
      return None;
   }
   // SAFETY: `top_items` points to Discord's `TopItems`; offsets decoded from
   // `row_height`.
   let nav_len = unsafe {
      top_items
         .offset(info.top_nav_len)
         .cast::<usize>()
         .read_unaligned()
   };
   // SAFETY: as above, a `bool` field of the same `TopItems`.
   let has_req = usize::from(unsafe { top_items.offset(info.top_has_req).read() } != 0);
   nav_len.checked_add(has_req)?.checked_add(1)
}

fn write_empty_div(out: *mut RawAnyElement) -> bool {
   let Some(mut div) = gpui::raw_div() else {
      return false;
   };
   gpui::style_div(&mut div, |s| {
      s.length(s.at.size[1], gpui::gpui_px(0.0));
      s.set(s.at.display, gpui::DISPLAY_NONE);
   });
   gpui::write_any(div, out);
   true
}

fn wrap_native(out: *mut RawAnyElement, wrapper: &mut gpui::RawDiv) -> bool {
   // SAFETY: `out` holds a live `AnyElement` from `orig_render_item`; restored on
   // push failure.
   let mut native = unsafe { ptr::read(out) };
   if !gpui::push_any(wrapper, &mut native) {
      // SAFETY: `native` was moved out of `out` above and nothing took it.
      unsafe { ptr::write(out, native) };
      return false;
   }
   true
}

fn wrap_dm_header(out: *mut RawAnyElement, collapsible: bool, drag_target: bool) {
   let Some(mut wrapper) = gpui::v_stack(0.0) else {
      return;
   };
   let (drag_source, drop_target) = if drag_target {
      active_drag_visual()
   } else {
      (None, None)
   };
   let on_header = matches!(drop_target, Some(DropTarget::DmHeader));
   let show_drop_highlight = on_header && matches!(drag_source, Some(DragSource::Channel { .. }));
   let show_drop_bar = on_header && matches!(drag_source, Some(DragSource::Category(_)));
   let (accent, accent_tint) = drag_accent_hsla();

   gpui::style_div(&mut wrapper, |s| {
      s.length(s.at.size[0], gpui::W_FULL);
      if show_drop_highlight {
         s.lengths(&s.at.corner_radii, gpui::gpui_px(4.0));
         s.lengths(&s.at.border_widths, gpui::gpui_px(1.0));
         s.hsla(s.at.border_color, accent);
         s.solid_background(accent_tint);
      }
   });
   if collapsible {
      gpui::pointing(&mut wrapper);
   }
   if !wrap_native(out, &mut wrapper) {
      return;
   }
   if show_drop_bar {
      wrapper = push_drop_bar(wrapper, false, accent);
   }
   if collapsible {
      crate::modal::listen_mouse_down(&mut wrapper, TOKEN_DM_HEADER as *mut u8, &HEADER_PRESS_VTBL);
   }
   if drag_target {
      attach_row_move(&mut wrapper, TOKEN_DM_HEADER);
   }
   gpui::write_any(wrapper, out);
}

fn wrap_dm_channel(out: *mut RawAnyElement, channel_id: u64) {
   let Some(mut wrapper) = gpui::v_stack(0.0) else {
      return;
   };
   let (drag_source, drop_target) = active_drag_visual();
   let is_source = matches!(drag_source, Some(DragSource::Channel { id, .. }) if id == channel_id);
   let drop_placement = match drop_target {
      Some(DropTarget::Channel {
         id,
         section_id: Some(_),
         placement,
      }) if id == channel_id => Some(placement),
      _ => None,
   };
   let (accent, _) = drag_accent_hsla();

   gpui::style_div(&mut wrapper, |s| {
      s.length(s.at.size[0], gpui::W_FULL);
      if is_source {
         s.float(s.at.opacity, 0.45);
      }
   });
   if !wrap_native(out, &mut wrapper) {
      return;
   }
   if let Some(placement) = drop_placement {
      wrapper = push_drop_bar(wrapper, placement == DropPlacement::After, accent);
   }
   if let Ok(channel_usize) = usize::try_from(channel_id) {
      let token = CHANNEL_TOKEN_BIT | channel_usize;
      crate::modal::listen_mouse_down(&mut wrapper, token as *mut u8, &CHANNEL_PRESS_VTBL);
      attach_row_move(&mut wrapper, token);
   }
   gpui::write_any(wrapper, out);
}

fn write_category_header(
   out: *mut RawAnyElement,
   section: &phoenix_runtime::DmSectionSpec,
   count: usize,
) -> bool {
   let Some(mut row) = gpui::h_row(4.0, false) else {
      return false;
   };
   let pal = crate::mana_theme::sunbird_palette();
   let text_hsla = section.color.map_or_else(
      || crate::mana_theme::color_to_hsla(pal.text_muted, None),
      |rgb| gpui::argb_to_hsla(0xFF00_0000 | rgb),
   );
   let (drag_source, drop_target) = active_drag_visual();
   let is_source = matches!(drag_source, Some(DragSource::Category(ref id)) if id == &section.id);
   let drop_placement = match drop_target {
      Some(DropTarget::Category {
         ref section_id,
         placement,
      }) if section_id == &section.id => Some(placement),
      _ => None,
   };
   let (accent, accent_tint) = drag_accent_hsla();

   gpui::style_div(&mut row, |s| {
      s.length(s.at.size[0], gpui::W_FULL);
      s.length(s.at.size[1], gpui::gpui_px(CATEGORY_HEADER_HEIGHT));
      s.set(s.at.align_items, ALIGN_CENTER);
      s.pad_xy(10.0, 2.0);
      s.lengths(&s.at.corner_radii, gpui::gpui_px(4.0));
      if is_source {
         s.float(s.at.opacity, 0.45);
      }
      if drop_placement == Some(DropPlacement::Into) {
         s.lengths(&s.at.border_widths, gpui::gpui_px(1.5));
         s.hsla(s.at.border_color, accent);
         s.solid_background(accent_tint);
      }
   });
   let token = intern_section_token(&section.id);
   gpui::pointing(&mut row);
   #[cfg(all(windows, x86_desktop))]
   gpui::hover_background(
      &mut row,
      &format!(
         "sunbird-dm-cat-{}",
         token.saturating_sub(TOKEN_SECTION_BASE)
      ),
      crate::mana_theme::color_to_hsla(pal.text_muted, Some(0.08)),
   );

   let chevron = if section.collapsed { "▸" } else { "▾" };
   let text = format!("{chevron}  {} — {count}", section.name.to_uppercase());
   let Some(mut label) = gpui::raw_div() else {
      return false;
   };
   gpui::style_div(&mut label, |s| {
      s.length(s.at.font_size, gpui::gpui_px(11.5));
      s.length(s.at.line_height, gpui::gpui_px(16.0));
      s.hsla(s.at.text_color, text_hsla);
      s.float(s.at.flex_shrink, 1.0);
      s.set(s.at.overflow_x, OVERFLOW_HIDDEN);
      if let Some(field) = s.at.font_weight {
         s.float(field, 600.0);
      }
   });
   let Some(mut any_text) = gpui::str_to_any(&text) else {
      return false;
   };
   if !gpui::push_any(&mut label, &mut any_text) {
      return false;
   }
   let mut row = gpui::push_div(row, label);
   if matches!(
      drop_placement,
      Some(DropPlacement::Before | DropPlacement::After)
   ) {
      row = push_drop_bar(row, drop_placement == Some(DropPlacement::After), accent);
   }
   crate::modal::listen_mouse_down(&mut row, token as *mut u8, &HEADER_PRESS_VTBL);
   attach_row_move(&mut row, token);
   gpui::write_any(row, out);
   true
}

fn intern_section_token(section_id: &str) -> usize {
   let mut guard = sections_lock();
   let reg = guard.get_or_insert_with(SectionRegistry::default);
   let token = if let Some(&token) = reg.by_id.get(section_id) {
      token
   } else {
      let idx = if let Some(free) = reg.slots.iter().position(Option::is_none) {
         reg.slots[free] = Some(section_id.to_owned());
         free
      } else {
         reg.slots.push(Some(section_id.to_owned()));
         reg.slots.len() - 1
      };
      let token = TOKEN_SECTION_BASE + idx;
      reg.by_id.insert(section_id.to_owned(), token);
      token
   };
   drop(guard);
   token
}

fn lookup_section_id(token: usize) -> Option<String> {
   let idx = token.checked_sub(TOKEN_SECTION_BASE)?;
   sections_lock().as_ref()?.slots.get(idx)?.clone()
}

pub(super) fn prune_sections(layout: &DmListLayoutSpec) {
   let active: HashSet<&str> = layout.sections.iter().map(|s| s.id.as_str()).collect();
   let mut guard = sections_lock();
   if let Some(reg) = guard.as_mut() {
      reg.by_id.retain(|id, &mut token| {
         let keep = active.contains(id.as_str());
         if !keep
            && let Some(slot) = token
               .checked_sub(TOKEN_SECTION_BASE)
               .and_then(|i| reg.slots.get_mut(i))
         {
            *slot = None;
         }
         keep
      });
      while matches!(reg.slots.last(), Some(None)) {
         reg.slots.pop();
      }
   }
}

pub(super) fn clear_sections() {
   *sections_lock() = None;
}

const fn pressed(event: *const u8, button: u8) -> bool {
   // SAFETY: GPUI passes the live `MouseDownEvent`, which outlives the
   // dispatch this reads one byte of.
   !event.is_null() && unsafe { event.add(BUTTON).read() } == button
}

fn channel_section_in_snapshot(channel_id: u64) -> Option<String> {
   SNAPSHOT.with(|cell| {
      cell.borrow().rows.iter().find_map(|row| {
         match row {
            VirtualRow::Channel { id, section_id } if *id == channel_id => section_id.clone(),
            _ => None,
         }
      })
   })
}

fn decode_hovered_row(token: usize) -> Option<HoveredRow> {
   if token == TOKEN_DM_HEADER {
      return Some(HoveredRow::DmHeader);
   }
   if token & CHANNEL_TOKEN_BIT != 0 {
      let id = (token & !CHANNEL_TOKEN_BIT) as u64;
      return Some(HoveredRow::Channel {
         id,
         section_id: channel_section_in_snapshot(id),
      });
   }
   lookup_section_id(token).map(HoveredRow::Category)
}

fn compute_drop_target(
   source: &DragSource,
   hovered: &HoveredRow,
   after: bool,
) -> Option<DropTarget> {
   let placement = if after {
      DropPlacement::After
   } else {
      DropPlacement::Before
   };
   match (source, hovered) {
      (DragSource::Category(src), HoveredRow::Category(tgt)) if src != tgt => {
         Some(DropTarget::Category {
            section_id: tgt.clone(),
            placement,
         })
      },
      (
         DragSource::Category(src),
         HoveredRow::Channel {
            section_id: Some(sec),
            ..
         },
      ) if src != sec => {
         Some(DropTarget::Category {
            section_id: sec.clone(),
            placement:  DropPlacement::After,
         })
      },
      (
         DragSource::Category(_)
         | DragSource::Channel {
            section_id: Some(_),
            ..
         },
         HoveredRow::DmHeader
         | HoveredRow::Channel {
            section_id: None, ..
         },
      ) => Some(DropTarget::DmHeader),
      (DragSource::Channel { .. }, HoveredRow::Category(tgt)) => {
         Some(DropTarget::Category {
            section_id: tgt.clone(),
            placement:  DropPlacement::Into,
         })
      },
      (
         DragSource::Channel { id: src_id, .. },
         HoveredRow::Channel {
            id: tgt_id,
            section_id: Some(sec),
         },
      ) if src_id != tgt_id => {
         Some(DropTarget::Channel {
            id: *tgt_id,
            section_id: Some(sec.clone()),
            placement,
         })
      },
      _ => None,
   }
}

fn begin_drag(owner: u64, source: DragSource) {
   let grab_screen = phoenix_ui_desktop::pointer().map(|at| (at.x, at.y));
   *drag_lock() = Some(DragState {
      owner,
      source,
      grab_screen,
      grab_window: None,
      active: false,
      target: None,
      target_token: None,
   });
   DRAG_TRACKING.store(true, Ordering::Release);
   crate::modal::refresh_overlays();
}

unsafe fn header_press(
   data: *const u8,
   event: *mut u8,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   app: *mut u8,
) {
   let _ = std::panic::catch_unwind(|| {
      if phase != crate::modal::PHASE_BUBBLE || !crate::modal::hovered(hitbox, window) {
         return;
      }
      let Some(owner) = state_lock().owner else {
         return;
      };
      let token = data as usize;
      if token == TOKEN_DM_HEADER {
         if pressed(event, LEFT) && layout_flags().is_some_and(|(_, c)| c) {
            phoenix_runtime::wasm_dm_section(Some(owner), DmSectionEvent::ToggleDmSection);
         }
         return;
      }
      let Some(section_id) = lookup_section_id(token) else {
         return;
      };
      if pressed(event, RIGHT) {
         clear_drag();
         // SAFETY: `app` is the live `&mut App` passed by GPUI.
         unsafe { crate::modal::stop_propagation(app) };
         phoenix_runtime::wasm_dm_section(Some(owner), DmSectionEvent::ContextMenu(section_id));
      } else if pressed(event, LEFT) {
         // SAFETY: `app` is the live `&mut App` passed by GPUI.
         unsafe { crate::modal::stop_propagation(app) };
         if MOVES.get().is_some() {
            begin_drag(owner, DragSource::Category(section_id));
         } else {
            phoenix_runtime::wasm_dm_section(Some(owner), DmSectionEvent::Toggle(section_id));
         }
      }
   });
}

unsafe fn channel_press(
   data: *const u8,
   event: *mut u8,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   _app: *mut u8,
) {
   let _ = std::panic::catch_unwind(|| {
      if phase != crate::modal::PHASE_CAPTURE
         || MOVES.get().is_none()
         || !crate::modal::hovered(hitbox, window)
         || !pressed(event, LEFT)
      {
         return;
      }
      let Some(owner) = state_lock().owner else {
         return;
      };
      let token = data as usize;
      if token & CHANNEL_TOKEN_BIT == 0 {
         return;
      }
      let id = (token & !CHANNEL_TOKEN_BIT) as u64;
      begin_drag(owner, DragSource::Channel {
         id,
         section_id: channel_section_in_snapshot(id),
      });
   });
}

unsafe fn row_move(
   data: *const u8,
   event: *mut u8,
   phase: u8,
   hitbox: *const c_void,
   _window: *const c_void,
   _app: *mut u8,
) {
   let _ = std::panic::catch_unwind(|| {
      if !DRAG_TRACKING.load(Ordering::Relaxed) || phase != crate::modal::PHASE_CAPTURE {
         return;
      }
      let Some(moves) = MOVES.get().copied() else {
         return;
      };
      let Some(left) = moves.left else {
         return;
      };
      if event.is_null() || hitbox.is_null() {
         return;
      }
      // SAFETY: `event` and `hitbox` are live GPUI structs with offsets decoded by
      // `sigs`.
      let ([x, y], held, [left_x, top_y, width, height]) = unsafe {
         (
            event
               .add(moves.position)
               .cast::<[f32; 2]>()
               .read_unaligned(),
            event.add(moves.pressed_button).read() == left,
            hitbox
               .cast::<u8>()
               .add(moves.hitbox_bounds)
               .cast::<[f32; 4]>()
               .read_unaligned(),
         )
      };

      if !held {
         let finished = drag_lock().take();
         DRAG_TRACKING.store(false, Ordering::Release);
         if let Some(state) = finished {
            finish_drag(state);
         }
         return;
      }

      let token = data as usize;
      let inside = (left_x..=left_x + width).contains(&x) && (top_y..=top_y + height).contains(&y);
      let after = y >= f32::mul_add(height, 0.5, top_y);
      let hovered = inside.then(|| decode_hovered_row(token)).flatten();

      let mut guard = drag_lock();
      let Some(state) = guard.as_mut() else {
         drop(guard);
         DRAG_TRACKING.store(false, Ordering::Release);
         return;
      };
      let (gx, gy) = *state.grab_window.get_or_insert((x, y));
      let mut changed = if !state.active && (x - gx).hypot(y - gy) >= DRAG_THRESHOLD_PX {
         state.active = true;
         true
      } else {
         false
      };
      if state.active {
         if let Some(row) = hovered.as_ref() {
            let next_target = compute_drop_target(&state.source, row, after);
            let next_token = next_target.as_ref().map(|_| token);
            if state.target != next_target || state.target_token != next_token {
               state.target = next_target;
               state.target_token = next_token;
               changed = true;
            }
         } else if state.target_token == Some(token) {
            state.target = None;
            state.target_token = None;
            changed = true;
         }
      }
      drop(guard);
      if changed {
         invalidate_dms();
      }
   });
}
