//! GPUI's `ScrollHandle` on a scrolling box of ours, and the scrollbar a
//! dialog's panes draw from one ([`phoenix_sigs::locate::scroll`]). GPUI
//! draws no bar itself.

use std::{
   collections::HashMap,
   ffi::c_void,
   hash::{
      DefaultHasher,
      Hash as _,
      Hasher as _,
   },
   sync::{
      LazyLock,
      Mutex,
      MutexGuard,
      OnceLock,
      PoisonError,
   },
};

use phoenix_runtime::PageNode;
use phoenix_sigs::locate::scroll::ScrollHandle;

use crate::gpui::RawDiv;

type NewFn = unsafe extern "C" fn() -> usize;
type SetOffsetFn = unsafe extern "C" fn(*const usize, f32, f32);

static LAYOUT: OnceLock<ScrollHandle> = OnceLock::new();

pub fn install(ix: &crate::located::LazyIndex<'_>) {
   match crate::located::get("scroll::scroll_handle", || {
      phoenix_sigs::locate::scroll::scroll_handle(ix)
   }) {
      Ok(layout) => {
         let _ = LAYOUT.set(layout);
      },
      Err(err) => log::warn!("scroll handle: {err}, no scrollbars and drags don't scroll"),
   }
}

/// Where a tracked box is scrolled to, as its last frame left it.
#[derive(Clone, Copy)]
pub struct Position {
   /// `x` then `y`, each from minus `range` to 0.
   pub offset: [f32; 2],
   /// How far the content runs past the box.
   pub range:  [f32; 2],
}

/// A `ScrollHandle`'s `Rc`, whose one reference here is never given back.
#[derive(Clone, Copy)]
pub struct Handle(usize);

impl Handle {
   /// A new handle, on the UI thread where the build has one.
   pub fn new() -> Option<Self> {
      let layout = LAYOUT.get()?;
      // SAFETY: `sigs` checked `new` takes nothing and returns the `Rc`.
      Some(Self(unsafe {
         std::mem::transmute::<usize, NewFn>(layout.new)()
      }))
   }

   /// None while something borrows the offset.
   pub fn position(self) -> Option<Position> {
      let layout = LAYOUT.get()?;
      // SAFETY: the handle's `offset` is a live `Rc<RefCell<Point>>` and
      // `max_offset` a `Size` in the handle, both decoded by `sigs`; the cell
      // is read only when nothing borrows it.
      unsafe {
         let handle = std::ptr::with_exposed_provenance::<u8>(self.0);
         let cell = handle
            .add(layout.offset)
            .cast::<*const u8>()
            .read_unaligned();
         (cell.add(layout.borrow).cast::<isize>().read_unaligned() == 0).then(|| {
            Position {
               offset: cell.add(layout.point).cast::<[f32; 2]>().read_unaligned(),
               range:  handle
                  .add(layout.max_offset)
                  .cast::<[f32; 2]>()
                  .read_unaligned(),
            }
         })
      }
   }

   /// Scrolls the box between frames, on the UI thread.
   pub fn scroll_to(self, [x, y]: [f32; 2]) {
      if let Some(layout) = LAYOUT.get() {
         // SAFETY: `set_offset` takes the address of a `ScrollHandle`, here
         // our copy of its `Rc` pointer; the offset cell is free between
         // frames.
         unsafe {
            std::mem::transmute::<usize, SetOffsetFn>(layout.set_offset)(&raw const self.0, x, y);
         }
      }
   }

   /// Has `div`, a scrolling box with an id and no handle yet, scroll by this
   /// one.
   pub fn track(self, div: &mut RawDiv) {
      let (Some(layout), Some(interactivity)) = (LAYOUT.get(), crate::modal::interactivity(div))
      else {
         return;
      };
      // SAFETY: `interactivity` is the div's live `Interactivity`, whose
      // `tracked_scroll_handle` starts empty and takes one counted reference.
      unsafe {
         let strong = std::ptr::with_exposed_provenance_mut::<usize>(self.0);
         strong.write(strong.read() + 1);
         interactivity
            .add(layout.tracked)
            .cast::<usize>()
            .write_unaligned(self.0);
      }
   }
}

/// A pane's scrollbar between frames.
#[derive(Clone, Copy)]
struct Bar {
   handle:  Handle,
   /// The nodes last drawn in it, whose height GPUI knows a frame later.
   content: u64,
   /// The pointer's `y` and the box's offset when its thumb was pressed.
   drag:    Option<(f32, f32)>,
}

#[derive(Default)]
struct Bars {
   /// By box id, so GPUI's element state keeps reading the same handle.
   open: HashMap<String, Bar>,
   /// Those of closed pages, which the next boxes take.
   free: Vec<Handle>,
}

