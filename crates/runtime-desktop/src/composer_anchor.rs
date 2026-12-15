//! Positions a compact panel from the native composer button that opened it.

use std::{
   cell::{Cell, RefCell},
   ffi::c_void,
   sync::{Mutex, MutexGuard, PoisonError},
   time::{Duration, Instant},
};

use crate::redraw::{self, EntityId};

const MAX_SOURCES: usize = 256;
const GAP: f32 = 8.0;
const MARGIN: f32 = 8.0;
const MIN_WIDTH: f32 = 80.0;
const MIN_HEIGHT: f32 = 40.0;
const DISPATCH_WINDOW: Duration = Duration::from_secs(1);

#[derive(Clone, Copy)]
pub struct Anchor {
   source: Source,
   button: u64,
   bounds: [f32; 4],
   at:     Instant,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
   pub left:   f32,
   pub top:    f32,
   pub width:  f32,
   pub height: f32,
}

impl Anchor {
   pub fn window(self, window: *const c_void) -> bool {
      self.source.window == window.addr()
   }

   pub fn placement(self, width: f32) -> Option<Placement> {
      place(self.bounds, width)
   }

   pub fn dismisses(self, window: *const c_void, event: *const c_void, modal_open: bool) -> bool {
      !modal_open
         && self.window(window)
         && sources().press != Some((event.addr(), self.button, self.source))
   }

   pub fn belongs_to_button(self, ids: &[u64]) -> bool {
      ids.contains(&self.button)
   }

   pub fn mounted(self) -> bool {
      sources().find(self.button, self.source.window) == Some(self.source)
   }

   /// # Safety
   ///
   /// The caller holds this render's live GPUI Window and App on their UI thread.
   pub unsafe fn live(self, window: *mut c_void, app: *mut c_void) -> bool {
      // SAFETY: both pointers come from the overlay render, on the same thread.
      !app.is_null() && self.window(window) && self.mounted() && unsafe {
         redraw::read_root_view(window) == Some(self.source.root)
            && redraw::is_entity_live(app, &self.source.view)
      }
   }
}

fn place([x, y, button_width, button_height]: [f32; 4], requested: f32) -> Option<Placement> {
   if ![x, y, button_width, button_height, requested].into_iter().all(f32::is_finite)
      || x < 0.0
      || button_width <= 0.0
      || button_height <= 0.0
   {
      return None;
   }
   let right = x + button_width;
   let width = requested.min(right - MARGIN);
   let height = y - MARGIN - GAP;
   (right.is_finite() && width >= MIN_WIDTH && height >= MIN_HEIGHT).then_some(Placement {
      left: right - width,
      top: MARGIN,
      width,
      height,
   })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Source {
   window: usize,
   root:   EntityId,
   view:   EntityId,
}

struct Sources {
   buttons: Vec<(u64, Source)>,
   press:   Option<(usize, u64, Source)>,
}

impl Sources {
   const fn new() -> Self {
      Self { buttons: Vec::new(), press: None }
   }

   fn find(&self, id: u64, window: usize) -> Option<Source> {
      self.buttons.iter().find_map(|&(button, source)| {
         (id == button && source.window == window).then_some(source)
      })
   }

   fn draw(&mut self, id: u64, source: Source) {
      if let Some((_, was)) = self.buttons.iter_mut().find(|(button, was)| {
         id == *button && source.window == was.window
      }) {
         if *was != source && self.press.is_some_and(|(_, button, old)| button == id && old == *was) {
            self.press = None;
         }
         *was = source;
         return;
      }
      if self.buttons.len() == MAX_SOURCES {
         self.buttons.remove(0);
      }
      self.buttons.push((id, source));
   }

   fn remove(&mut self, ids: &[u64]) {
      self.buttons.retain(|(id, _)| !ids.contains(id));
      if self.press.is_some_and(|(_, id, _)| ids.contains(&id)) {
         self.press = None;
      }
   }
}

static SOURCES: Mutex<Sources> = Mutex::new(Sources::new());

fn sources() -> MutexGuard<'static, Sources> {
   SOURCES.lock().unwrap_or_else(PoisonError::into_inner)
}

