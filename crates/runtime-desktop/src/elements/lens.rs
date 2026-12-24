//! A lens over the media viewer's picture while the left button is down on
//! it, for a plugin's `add-image-lens`: the picture again, magnified about
//! the pointer.
//!
//! The lens is a `Div` added last to the viewer's own, so it lies over all of
//! it and may reach past the picture. What it shows is painted by calling
//! `paint_image` again with the arguments of the viewer's own call in the same
//! frame, so an animated picture is on the same frame in both. The press is a
//! listener on the picture, and what follows it comes from the input
//! dispatcher ([`crate::gpui_shortcuts`]), which GPUI also calls while the
//! pointer is elsewhere.
//!
//! The viewer's own zoom is off meanwhile: presses on the picture stay the
//! lens's, its zoom button is hidden, and what its keys ask for is held at the
//! picture's whole size.

use std::{
   cell::{
      Cell,
      RefCell,
   },
   ffi::c_void,
   sync::{
      Mutex,
      OnceLock,
      PoisonError,
      atomic::{
         AtomicBool,
         AtomicUsize,
         Ordering,
      },
   },
};

use phoenix_hook::image::Image;
use phoenix_runtime::{
   ImageLens,
   UiRefusal,
};
use phoenix_sigs::locate::{
   mouse_input::MouseInput,
   paint::Picture,
};

use super::{
   Call,
   FOUND,
   paint::{
      HOOKS,
      IMAGE,
      QUAD,
   },
};
use crate::{
   double_click::{
      BUTTON,
      LEFT,
      press_position,
   },
   gpui::{
      self,
      RawAnyElement,
      RcFnVtbl,
      gpui_px,
   },
   redraw::{
      self,
      Target,
   },
};

/// Discord's IDs for the viewer and the box of the picture in it.
const VIEWER: &[u8] = b"media-viewer";
const MEDIA: &[u8] = b"media-viewer-media";
const ZOOM_BUTTON: &[u8] = b"media-viewer-zoom";
/// The box whose background is painted as the magnified picture.
const GLASS: &str = "sunbird-lens";

/// A wheel notch in a browser's `deltaY`, which GPUI reports as three lines.
const NOTCH: f64 = 100.0;
const LINES: f64 = 3.0;

/// The border, with a soft edge outside it and a glow inside.
const BORDER: f32 = 2.0;
const EDGE: [f32; 2] = [0.2, 0.45];
const GLOW: [f32; 10] = [0.5, 0.44, 0.36, 0.28, 0.21, 0.15, 0.1, 0.06, 0.035, 0.015];
/// The corners that have the picture drawn unsmoothed.
#[cfg(windows)]
const NEAREST: f32 = super::sharp::MARK;
#[cfg(not(windows))]
const NEAREST: f32 = 0.0;
/// CSS `grey`'s hue, saturation and lightness.
const GREY: [f32; 3] = [0.0, 0.0, 0.502];

/// `Overflow::Hidden` and `Position::Absolute`.
const HIDDEN: u8 = 2;
const ABSOLUTE: u8 = 1;
/// `Display::None` and `CursorStyle::Arrow`.
const GONE: u8 = 3;
const ARROW: u8 = 0;

/// `fn(viewer, scale, anchor, cx)`.
type SetZoomFn = unsafe extern "C" fn(*mut c_void, f32, *const c_void, *mut c_void);

struct Found {
   picture: Picture,
   input:   MouseInput,
   hidden:  u8,
}

static LOCATED: OnceLock<Found> = OnceLock::new();
static SET_ZOOM: OnceLock<SetZoomFn> = OnceLock::new();
static LENS: Mutex<Option<(u64, ImageLens)>> = Mutex::new(None);
/// Whether `LENS` holds one, read without its lock as each `Div` is laid out.
static WANTED: AtomicBool = AtomicBool::new(false);
static PRESS: RcFnVtbl = RcFnVtbl::zst(press as *const c_void);

