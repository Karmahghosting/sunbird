//! Server folders that open and close as the server selection moves, for the
//! `folder-*` tweaks better-folders holds (Vencord's `BetterFolders` options).
//!
//! The server list's render calls [`apply`] before Discord's own, with the
//! live `Rail` and its `Context`. It compares the selected server and the
//! open folders with what the last render saw, and opens or closes folders
//! the way Discord's arrow keys do: a setter saves each folder open or closed
//! in a device preference, with no analytics report, and `reload` reads them
//! back into `Rail`, whose render then draws them. A press on Home waits for
//! the next render in [`HOME`].
//!
//! The first render after a switch comes on only notes what it sees, so the
//! selection that was already there moves no folder.

use std::{
   cell::RefCell,
   collections::BTreeMap,
   ffi::c_void,
   ptr,
   sync::{
      OnceLock,
      atomic::{
         AtomicBool,
         AtomicU8,
         Ordering,
      },
   },
};

use phoenix_runtime::FolderAct;
use phoenix_sigs::locate::{
   folder_toggle::{
      FolderToggle,
      Selected,
      Store,
   },
   rail::Folders,
};

use crate::{
   folder_column::{
      ContainsFn,
      is_folder,
      vec_of,
   },
   gpui::{
      RawAnyElement,
      RcFnVtbl,
   },
};

/// `fn(&Context<Rail>) -> &T`.
type ClientFn = unsafe extern "C" fn(*mut c_void) -> *mut u8;
/// `fn(&T) -> &Store`.
type StoreFn = unsafe extern "C" fn(*mut u8) -> *mut u8;
/// `fn(&Store, folder: u64, open: bool)`.
type SetOpenFn = unsafe extern "C" fn(*mut u8, u64, bool);
/// `fn(&mut Rail, &mut Context<Rail>)`.
type ReloadFn = unsafe extern "C" fn(*mut u8, *mut c_void);

const fn bit(act: FolderAct) -> u8 {
   1 << act as u8
}

struct Toggle {
   client:   ClientFn,
   store:    Store,
   set_open: SetOpenFn,
   reload:   ReloadFn,
   contains: ContainsFn,
   folders:  Folders,
   selected: Selected,
}

/// What a render saw.
struct Seen {
   selected: Option<u64>,
   open:     Vec<u64>,
}

static TOGGLE: OnceLock<Toggle> = OnceLock::new();
/// The held acts, a bit each.
static ACTS: AtomicU8 = AtomicU8::new(0);
/// Set by a press on Home until the next render.
static HOME: AtomicBool = AtomicBool::new(false);

thread_local! {
   static SEEN: RefCell<Option<Seen>> = const { RefCell::new(None) };
}

/// Finds the folder setter and the selected server, from
/// `server_list::install` once the list's render is hooked.
pub fn install(ix: &crate::located::LazyIndex<'_>) {
   let found = crate::located::RAIL_FOLDERS.get(ix).and_then(|folders| {
      Ok((
         folders,
         crate::located::FOLDER_TOGGLE.get(ix)?,
         crate::located::SELECTED_SERVER.get(ix)?,
      ))
   });
   let (folders, toggle, selected) = match found {
      Ok(found) => found,
      Err(err) => {
         log::warn!("folder toggle: {err}, folders only open and close by hand");
         return;
      },
   };
   let FolderToggle {
      client,
      store,
      set_open,
      reload,
   } = toggle;
   // SAFETY: the locators found each function with the signature its type
   // names: the folder click's own callees and `Rail`'s open check.
   let toggle = unsafe {
      Toggle {
         client: std::mem::transmute::<usize, ClientFn>(client),
         store,
         set_open: std::mem::transmute::<usize, SetOpenFn>(set_open),
         reload: std::mem::transmute::<usize, ReloadFn>(reload),
         contains: std::mem::transmute::<usize, ContainsFn>(folders.contains),
         folders,
         selected,
      }
   };
   let _ = TOGGLE.set(toggle);
   log::info!("folder toggle: ready");
}

/// Whether folders can be opened and closed on this build.
pub fn ready() -> bool {
   TOGGLE.get().is_some() && crate::server_list::ready()
}

