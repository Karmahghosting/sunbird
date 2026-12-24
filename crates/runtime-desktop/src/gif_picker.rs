//! Plugin buttons beside the GIF picker's search bar.

use std::{
   cell::Cell,
   ffi::c_void,
   panic::{
      self,
      AssertUnwindSafe,
   },
   ptr,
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
use phoenix_runtime::MenuEntry;
use phoenix_sigs::locate::gif_picker::{
   self,
   GifPicker,
};

use crate::{
   accessories,
   composer::buttons::{
      self,
      Button,
   },
   gpui::{
      self,
      RawDiv,
      RcFnVtbl,
      gpui_px,
      gpui_rems,
      h_row,
      push_any,
      push_div,
      raw_div,
      style_div,
   },
};

/// A plugin button, drawn as Discord's own select over `menu` when it has
/// rows.
struct Entry {
   button: Button,
   menu:   Vec<MenuEntry>,
}

static BUTTONS: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

type SearchBarFn =
   unsafe extern "C" fn(*mut RawDiv, usize, usize, usize, usize, usize) -> *mut RawDiv;

static SEARCH_BAR: OnceLock<SearchBarFn> = OnceLock::new();

/// The search bar's buttons sit this far apart and from the bar.
const GAP_REMS: f32 = 0.75;
const ALIGN_CENTER: u8 = 4;
const POSITION_ABSOLUTE: u8 = 1;
/// Wide enough for the longest provider name and the chevron.
const SELECT_REMS: f32 = 10.0;

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   hook_front_page(image, ix);
   let found = match crate::located::get("gif_picker::gif_picker", || gif_picker::gif_picker(ix)) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("gif picker: {err}, plugin GIF picker additions stay off");
         return;
      },
   };
   hook_search(image, ix, found.render);
   // Call-site hooks only rewrite x86 calls, and arm64 keeps the bar hook.
   if let Some(site) = found.header_row.filter(|_| crate::X86_CODE) {
      // SAFETY: runs from `prepare` before Discord's threads, and `row` takes
      // `Div::child`'s return slot, parent and child.
      if let Some(orig) = unsafe {
         crate::hook_call::<ChildFn>(image, site, row as *const () as usize, "gif picker row")
      } {
         let _ = ROW_CHILD.set(orig);
         log::info!("gif picker: hooked the header row @ {site:#x}");
      }
      // Where the render adds the row, `search_bar` names the last children
      // copy after the bar's builder (a `Vec` on Windows and Linux
      // 2.0.100825), which the bar detour must not take for a `Div`.
      return;
   }
   hook_bar(image, &found);
}

type FrontPageFn = unsafe extern "C" fn(*mut u64, usize, usize) -> *mut u64;

static FRONT_PAGE: OnceLock<FrontPageFn> = OnceLock::new();
/// Set when a plugin's select changed what the picker shows, so the next
/// picker skips Discord's session cache of its categories and trending tile
/// and fetches them again.
static REFETCH: AtomicBool = AtomicBool::new(false);

fn hook_front_page(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let at = match crate::located::get("gif_picker::gif_front_page", || {
      gif_picker::gif_front_page(ix)
   }) {
      Ok(at) => at,
      Err(err) => {
         log::warn!("gif picker: {err}, a provider change shows on the next start");
         return;
      },
   };
   // SAFETY: runs from `prepare` before Discord's threads, and `front_page`
   // has the read's signature with the return slot first.
   if let Some(orig) = unsafe {
      crate::hook_sret::<FrontPageFn>(
         image,
         at,
         front_page as *const () as usize,
         "gif picker: front page hook failed",
      )
   } {
      let _ = FRONT_PAGE.set(orig);
   }
}

/// The front page cache read, answering a miss (`u64::MAX` in the slot's
/// first word) once after [`REFETCH`] is set, so Discord fetches and caches
/// it again.
unsafe extern "C" fn front_page(out: *mut u64, client: usize, format: usize) -> *mut u64 {
   if REFETCH.swap(false, Ordering::Relaxed) {
      // SAFETY: `out` is the caller's return slot, whose first word is the
      // `None` niche the read itself writes on a miss.
      unsafe { out.write(u64::MAX) };
      return out;
   }
   let orig = *FRONT_PAGE
      .get()
      .expect("the detour only runs once FRONT_PAGE is set");
   // SAFETY: the call's own arguments.
   unsafe { orig(out, client, format) }
}