struct Hold {
   /// The registration the press was on.
   id:      u64,
   lens:    ImageLens,
   at:      (f32, f32),
   /// What shows of the viewer's picture, once it was painted.
   picture: Option<[f32; 4]>,
}

/// The viewer's own call of `paint_image`, with a count of its picture.
struct Taken {
   call: Call,
   /// All of the picture, of which the viewer may show a part.
   all:  [f32; 4],
}

thread_local! {
   static HOLD: RefCell<Option<Hold>> = const { RefCell::new(None) };
   static TAKEN: RefCell<Option<Taken>> = const { RefCell::new(None) };
   /// Whether the lens was laid out and waits for its picture.
   static LAID: Cell<bool> = const { Cell::new(false) };
}

/// What the dispatcher does with an event.
pub enum Input {
   Pass,
   /// The lens took it.
   Drop,
   /// Passed as let go outside the window, so nothing takes it for a click.
   /// [`put_back`] returns the pointer afterwards.
   PutBack([f32; 2]),
}

/// Finds what the lens needs from [`crate::prepare`].
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = crate::located::PICTURE.get(ix).and_then(|picture| {
      let input = crate::located::MOUSE_INPUT.get(ix)?;
      // `BUTTON` was measured on one build: the release's modifiers must
      // follow it, as a move's follow its button.
      if input.up.modifiers != input.up.position + BUTTON + 1 {
         return Err("a release's button is not where a press keeps it".to_owned());
      }
      let hidden = crate::located::HIDDEN_CURSOR.get(ix)?;
      Ok(Found {
         picture,
         input,
         hidden,
      })
   });
   match found {
      Ok(found) => {
         let _ = LOCATED.set(found);
      },
      Err(err) => {
         log::warn!("image lens: {err}");
         return;
      },
   }
   match crate::located::VIEWER_ZOOM.get(ix) {
      Ok(target) => {
         // SAFETY: runs before Discord's threads, and `sigs` found the
         // function, whose signature `SetZoomFn` spells.
         let original = unsafe {
            crate::hook::<SetZoomFn>(image, target, set_zoom as *const () as usize, "viewer zoom")
         };
         if let Some(original) = original {
            let _ = SET_ZOOM.set(original);
         }
      },
      Err(err) => log::warn!("image lens: {err}"),
   }
}

/// Keeps the picture at its whole size while a plugin has a lens for it.
unsafe extern "C" fn set_zoom(
   viewer: *mut c_void,
   scale: f32,
   anchor: *const c_void,
   cx: *mut c_void,
) {
   let scale = if super::lensing() {
      scale.min(1.0)
   } else {
      scale
   };
   // SAFETY: Discord's own arguments but for the smaller scale.
   unsafe { SET_ZOOM.wait()(viewer, scale, anchor, cx) };
}

/// Puts `lens` over the viewer's picture from the next press on, or takes it
/// away.
pub fn set(lens: Option<(u64, ImageLens)>) -> Result<(), UiRefusal> {
   if lens.is_some()
      && !(super::supported()
         && LOCATED.get().is_some()
         && SET_ZOOM.get().is_some()
         && crate::modal::listens()
         && crate::modal::supports_div_id()
         && crate::gpui_shortcuts::ready())
   {
      return Err(UiRefusal::NotFoundInThisBuild);
   }
   if lens.is_some_and(|(_, lens)| lens.nearest) {
      #[cfg(not(windows))]
      return Err(UiRefusal::NotOnThisPlatform);
      #[cfg(windows)]
      if !super::sharp::ready() {
         return Err(UiRefusal::NotFoundInThisBuild);
      }
   }
   *LENS.lock().unwrap_or_else(PoisonError::into_inner) = lens;
   WANTED.store(lens.is_some(), Ordering::Release);
   crate::mana_theme::request_apply();
   Ok(())
}

/// Whether the hooks the lens takes are wanted.
pub fn wanted() -> bool {
   WANTED.load(Ordering::Acquire)
}