/// Holds exactly `acts`.
pub fn set(acts: impl Iterator<Item = FolderAct>) {
   let bits = acts.fold(0, |bits, act| bits | bit(act));
   if ACTS.swap(bits, Ordering::AcqRel) != bits {
      // Home's element gains or loses its listener.
      crate::server_list::invalidate();
   }
}

fn held(act: FolderAct) -> bool {
   ACTS.load(Ordering::Acquire) & bit(act) != 0
}

/// Whether Home listens for presses.
pub fn wants_home() -> bool {
   held(FolderAct::CloseOnHome) && TOGGLE.get().is_some()
}

/// Puts Home's element in `sret` inside a div that notes presses on it.
pub fn listen_home(sret: *mut RawAnyElement) {
   let Some(mut div) = crate::gpui::raw_div() else {
      return;
   };
   // SAFETY: moves Home's element out of `sret`, which gets it back or the
   // div holding it.
   let mut home = unsafe { ptr::read(sret) };
   if !crate::gpui::push_any(&mut div, &mut home) {
      // SAFETY: puts back the element read above, which nothing took.
      unsafe { ptr::write(sret, home) };
      return;
   }
   // The listener is zero-sized, and GPUI never reads its data pointer.
   crate::modal::listen_mouse_down(&mut div, ptr::NonNull::dangling().as_ptr(), &HOME_VTBL);
   crate::gpui::write_any(div, sret);
}

static HOME_VTBL: RcFnVtbl = RcFnVtbl {
   drop_in_place: noop_drop as *const c_void,
   size:          0,
   align:         1,
   call_once:     home_press as *const c_void,
   call_mut:      home_press as *const c_void,
   call:          home_press as *const c_void,
   extra:         ptr::null(),
};

const unsafe extern "C" fn noop_drop(_data: *mut u8) {}

/// Rust ABI like the `Fn::call` slot it fills, see `modal::scrim_press`.
unsafe fn home_press(
   _data: *const u8,
   _event: *mut u8,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   _app: *mut u8,
) {
   let _ = std::panic::catch_unwind(|| {
      if phase == crate::modal::PHASE_BUBBLE && crate::modal::hovered(hitbox, window) {
         HOME.store(true, Ordering::Release);
         // Home already selected draws nothing new by itself.
         crate::server_list::invalidate();
      }
   });
}

/// Opens and closes folders for the held acts, from the list's render with
/// its live `Rail` and `Context<Rail>`, before Discord's render reads them.
pub fn apply(rail: *mut u8, cx: *mut c_void) {
   let home = HOME.swap(false, Ordering::AcqRel);
   if ACTS.load(Ordering::Acquire) == 0 || rail.is_null() || cx.is_null() {
      SEEN.set(None);
      return;
   }
   let Some(toggle) = TOGGLE.get() else {
      return;
   };
   // SAFETY: the render hands its live `Rail` on the UI thread, which the
   // reads below bound by the counts they check.
   let (tiles, selected, open) = unsafe {
      let tiles = folder_tiles(rail, toggle);
      let selected = selected(rail, toggle.selected);
      let open = tiles
         .iter()
         .filter(|tile| is_open(rail, toggle, tile.id))
         .map(|tile| tile.id)
         .collect::<Vec<_>>();
      (tiles, selected, open)
   };
   let mut wanted = open
      .iter()
      .map(|&id| (id, true))
      .collect::<BTreeMap<u64, bool>>();
   let close_all = |wanted: &mut BTreeMap<u64, bool>| {
      for open in wanted.values_mut() {
         *open = false;
      }
   };
   if home && held(FolderAct::CloseOnHome) {
      close_all(&mut wanted);
   }
   let last = SEEN.take().unwrap_or_else(|| {
      Seen {
         selected,
         open: open.clone(),
      }
   });
   if selected != last.selected {
      let folder = selected.and_then(|guild| {
         tiles
            .iter()
            .find(|tile| tile.guilds.contains(&guild))
            .map(|tile| tile.id)
      });
      match folder {
         Some(folder) => {
            let was = open.contains(&folder);
            if held(FolderAct::ForceOpen) && !was {
               wanted.insert(folder, true);
            }
            if held(FolderAct::CloseSelected) && was {
               wanted.insert(folder, false);
            }
         },
         None if held(FolderAct::CloseOutside) => close_all(&mut wanted),
         None => {},
      }
   }
   if held(FolderAct::CloseOthers) {
      let opened = wanted
         .iter()
         .filter(|&(id, &open)| open && !last.open.contains(id))
         .map(|(&id, _)| id)
         .collect::<Vec<_>>();
      // Of several opened at once, the last in the list stays.
      let kept = tiles
         .iter()
         .rev()
         .find(|tile| opened.contains(&tile.id))
         .map(|tile| tile.id);
      if let Some(kept) = kept {
         for (&id, open) in &mut wanted {
            *open &= id == kept;
         }
      }
   }
   let flips = wanted
      .iter()
      .filter(|&(id, &want)| want != open.contains(id))
      .map(|(&id, &want)| (id, want))
      .collect::<Vec<_>>();
   if !flips.is_empty() {
      // SAFETY: the list's render hands its live `Context<Rail>`, which the
      // folder click hands the same calls, and `rail` is the render's own.
      unsafe { flip(toggle, rail, cx, &flips) };
   }
   let open = wanted
      .into_iter()
      .filter_map(|(id, open)| open.then_some(id))
      .collect();
   SEEN.set(Some(Seen { selected, open }));
}