type SearchFn = unsafe extern "C" fn(*mut u8, *mut RawString, *mut c_void);
type QueryChangedFn = unsafe extern "C" fn(*mut u8, *mut c_void, *mut c_void);
type SpawnFn = unsafe extern "C" fn(*mut u8, usize, usize, usize, usize, usize) -> *mut u8;
type RenderFn = unsafe extern "C" fn(*mut u8, *mut u8, *mut c_void, *mut c_void) -> *mut u8;

/// Rust's `String` as Discord lays it out.
#[repr(C)]
struct RawString {
   capacity: usize,
   bytes:    *const u8,
   len:      usize,
}

/// What the picker last searched for.
#[derive(Clone)]
enum Searched {
   /// The search field's text, which its change handler reads again.
   Field,
   /// A category's name.
   Text(Box<[u8]>),
}

static SEARCH: OnceLock<SearchFn> = OnceLock::new();
static QUERY_CHANGED: OnceLock<QueryChangedFn> = OnceLock::new();
static SPAWN: OnceLock<SpawnFn> = OnceLock::new();
static RENDER: OnceLock<RenderFn> = OnceLock::new();
/// The open picker and what its results are for, `None` on its front page.
static SEARCHED: Mutex<Option<(usize, Searched)>> = Mutex::new(None);
/// Set when the picker's next draw searches again for [`SEARCHED`].
static SEARCH_AGAIN: AtomicBool = AtomicBool::new(false);

thread_local! {
   /// Whether the change handler running now spawned a search.
   static SPAWNED: Cell<bool> = const { Cell::new(false) };
}

fn hook_search(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>, render: usize) {
   let found = match crate::located::get("gif_picker::gif_search", || gif_picker::gif_search(ix)) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("gif picker: {err}, a provider change goes back to the picker's front page");
         return;
      },
   };
   // SAFETY: runs from `prepare` before Discord's threads, and each detour
   // takes its target's arguments, the builder's and the render's with the
   // return slot first.
   unsafe {
      let Some(search) = crate::hook::<SearchFn>(
         image,
         found.search,
         searched as *const () as usize,
         "gif search",
      ) else {
         return;
      };
      let Some(changed) = crate::hook::<QueryChangedFn>(
         image,
         found.query_changed,
         query_changed as *const () as usize,
         "gif search field",
      ) else {
         return;
      };
      let Some(spawn) = crate::hook_sret::<SpawnFn>(
         image,
         found.spawn,
         spawned as *const () as usize,
         "gif picker: search task hook failed",
      ) else {
         return;
      };
      let _ = (
         SEARCH.set(search),
         QUERY_CHANGED.set(changed),
         SPAWN.set(spawn),
      );
      if let Some(orig) = crate::hook_sret::<RenderFn>(
         image,
         render,
         rendered as *const () as usize,
         "gif picker: render hook failed",
      ) {
         let _ = RENDER.set(orig);
      }
   }
}

/// `GifPicker::search`, noting the text a category searches for.
unsafe extern "C" fn searched(picker: *mut u8, query: *mut RawString, cx: *mut c_void) {
   // SAFETY: `query` points to the `String` the caller moves in, read before
   // the search takes it.
   let text = unsafe {
      query.as_ref().and_then(|query| {
         (query.len <= query.capacity && query.len < 4096 && !query.bytes.is_null())
            .then(|| Box::<[u8]>::from(std::slice::from_raw_parts(query.bytes, query.len)))
      })
   };
   *lock(&SEARCHED) = text
      .filter(|text| !text.is_empty())
      .map(|text| (picker as usize, Searched::Text(text)));
   let orig = *SEARCH
      .get()
      .expect("the detour only runs once SEARCH is set");
   // SAFETY: the call's own arguments.
   unsafe { orig(picker, query, cx) };
}