thread_local! {
   static DRAWING: Cell<Option<Source>> = const { Cell::new(None) };
   /// An anchor is available only within its owner's synchronous button callback.
   static CURRENT: RefCell<Option<(String, Anchor)>> = const { RefCell::new(None) };
}

pub struct DrawScope(Option<Source>);

impl Drop for DrawScope {
   fn drop(&mut self) {
      DRAWING.set(self.0);
   }
}

/// # Safety
///
/// The composer render passed a live GPUI window on its UI thread, or null.
pub unsafe fn draw_scope(window: *mut c_void) -> DrawScope {
   // SAFETY: this is the live Window and stack of the composer render.
   let source = unsafe { redraw::read_root_view(window) }
      .zip(unsafe { redraw::read_current_view(window) })
      .map(|(root, view)| Source { window: window.addr(), root, view });
   DrawScope(DRAWING.replace(source))
}

pub fn drawn(button: u64) {
   if let Some(source) = DRAWING.get() {
      sources().draw(button, source);
   }
}

pub fn remove(ids: &[u64]) {
   sources().remove(ids);
}

pub fn capture_press(button: u64, window: *const c_void, event: *const c_void, hovered: bool) {
   let mut sources = sources();
   if hovered && !event.is_null() {
      sources.press = sources.find(button, window.addr()).map(|source| (event.addr(), button, source));
   } else if sources.press.is_some_and(|(_, id, source)| (id, source.window) == (button, window.addr())) {
      sources.press = None;
   }
}

pub fn supported() -> bool {
   #[cfg(all(windows, target_arch = "x86_64"))]
   {
      crate::edge_scroll::has_hitbox_bounds()
   }
   #[cfg(not(all(windows, target_arch = "x86_64")))]
   {
      false
   }
}

/// # Safety
///
/// `hitbox` and `window` belong to the same live GPUI button callback.
pub unsafe fn anchor(button: u64, window: *const c_void, hitbox: *const c_void) -> Option<Anchor> {
   #[cfg(all(windows, target_arch = "x86_64"))]
   {
      let source = sources().find(button, window.addr())?;
      // SAFETY: the caller supplies GPUI's live hitbox, so the verified layout applies.
      let bounds = unsafe { crate::edge_scroll::hitbox_bounds(hitbox) }?;
      // Reject malformed bounds once, regardless of the eventual requested width.
      place(bounds, MIN_WIDTH)?;
      Some(Anchor { source, button, bounds, at: Instant::now() })
   }
   #[cfg(not(all(windows, target_arch = "x86_64")))]
   {
      let _ = (button, window, hitbox);
      None
   }
}

struct PressScope(Option<(String, Anchor)>);

impl Drop for PressScope {
   fn drop(&mut self) {
      drop(CURRENT.with(|current| current.replace(self.0.take())));
   }
}

pub fn with_press<T>(owner: &str, anchor: Option<Anchor>, press: impl FnOnce() -> T) -> T {
   let _scope = PressScope(CURRENT.with(|current| {
      current.replace(anchor.map(|anchor| (owner.to_owned(), anchor)))
   }));
   press()
}

pub fn current(owner: &str) -> Option<Anchor> {
   CURRENT.with_borrow(|current| {
      current
         .as_ref()
         .filter(|(plugin, anchor)| plugin == owner && anchor.at.elapsed() <= DISPATCH_WINDOW && anchor.mounted())
         .map(|(_, anchor)| *anchor)
   })
}

#[cfg(test)]
mod tests {
   use std::{
      ffi::c_void,
      ptr,
      time::{Duration, Instant},
   };

   use super::{Anchor, Placement, Source, Sources, capture_press, current, place, remove, sources, with_press};
   use crate::redraw::test_entity;