/// Listens on the viewer's picture, which keeps the plain pointer, hides the
/// viewer's zoom button, and adds the lens to the viewer while it is held.
///
/// # Safety
/// `window` is the live window laying out the live `div`, whose live
/// `Interactivity` is `interactivity` and whose own ID is `name`.
pub unsafe fn lay_out(window: usize, div: *mut u8, interactivity: *mut u8, name: &[u8]) {
   if name == MEDIA {
      // SAFETY: the caller's live interactivity and a zero-sized listener.
      unsafe {
         crate::modal::listen_mouse_down_at(interactivity, std::ptr::dangling_mut(), &PRESS)
      };
   }
   if name == MEDIA || name == ZOOM_BUTTON {
      // SAFETY: the caller's live `Interactivity`.
      let style = unsafe { super::layout::base_style(interactivity) };
      if let Some(style) = style {
         if name == MEDIA {
            style.set(style.at.mouse_cursor, ARROW);
         } else {
            style.set(style.at.display, GONE);
         }
      }
   }
   if name != VIEWER {
      return;
   }
   // SAFETY: the caller's live window, inside the render of the viewer's view.
   unsafe { redraw::capture(Target::Lens, window as *mut c_void) };
   let lens = HOLD.with_borrow(|hold| glass(hold.as_ref()?));
   LAID.set(lens.is_some());
   #[cfg(windows)]
   super::sharp::painted(false);
   if let Some(lens) = lens {
      // SAFETY: the caller's `Div`, whose children are not read yet.
      unsafe { crate::views::fill(div, Vec::new(), vec![lens], false) };
   }
}

/// The lens of `hold`, none while the pointer is off the picture.
#[expect(
   clippy::cast_possible_truncation,
   clippy::cast_precision_loss,
   reason = "pixels"
)]
fn glass(hold: &Hold) -> Option<RawAnyElement> {
   if let Some([left, top, width, height]) = hold.picture
      && !((left..left + width).contains(&hold.at.0) && (top..top + height).contains(&hold.at.1))
   {
      return None;
   }
   let hidden = LOCATED.get()?.hidden;
   let around = EDGE.len() as f32 + BORDER;
   let whole = 2.0f32.mul_add(around, hold.lens.size as f32);
   // A box `inset` from the lens's outer edge.
   let layer = |inset: f32| {
      let mut layer = gpui::raw_div()?;
      let radius = if hold.lens.square {
         0.0
      } else {
         whole / 2.0 - inset
      };
      gpui::style_div(&mut layer, |s| {
         s.set(s.at.position, ABSOLUTE);
         s.lengths(&s.at.inset, gpui_px(inset));
         s.lengths(&s.at.corner_radii, gpui_px(radius));
      });
      Some(layer)
   };
   let ring = |inset: f32, width: f32, alpha: f32| {
      let mut ring = layer(inset)?;
      let [hue, saturation, lightness] = GREY;
      gpui::style_div(&mut ring, |s| {
         s.lengths(&s.at.border_widths, gpui_px(width));
         s.hsla(s.at.border_color, [hue, saturation, lightness, alpha]);
      });
      Some(ring)
   };
   let mut lens = gpui::raw_div()?;
   gpui::style_div(&mut lens, |s| {
      s.set(s.at.position, ABSOLUTE);
      s.length(s.at.inset[0], gpui_px(hold.at.1 - whole / 2.0));
      s.length(s.at.inset[3], gpui_px(hold.at.0 - whole / 2.0));
      s.lengths(&s.at.size, gpui_px(whole));
      s.set(s.at.mouse_cursor, hidden);
   });
   let mut clip = layer(around)?;
   gpui::style_div(&mut clip, |s| {
      s.set(s.at.overflow_x, HIDDEN);
      s.set(s.at.overflow_y, HIDDEN);
   });
   let mut picture = gpui::raw_div()?;
   gpui::style_div(&mut picture, |s| {
      s.lengths(&s.at.size, gpui::W_FULL);
      s.solid_background([0.0, 0.0, 0.0, 1.0]);
   });
   if !crate::modal::set_div_id(&mut picture, GLASS) {
      return None;
   }
   lens = gpui::push_div(lens, gpui::push_div(clip, picture));
   for (at, alpha) in GLOW.into_iter().enumerate() {
      lens = gpui::push_div(lens, ring(around + at as f32, 1.0, alpha)?);
   }
   for (at, alpha) in EDGE.into_iter().enumerate() {
      lens = gpui::push_div(lens, ring(at as f32, 1.0, alpha)?);
   }
   lens = gpui::push_div(lens, ring(EDGE.len() as f32, BORDER, 1.0)?);
   gpui::div_any(lens)
}

