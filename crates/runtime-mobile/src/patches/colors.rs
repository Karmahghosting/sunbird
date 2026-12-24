//! `phoenix.ui.remapColors`: colour swaps applied to every batch Rust sends.
//!
//! The map applies in the sink, so it reaches the screens no other patch
//! targets (settings pages, sheets, menus, toasts). Views already on screen
//! keep their colours until Phoenix draws them again.

use std::sync::{
   Arc,
   Mutex,
   PoisonError,
   RwLock,
   atomic::{
      AtomicBool,
      AtomicU64,
      Ordering,
   },
};

use phoenix_ui_mobile::{
   Op,
   recolor::{
      ColorMap,
      recolor,
   },
};

use crate::patches::ACTIVE;

/// Every plugin's maps in registration order, by handle.
static MAPS: Mutex<Vec<(u64, String, ColorMap)>> = Mutex::new(Vec::new());
/// The maps merged, later ones winning, or `None` when there are none.
static MERGED: RwLock<Option<Arc<ColorMap>>> = RwLock::new(None);
/// Whether [`MERGED`] holds a map, read on every batch.
static ON: AtomicBool = AtomicBool::new(false);

/// Adds `map` for `plugin` and returns a handle for [`remove`].
pub fn add(plugin: String, map: ColorMap) -> u64 {
   static NEXT: AtomicU64 = AtomicU64::new(1);
   let handle = NEXT.fetch_add(1, Ordering::Relaxed);
   ACTIVE.store(true, Ordering::Release);
   let mut maps = MAPS.lock().unwrap_or_else(PoisonError::into_inner);
   maps.push((handle, plugin, map));
   merge(&maps);
   drop(maps);
   handle
}

/// Undoes an [`add`].
pub fn remove(handle: u64) {
   let mut maps = MAPS.lock().unwrap_or_else(PoisonError::into_inner);
   maps.retain(|(id, ..)| *id != handle);
   merge(&maps);
   drop(maps);
}

/// Drops every map `plugin` added.
pub fn forget(plugin: &str) {
   let mut maps = MAPS.lock().unwrap_or_else(PoisonError::into_inner);
   let before = maps.len();
   maps.retain(|(_, owner, _)| owner != plugin);
   if maps.len() != before {
      merge(&maps);
   }
}

fn merge(maps: &[(u64, String, ColorMap)]) {
   let mut merged = ColorMap::default();
   for (_, _, map) in maps {
      merged.extend(map);
   }
   let merged = (!merged.is_empty()).then(|| Arc::new(merged));
   ON.store(merged.is_some(), Ordering::Release);
   *MERGED.write().unwrap_or_else(PoisonError::into_inner) = merged;
}

/// Swaps colours in `ops` by every plugin's maps. Returns whether any changed.
pub fn apply(ops: &mut [Op]) -> bool {
   if !ON.load(Ordering::Acquire) {
      return false;
   }
   let Some(map) = MERGED
      .read()
      .unwrap_or_else(PoisonError::into_inner)
      .clone()
   else {
      return false;
   };
   recolor(ops, &map)
}