/// The search field's change handler, noting whether it searched or went
/// back to the front page.
unsafe extern "C" fn query_changed(picker: *mut u8, window: *mut c_void, cx: *mut c_void) {
   SPAWNED.set(false);
   let orig = *QUERY_CHANGED
      .get()
      .expect("the detour only runs once QUERY_CHANGED is set");
   // SAFETY: the call's own arguments.
   unsafe { orig(picker, window, cx) };
   *lock(&SEARCHED) = SPAWNED.get().then_some((picker as usize, Searched::Field));
}

unsafe extern "C" fn spawned(
   out: *mut u8,
   a1: usize,
   a2: usize,
   a3: usize,
   a4: usize,
   a5: usize,
) -> *mut u8 {
   SPAWNED.set(true);
   let orig = *SPAWN.get().expect("the detour only runs once SPAWN is set");
   // SAFETY: forwards every register argument the builder may take.
   unsafe { orig(out, a1, a2, a3, a4, a5) }
}

/// The picker's render, first searching again when a provider change asked
/// for it.
unsafe extern "C" fn rendered(
   out: *mut u8,
   picker: *mut u8,
   window: *mut c_void,
   cx: *mut c_void,
) -> *mut u8 {
   if SEARCH_AGAIN.swap(false, Ordering::Relaxed) {
      let again = lock(&SEARCHED)
         .as_ref()
         .filter(|(at, _)| *at == picker as usize)
         .map(|(_, searched)| searched.clone());
      match again {
         Some(Searched::Field) => {
            if let Some(&orig) = QUERY_CHANGED.get() {
               // SAFETY: the render's own picker, window and `Context`, which
               // the handler takes as its subscription does.
               unsafe { orig(picker, window, cx) };
            }
         },
         Some(Searched::Text(text)) => {
            if let Some(&orig) = SEARCH.get() {
               // ponytail: leaks the text once per provider change, since the
               // task reads it after this returns and a capacity of 0 never
               // frees it.
               let text = Box::leak(text);
               let mut query = RawString {
                  capacity: 0,
                  bytes:    text.as_ptr(),
                  len:      text.len(),
               };
               // SAFETY: the render's own `&mut GifPicker` and `Context`, and
               // a `String` that borrows leaked bytes, which dropping it
               // never frees.
               unsafe { orig(picker, &raw mut query, cx) };
            }
         },
         None => {},
      }
   }
   let orig = *RENDER
      .get()
      .expect("the detour only runs once RENDER is set");
   // SAFETY: the call's own arguments.
   unsafe { orig(out, picker, window, cx) }
}

/// What a provider change does to the open picker: searches again for what
/// it shows, or closes and opens it again to load its front page.
fn refresh() {
   // Also makes the front page the picker goes back to load again.
   REFETCH.store(true, Ordering::Relaxed);
   if RENDER.get().is_some() && lock(&SEARCHED).is_some() {
      SEARCH_AGAIN.store(true, Ordering::Relaxed);
   } else {
      reopen();
   }
}

/// Closes and opens the picker through Discord's own Ctrl+G.
#[cfg(any(x86_desktop, target_os = "macos"))]
fn reopen() {
   crate::gpui_shortcuts::press_after_input(&[b"g", b"g"]);
}

/// Linux arm64 has no key dispatch to press Ctrl+G with, so the next picker
/// shows the change.
#[cfg(not(any(x86_desktop, target_os = "macos")))]
const fn reopen() {}

type ChildFn = unsafe extern "C" fn(*mut RawDiv, *mut RawDiv, *mut RawDiv) -> *mut RawDiv;

static ROW_CHILD: OnceLock<ChildFn> = OnceLock::new();

/// `Div::child(out, header, row)`, with the buttons floated over the end of
/// `row` first. 2.0.101321's row is a block div around the bar, which would
/// stack children pushed after it under the input.
unsafe extern "C" fn row(out: *mut RawDiv, header: *mut RawDiv, child: *mut RawDiv) -> *mut RawDiv {
   let orig = *ROW_CHILD
      .get()
      .expect("the detour only runs once ROW_CHILD is set");
   if !child.is_null() {
      let _ = panic::catch_unwind(AssertUnwindSafe(|| join(child)));
   }
   // SAFETY: the call's own arguments.
   unsafe { orig(out, header, child) }
}