/// `(self, &MouseDownEvent, phase, &Hitbox, &mut Window, &mut App)`.
unsafe fn press(
   _data: *const u8,
   event: *const c_void,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   _app: *mut u8,
) {
   let _ = std::panic::catch_unwind(|| {
      if phase != crate::modal::PHASE_BUBBLE
         || event.is_null()
         // SAFETY: GPUI passes the live `MouseDownEvent`.
         || unsafe { event.cast::<u8>().add(BUTTON).read() } != LEFT
         || !crate::modal::hovered(hitbox, window)
      {
         return;
      }
      let lens = *LENS.lock().unwrap_or_else(PoisonError::into_inner);
      if let (Some((id, lens)), Some(at)) = (lens, press_position(event)) {
         HOLD.set(Some(Hold {
            id,
            lens,
            at,
            picture: None,
         }));
         redraw::invalidate_or_fallback(&[Target::Lens]);
      }
   });
}

/// What the dispatcher does with `event` while the lens is held: moves move
/// it, the wheel sizes it and a release takes it away.
///
/// # Safety
/// `event` is null or the live `PlatformInput` the dispatcher was handed.
pub unsafe fn input(event: *mut u8) -> Input {
   let Some(found) = LOCATED.get() else {
      return Input::Pass;
   };
   let held = HOLD.try_with(|hold| Some(hold.try_borrow().ok()?.as_ref()?.id));
   let Ok(Some(held)) = held else {
      return Input::Pass;
   };
   if event.is_null() {
      return Input::Pass;
   }
   let shown = *LENS.lock().unwrap_or_else(PoisonError::into_inner);
   if shown.map(|(id, _)| id) != Some(held) {
      // Its plugin took it back while the button was down.
      HOLD.take();
      redraw::invalidate_or_fallback(&[Target::Lens]);
      return Input::Pass;
   }
   let at = &found.input;
   // SAFETY: the locator read these fields of this enum off the dispatcher,
   // each read only for the event it is of.
   let point = |offset: usize| unsafe { event.add(offset).cast::<[f32; 2]>().read_unaligned() };
   // SAFETY: every event starts with its tag.
   let tag = unsafe { event.cast::<u32>().read_unaligned() };
   if tag == at.moved.tag {
      // SAFETY: as above, the move's button.
      if unsafe { event.add(at.pressed_button).read() } == LEFT {
         let to = point(at.moved.position).into();
         change(|hold| hold.at = to);
      } else {
         // The release went to another window.
         let_go();
      }
   } else if tag == at.wheel.tag {
      let [x, y] = point(at.delta + 4);
      // SAFETY: as above, the wheel's unit and its shift key.
      let (unit, shift) = unsafe {
         (
            event.add(at.delta).cast::<u32>().read_unaligned(),
            event.add(at.wheel.modifiers + 2).read() != 0,
         )
      };
      // With Shift held GPUI reports the distance as `x`.
      let up = f64::from(x + y) * if unit == 1 { NOTCH / LINES } else { 1.0 };
      if up.is_finite() {
         change(|hold| turn(&mut hold.lens, -up, shift));
      }
      return Input::Drop;
   } else if tag == at.up.tag
      // SAFETY: as above, the release's button, laid out as a press's.
      && unsafe { event.add(at.up.position + BUTTON).read() } == LEFT
      && let_go()
   {
      let was = point(at.up.position);
      // SAFETY: as above, the position of the event the dispatcher owns.
      unsafe {
         event
            .add(at.up.position)
            .cast::<[f32; 2]>()
            .write_unaligned([-1.0e6; 2]);
      }
      return Input::PutBack(was);
   }
   Input::Pass
}