static BARS: LazyLock<Mutex<Bars>> = LazyLock::new(Mutex::default);

fn bars() -> MutexGuard<'static, Bars> {
   BARS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Shorter than this a thumb is hard to grab.
const MIN_THUMB: f32 = 32.0;

/// A thumb's place in its box, in pixels from the top.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Thumb {
   pub top:    f32,
   pub height: f32,
}

/// The thumb of a `height` tall box scrolled to `offset` of `range`, or None
/// while its content fits.
fn thumb(height: f32, offset: f32, range: f32) -> Option<Thumb> {
   if range < 1.0 || height <= MIN_THUMB {
      return None;
   }
   // The thumb is to the track as the view is to the content.
   let size = (height / (height + range) * height).max(MIN_THUMB);
   Some(Thumb {
      top:    (-offset / range).clamp(0.0, 1.0) * (height - size),
      height: size,
   })
}

/// Hands the handles of the boxes whose ids start with `prefix` to the ones
/// drawn next.
pub fn recycle(prefix: &str) {
   let mut bars = bars();
   let closed = bars
      .open
      .extract_if(|id, _| id.starts_with(prefix))
      .map(|(_, bar)| bar.handle)
      .collect::<Vec<_>>();
   bars.free.extend(closed);
   drop(bars);
}

/// Tracks `div`, the `height` tall scrolling box `id` holding `nodes`, follows
/// a drag of its thumb, and returns where to draw that. Runs each frame the box
/// is built, with that frame's `window` and `app`.
pub fn attach(
   div: &mut RawDiv,
   id: &str,
   nodes: &[PageNode],
   height: f32,
   window: *mut c_void,
   app: *mut c_void,
) -> Option<Thumb> {
   let mut bars = bars();
   let Bars { open, free } = &mut *bars;
   if !open.contains_key(id) {
      let handle = free.pop().map_or_else(Handle::new, |handle| {
         handle.scroll_to([0.0, 0.0]);
         Some(handle)
      })?;
      open.insert(id.to_owned(), Bar {
         handle,
         content: 0,
         drag: None,
      });
   }
   let bar = open.get_mut(id)?;
   bar.handle.track(div);
   let mut hasher = DefaultHasher::new();
   keys(nodes, &mut hasher);
   let content = hasher.finish();
   let relaid = std::mem::replace(&mut bar.content, content) != content;
   let mut at = bar.handle.position()?;
   let drawn = thumb(height, at.offset[1], at.range[1]);
   if let Some((from, offset)) = bar.drag {
      match (phoenix_ui_desktop::pointer(), drawn) {
         (Some(pointer), Some(drawn)) if pointer.primary_down => {
            let travel = (height - drawn.height).max(1.0);
            at.offset[1] =
               (offset - (pointer.y - from) * at.range[1] / travel).clamp(-at.range[1], 0.0);
            bar.handle.scroll_to(at.offset);
         },
         _ => bar.drag = None,
      }
   }
   let dragged = bar.drag.is_some();
   drop(bars);
   if dragged || relaid {
      crate::modal::schedule_next_frame(window, app);
   }
   thumb(height, at.offset[1], at.range[1])
}

fn keys(nodes: &[PageNode], into: &mut DefaultHasher) {
   for node in nodes {
      node.key.hash(into);
      keys(&node.children, into);
   }
}

/// Starts dragging box `id`'s thumb from where the pointer is.
pub fn grab(id: &str) {
   let Some(pointer) = phoenix_ui_desktop::pointer() else {
      return;
   };
   if let Some(bar) = bars().open.get_mut(id)
      && let Some(at) = bar.handle.position()
   {
      bar.drag = Some((pointer.y, at.offset[1]));
   }
   // Nothing repaints while the pointer rests, so the first frame of the drag
   // is asked for here.
   crate::modal::refresh_overlays();
}

#[cfg(test)]
mod tests {
   use super::{
      Thumb,
      thumb,
   };

   #[test]
   fn a_thumb_spans_its_share_of_the_box() {
      assert_eq!(thumb(400.0, 0.0, 0.0), None, "nothing to scroll");
      let half = Thumb {
         top:    0.0,
         height: 200.0,
      };
      assert_eq!(thumb(400.0, 0.0, 400.0), Some(half));
      assert_eq!(
         thumb(400.0, -400.0, 400.0),
         Some(Thumb { top: 200.0, ..half })
      );
      // Long content keeps a thumb to grab, which still reaches the end.
      assert_eq!(
         thumb(400.0, -40_000.0, 40_000.0),
         Some(Thumb {
            top:    368.0,
            height: 32.0,
         })
      );
   }
}