fn hook_bar(image: &Image<'static>, found: &GifPicker) {
   // SAFETY: runs from `prepare` before Discord's threads, and `bar` has the
   // builder's signature with the return slot first.
   if let Some(orig) = unsafe {
      crate::hook_sret::<SearchBarFn>(
         image,
         found.search_bar,
         bar as *const () as usize,
         "gif picker: search bar hook failed",
      )
   } {
      let _ = SEARCH_BAR.set(orig);
      log::info!(
         "gif picker: hooked the search bar @ {:#x}",
         found.search_bar
      );
   }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
   mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn buttons_ready() -> bool {
   SEARCH_BAR.get().is_some() || ROW_CHILD.get().is_some()
}

/// Adds or replaces the button with `button.id` and redraws.
pub fn set_button(button: Button, menu: Vec<MenuEntry>) {
   let mut buttons = lock(&BUTTONS);
   match buttons
      .iter_mut()
      .find(|known| known.button.id == button.id)
   {
      Some(known) => {
         let chosen = |menu: &[MenuEntry]| menu.iter().position(|row| row.on);
         if chosen(&known.menu) != chosen(&menu) {
            REFETCH.store(true, Ordering::Relaxed);
         }
         known.button = button;
         known.menu = menu;
      },
      None => buttons.push(Entry { button, menu }),
   }
   drop(buttons);
   accessories::invalidate_discord_windows();
}

/// Whether the plain button `id` sits in the picker. Rows with a menu are
/// Discord's select, which keeps the picker open.
#[cfg(any(x86_desktop, target_os = "macos"))]
pub fn holds(id: u64) -> bool {
   lock(&BUTTONS)
      .iter()
      .any(|entry| entry.button.id == id && entry.menu.is_empty())
}

/// Takes down whatever `id` names, if it is ours.
pub fn remove(id: u64) {
   let mut buttons = lock(&BUTTONS);
   let before = buttons.len();
   buttons.retain(|entry| entry.button.id != id);
   let gone = buttons.len() != before;
   drop(buttons);
   if gone {
      accessories::invalidate_discord_windows();
   }
}

unsafe extern "C" fn bar(
   out: *mut RawDiv,
   a1: usize,
   a2: usize,
   a3: usize,
   a4: usize,
   a5: usize,
) -> *mut RawDiv {
   let orig = *SEARCH_BAR
      .get()
      .expect("the detour only runs once SEARCH_BAR is set");
   // SAFETY: forwards every register argument the builder may take.
   let out = unsafe { orig(out, a1, a2, a3, a4, a5) };
   if !out.is_null() {
      let _ = panic::catch_unwind(AssertUnwindSafe(|| join(out)));
   }
   out
}

/// Floats the plugin buttons over the bar's right end and pads the bar so its
/// input stops short of them. The render adds the input to the bar after its
/// builder returns, so a button pushed here as a child would come before it.
fn join(slot: *mut RawDiv) {
   let cells = cells();
   if cells.is_empty() {
      return;
   }
   let width = cells.iter().map(|&(_, rems)| rems).sum::<f32>() + GAP_REMS;
   let Some(mut over) = h_row(0.0, false) else {
      return;
   };
   style_div(&mut over, |s| {
      s.set(s.at.position, POSITION_ABSOLUTE);
      s.lengths(&[s.at.inset[0], s.at.inset[1], s.at.inset[2]], gpui_px(0.0));
      s.length(s.at.padding[1], gpui_rems(GAP_REMS));
      s.set(s.at.align_items, ALIGN_CENTER);
   });
   let over = cells
      .into_iter()
      .fold(over, |row, (cell, _)| push_div(row, cell));
   with_div(slot, |mut bar| {
      style_div(&mut bar, |s| s.length(s.at.padding[1], gpui_rems(width)));
      push_div(bar, over)
   });
}

/// Replaces the div in `slot` with what `edit` makes of it.
fn with_div(slot: *mut RawDiv, edit: impl FnOnce(RawDiv) -> RawDiv) {
   // The slot holds only Discord's own `Div`, smaller than `RawDiv` (0x88 of
   // 0x100 bytes on 2498): moving a whole `RawDiv` overwrites the caller's
   // locals past it.
   let Some(size) = gpui::layout().map(|layout| layout.div.size) else {
      return;
   };
   let mut div = RawDiv::zeroed();
   // SAFETY: `slot` holds a `size`-byte div, which `size` fits in `RawDiv`
   // (checked by `sigs`), moved out here and the edited one moved back.
   unsafe { ptr::copy_nonoverlapping(slot.cast::<u8>(), div.as_mut_ptr(), size) };
   let div = edit(div);
   // SAFETY: as above, writing only the slot's own `size` bytes.
   unsafe { ptr::copy_nonoverlapping(div.as_ptr(), slot.cast::<u8>(), size) };
}

/// Each plugin button in a cell spaced from what it follows, with the cell's
/// width in rems: Discord's own select over its rows, or a button like the
/// chat bar's.
fn cells() -> Vec<(RawDiv, f32)> {
   let buttons = lock(&BUTTONS);
   let built: Vec<(RawDiv, f32)> = buttons
      .iter()
      .filter_map(|entry| {
         let mut element = if entry.menu.is_empty() {
            buttons::element(&entry.button)
         } else {
            let labels: Vec<&str> = entry.menu.iter().map(|row| row.label.as_str()).collect();
            let chosen = entry.menu.iter().position(|row| row.on);
            let id = format!("sunbird-gif-{}", entry.button.id);
            gpui::native_select(&id, &labels, chosen, &raw const SELECT_VTBL, entry.button.id)
         }?;
         let mut cell = raw_div()?;
         let select = !entry.menu.is_empty();
         style_div(&mut cell, |s| {
            s.length(s.at.padding[3], gpui_rems(GAP_REMS));
            s.float(s.at.flex_shrink, 0.0);
            if select {
               s.length(s.at.size[0], gpui_rems(SELECT_REMS + GAP_REMS));
            }
         });
         let rems = GAP_REMS + if select { SELECT_REMS } else { buttons::ICON_REMS };
         push_any(&mut cell, &mut element).then_some((cell, rems))
      })
      .collect();
   drop(buttons);
   if !built.is_empty() {
      crate::health::slot_drawn(phoenix_runtime::MountSlot::GifPicker);
   }
   built
}

static SELECT_VTBL: RcFnVtbl = RcFnVtbl::for_u64(select_changed as *const c_void);

/// A native `Select`'s `on_change(&self, &value, window, app)`, its value the
/// picked row's index and its action id the button's.
unsafe fn select_changed(
   self_ptr: *const u64,
   value: *const gpui::SharedString,
   _window: *mut c_void,
   _app: *mut c_void,
) {
   if self_ptr.is_null() || value.is_null() {
      return;
   }
   let _ = panic::catch_unwind(|| {
      // SAFETY: `self_ptr` points to `RcInner.action_id`, and `value` is the
      // `SharedString` Discord lends for this call.
      let (id, value) = unsafe { (*self_ptr, gpui::shared_str(value)) };
      let Some(row) = value.and_then(|at| at.parse::<usize>().ok()) else {
         return;
      };
      let mut buttons = lock(&BUTTONS);
      let Some(entry) = buttons.iter_mut().find(|entry| entry.button.id == id) else {
         return;
      };
      let Some(tag) = entry.menu.get(row).map(|picked| picked.tag) else {
         return;
      };
      // Drawn at once, before the plugin answers with its own update.
      for (at, option) in entry.menu.iter_mut().enumerate() {
         option.on = at == row;
      }
      drop(buttons);
      refresh();
      // The plugin runs off Discord's UI thread.
      let _ = std::thread::Builder::new()
         .name("sunbird-gif-menu".into())
         .spawn(move || phoenix_runtime::wasm::imports::menu_toggled(id, tag, true));
      accessories::invalidate_discord_windows();
   });
}