/// Returns the window's pointer to `at`, where [`input`] took it from.
///
/// # Safety
/// `window` is the live window the dispatcher was handed.
pub unsafe fn put_back(window: *mut c_void, at: [f32; 2]) {
   if let Some(found) = LOCATED.get() {
      // SAFETY: the window's pointer position, where the dispatcher itself
      // writes each event's.
      unsafe {
         window
            .cast::<[f32; 2]>()
            .byte_add(found.input.pointer)
            .write_unaligned(at);
      }
   }
}

fn change(work: impl FnOnce(&mut Hold)) {
   HOLD.with_borrow_mut(|hold| hold.as_mut().map(work));
   redraw::invalidate_or_fallback(&[Target::Lens]);
}

/// The wheel turned by `delta`, a browser's `deltaY`.
fn turn(lens: &mut ImageLens, delta: f64, shift: bool) {
   let by = delta
      * if lens.inverted {
         -lens.speed
      } else {
         lens.speed
      };
   if shift {
      lens.size = (lens.size + by).clamp(50.0, 1000.0);
   } else {
      lens.zoom = (lens.zoom + by / NOTCH).clamp(1.0, 50.0);
   }
}

/// Takes the lens away. Whether there was one, whose release is no click.
fn let_go() -> bool {
   let Some(hold) = HOLD.take() else {
      return false;
   };
   redraw::invalidate_or_fallback(&[Target::Lens]);
   phoenix_runtime::wasm_lens_changed(hold.id, hold.lens.zoom, hold.lens.size);
   true
}

/// Keeps the viewer's call that paints its picture, and paints it magnified
/// in place of the lens's background. Whether `call` is done.
///
/// # Safety
/// `call` is Discord's, of the paint function `kind`, whose hook is in.
pub(super) unsafe fn paint(kind: usize, call: &Call) -> bool {
   if !matches!(kind, IMAGE | QUAD) || !LAID.get() {
      return false;
   }
   let (Some(found), Some(located)) = (FOUND.get(), LOCATED.get()) else {
      return false;
   };
   // SAFETY: the window being painted.
   let Some(stack) = (unsafe { found.stack(call.x[0]) }) else {
      return false;
   };
   let picture = &located.picture;
   let corners = found.paints.subject[IMAGE];
   if kind == IMAGE {
      if stack.names(0).any(|name| name == MEDIA) {
         let [shown, all] = picture.bounds.map(|index| {
            // SAFETY: the locator checked that these are read as `Bounds`.
            unsafe { (call.x[index] as *const [f32; 4]).read_unaligned() }
         });
         // SAFETY: the picture's live `Arc`, whose strong count comes first.
         // `again` hands this count to the function that gives it back.
         unsafe {
            AtomicUsize::from_ptr(call.x[picture.image] as *mut usize)
               .fetch_add(1, Ordering::Relaxed);
         }
         if let Some(before) = TAKEN.replace(Some(Taken { call: *call, all })) {
            // SAFETY: the window being painted.
            unsafe { again(&before, [0.0; 4], [0.0; 4], picture, corners, call.x[0]) };
         }
         HOLD.with_borrow_mut(|hold| {
            if let Some(hold) = hold {
               hold.picture = Some(meet(shown, all));
            }
         });
      }
      return false;
   }
   let own = stack.len().checked_sub(1).and_then(|last| stack.name(last));
   if own != Some(GLASS.as_bytes()) {
      return false;
   }
   LAID.set(false);
   let held = HOLD.with_borrow(|hold| hold.as_ref().map(|hold| (hold.at, hold.lens)));
   if let (Some(taken), Some((at, lens))) = (TAKEN.take(), held) {
      #[expect(clippy::cast_possible_truncation, reason = "a factor for pixels")]
      let all = magnified(taken.all, at, lens.zoom as f32);
      let square = [if lens.nearest { NEAREST } else { 0.0 }; 4];
      #[cfg(windows)]
      super::sharp::painted(lens.nearest);
      // SAFETY: the window being painted.
      unsafe { again(&taken, all, square, picture, corners, call.x[0]) };
   }
   true
}