   fn source(window: usize, generation: u32) -> Source {
      Source {
         window,
         root: test_entity(generation, 1),
         view: test_entity(generation, 2),
      }
   }

   fn sample(button: u64, source: Source) -> Anchor {
      Anchor {
         source,
         button,
         bounds: [400.0, 400.0, 20.0, 20.0],
         at: Instant::now(),
      }
   }

   #[test]
   fn right_aligns_and_keeps_room_for_the_gap() {
      let match_right = place([400.0, 420.0, 24.0, 24.0], 360.0).unwrap();
      assert_eq!(match_right, Placement { left: 64.0, top: 8.0, width: 360.0, height: 404.0 });
      assert_eq!(match_right.left + match_right.width, 424.0);
      assert_eq!(match_right.top + match_right.height, 412.0);
      let narrower = place([400.0, 420.0, 24.0, 24.0], 200.0).unwrap();
      assert_eq!(narrower.top + narrower.height, match_right.top + match_right.height);
   }

   #[test]
   fn narrows_on_the_left_and_rejects_unusable_space() {
      let narrowed = place([100.0, 400.0, 20.0, 20.0], 360.0).unwrap();
      assert_eq!((narrowed.left, narrowed.width), (8.0, 112.0));
      assert!(place([20.0, 400.0, 20.0, 20.0], 360.0).is_none());
      assert!(place([400.0, 20.0, 20.0, 20.0], 360.0).is_none());
      assert!(place([400.0, f32::NAN, 20.0, 20.0], 360.0).is_none());
      assert!(place([400.0, 400.0, 20.0, 0.0], 360.0).is_none());
   }

   #[test]
   fn treats_another_press_or_window_as_outside_the_button() {
      let button = sample(20, source(10, 1));
      sources().draw(button.button, button.source);
      let window = ptr::without_provenance::<c_void>(10);
      let event = ptr::without_provenance::<c_void>(30);
      capture_press(20, window, event, true);
      assert!(!button.dismisses(window, event, false));
      assert!(!button.dismisses(ptr::without_provenance::<c_void>(11), event, false));
      assert!(button.dismisses(window, ptr::without_provenance::<c_void>(31), false));
      capture_press(20, window, event, false);
      assert!(button.dismisses(window, event, false));
      assert!(!button.dismisses(window, event, true));
      remove(&[button.button]);
   }

   #[test]
   fn removal_forgets_the_press_and_reused_ids_require_the_new_view() {
      let mut sources = Sources::new();
      let old = source(10, 1);
      let reused = source(10, 2);
      sources.draw(20, old);
      sources.press = Some((30, 20, old));
      sources.remove(&[99]);
      assert_eq!(sources.find(20, 10), Some(old));
      assert_eq!(sources.press, Some((30, 20, old)));
      sources.remove(&[20]);
      assert!(sources.find(20, 10).is_none());
      assert!(sources.press.is_none());
      sources.draw(20, reused);
      assert_eq!(sources.find(20, 10), Some(reused));
      assert_ne!(sources.find(20, 10), Some(old));
      assert!(sources.press.is_none());
   }

   #[test]
   fn scopes_the_anchor_to_a_recent_press_from_one_plugin_and_window() {
      let anchor = sample(21, source(10, 2));
      sources().draw(anchor.button, anchor.source);
      assert!(current("plugin").is_none());
      with_press("plugin", Some(anchor), || {
         assert!(current("other").is_none());
         with_press("other", None, || assert!(current("plugin").is_none()));
         assert!(current("plugin").unwrap().window(ptr::without_provenance::<c_void>(10)));
         assert!(!current("plugin").unwrap().window(ptr::without_provenance::<c_void>(11)));
      });
      assert!(current("plugin").is_none());
      with_press("plugin", Some(Anchor { at: Instant::now() - Duration::from_secs(2), ..anchor }), || {
         assert!(current("plugin").is_none());
      });
      remove(&[anchor.button]);
   }
}