/// A folder's tile.
struct Tile {
   id:     u64,
   guilds: Vec<u64>,
}

/// The folders' tiles, in the list's order.
///
/// # Safety
///
/// `rail` is a live `Rail` on Discord's UI thread.
unsafe fn folder_tiles(rail: *const u8, toggle: &Toggle) -> Vec<Tile> {
   let folders = &toggle.folders;
   // SAFETY: as the caller promises; every read below is bounded by the
   // vectors' own counts.
   unsafe {
      let Some((tiles, count)) = vec_of(rail, folders.tiles) else {
         return Vec::new();
      };
      (0..count)
         .filter_map(|at| {
            let tile = tiles.add(at * folders.tile_size);
            if !is_folder(tile, folders) {
               return None;
            }
            let (servers, len) = vec_of(tile, folders.servers + 8)?;
            let guilds = (0..len)
               .filter_map(|n| {
                  let guild = servers.add(n * 8).cast::<*const u8>().read_unaligned();
                  (!guild.is_null()).then(|| {
                     guild
                        .offset(toggle.selected.guild_id)
                        .cast::<u64>()
                        .read_unaligned()
                  })
               })
               .collect();
            let id = tile
               .offset(folders.folder_id)
               .cast::<u64>()
               .read_unaligned();
            Some(Tile { id, guilds })
         })
         .collect()
   }
}

/// The selected server, `None` on Home and in DMs.
///
/// # Safety
///
/// `rail` is a live `Rail`.
unsafe fn selected(rail: *const u8, selected: Selected) -> Option<u64> {
   // SAFETY: the locator read both fields inside `Rail`.
   unsafe {
      let tag = rail.offset(selected.tag).read();
      (tag & 1 == 1).then(|| rail.offset(selected.tag + 8).cast::<u64>().read_unaligned())
   }
}

/// # Safety
///
/// `rail` is a live `Rail` on Discord's UI thread.
unsafe fn is_open(rail: *const u8, toggle: &Toggle, id: u64) -> bool {
   // SAFETY: as the caller promises, and `contains` reads the open set inside
   // `Rail`.
   unsafe { (toggle.contains)(rail.offset(toggle.folders.open), &raw const id) }
}

/// Saves each folder in `flips` open or closed and has `Rail` read them back.
///
/// # Safety
///
/// `rail` and `cx` are the list render's live `Rail` and `Context<Rail>` on
/// Discord's UI thread.
unsafe fn flip(toggle: &Toggle, rail: *mut u8, cx: *mut c_void, flips: &[(u64, bool)]) {
   // SAFETY: as the caller promises: the folder click hands its `cx` to the
   // same client and store accessors, and the arrow keys hand the store to
   // `set_open`.
   unsafe {
      let client = (toggle.client)(cx);
      if client.is_null() {
         return;
      }
      let store = match toggle.store {
         Store::Call(at) => std::mem::transmute::<usize, StoreFn>(at)(client),
         Store::Field(offset) => client.offset(offset),
      };
      if store.is_null() {
         return;
      }
      for &(id, open) in flips {
         (toggle.set_open)(store, id, open);
      }
      (toggle.reload)(rail, cx);
   }
   log::debug!("folder toggle: {flips:?}");
}