/// Paints the picture of `taken` again at `bounds`, its corners `square`. With
/// empty ones it only gives its count back. The lens's box cuts it: GPUI would
/// cut the bounds it is told to show at whole pixels of the picture, which the
/// zoom makes large.
///
/// # Safety
/// `taken` holds a count of its picture, and `window` is being painted.
unsafe fn again(
   taken: &Taken,
   bounds: [f32; 4],
   square: [f32; 4],
   picture: &Picture,
   corners: usize,
   window: usize,
) {
   let mut call = taken.call;
   call.x[0] = window;
   for index in picture.bounds {
      call.x[index] = (&raw const bounds).expose_provenance();
   }
   call.x[corners] = (&raw const square).expose_provenance();
   // SAFETY: the viewer's own arguments but for the rectangles and corners,
   // which outlive the call, and the count `taken` holds.
   unsafe { HOOKS[IMAGE].pass(&call) };
}

/// `picture` drawn `zoom` times as large, with the point at `at` in place.
fn magnified([left, top, width, height]: [f32; 4], at: (f32, f32), zoom: f32) -> [f32; 4] {
   [
      (left - at.0).mul_add(zoom, at.0),
      (top - at.1).mul_add(zoom, at.1),
      width * zoom,
      height * zoom,
   ]
}

fn meet(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
   let [left, top] = [a[0].max(b[0]), a[1].max(b[1])];
   [
      left,
      top,
      (a[0] + a[2]).min(b[0] + b[2]) - left,
      (a[1] + a[3]).min(b[1] + b[3]) - top,
   ]
}

#[cfg(test)]
mod tests {
   use super::*;

   const START: ImageLens = ImageLens {
      zoom:     2.0,
      size:     100.0,
      speed:    0.5,
      inverted: true,
      square:   false,
      nearest:  false,
   };

   #[test]
   fn the_point_under_the_pointer_stays() {
      let [left, top, width, height] = magnified([100.0, 50.0, 400.0, 200.0], (200.0, 100.0), 4.0);
      assert_eq!([left, top, width, height], [-200.0, -100.0, 1600.0, 800.0]);
      // A quarter in both ways, before and after.
      assert_eq!([(200.0 - left) / width, (100.0 - top) / height], [
         0.25, 0.25
      ]);
   }

   #[test]
   fn the_wheel_changes_zoom_or_size() {
      let mut lens = START;
      turn(&mut lens, -NOTCH, false);
      turn(&mut lens, -NOTCH, true);
      assert_eq!([lens.zoom, lens.size], [2.5, 150.0]);
      for _ in 0..20 {
         turn(&mut lens, NOTCH, false);
         turn(&mut lens, NOTCH, true);
      }
      assert_eq!([lens.zoom, lens.size], [1.0, 50.0]);
      turn(&mut lens, -1000.0 * NOTCH, false);
      turn(&mut lens, -1000.0 * NOTCH, true);
      assert_eq!([lens.zoom, lens.size], [50.0, 1000.0]);
      let mut lens = ImageLens {
         inverted: false,
         ..START
      };
      turn(&mut lens, NOTCH, false);
      assert_eq!([lens.zoom, lens.size], [2.5, 100.0]);
   }
}
