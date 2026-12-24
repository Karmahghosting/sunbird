//! Draws one picture without smoothing, for a lens that asks for it.
//!
//! GPUI draws a run of pictures at once, all through one sampler. The picture
//! is painted with corners no other has ([`MARK`]), so the run it is in is
//! drawn in parts, with the renderer's sampler swapped around that picture.

use std::{
   cell::Cell,
   ffi::c_void,
   sync::OnceLock,
};

use phoenix_hook::image::Image;
use phoenix_sigs::locate::picture_draw::PictureDraw;

/// A corner radius too small to see, which survives any scale factor within
/// [`MARKED`].
pub const MARK: f32 = 1.0e-20;
const MARKED: std::ops::Range<f32> = 1.0e-21..1.0e-18;

/// `D3D11_FILTER_MIN_MAG_MIP_POINT`.
const POINT: u32 = 0;

/// `(&mut renderer, texture index, texture kind, start, len)`, null when it
/// drew.
type DrawFn = unsafe extern "C" fn(usize, u32, u32, usize, usize) -> usize;

static HOOKED: OnceLock<(DrawFn, PictureDraw)> = OnceLock::new();

thread_local! {
   /// The scene being drawn, 0 for none.
   static SCENE: Cell<usize> = const { Cell::new(0) };
   /// Whether the frame painted a marked picture.
   static PAINTED: Cell<bool> = const { Cell::new(false) };
   /// The renderer's sampler and its unsmoothed copy.
   static SAMPLERS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = match crate::located::PICTURE_DRAW.get(ix) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("sharp pictures: {err}");
         return;
      },
   };
   // SAFETY: runs before Discord's threads; the detour has the draw's ABI and
   // forwards its arguments.
   let draw = unsafe {
      crate::hook::<DrawFn>(
         image,
         found.draw,
         draw_detour as *const () as usize,
         "sharp pictures: hook failed",
      )
   };
   if let Some(draw) = draw {
      let _ = HOOKED.set((draw, found));
   }
}

pub fn ready() -> bool {
   HOOKED.get().is_some() && crate::gpui_theme::draw_hooked()
}

/// Whether the frame being painted has a marked picture.
pub fn painted(on: bool) {
   PAINTED.set(on);
}

/// Notes the scene being drawn until dropped.
pub struct Drawn(usize);

impl Drawn {
   pub fn enter(scene: usize) -> Self {
      Self(SCENE.replace(scene))
   }
}

impl Drop for Drawn {
   fn drop(&mut self) {
      SCENE.set(self.0);
   }
}

unsafe extern "C" fn draw_detour(
   renderer: usize,
   texture: u32,
   kind: u32,
   start: usize,
   len: usize,
) -> usize {
   let (draw, found) = HOOKED.wait();
   // SAFETY: forwards the draw's own renderer and texture, with runs inside
   // its own.
   let pass = |start, len| unsafe { draw(renderer, texture, kind, start, len) };
   let marked = PAINTED
      .get()
      .then(|| {
         // SAFETY: the scene this thread is drawing.
         unsafe { marked(SCENE.get(), found.pictures, start, len) }
      })
      .flatten();
   let Some(at) = marked else {
      return pass(start, len);
   };
   let slot = (renderer + found.sampler) as *mut usize;
   // SAFETY: the live renderer's sampler, at the offset the draw itself reads.
   let Some(sharp) = (unsafe { sharp(slot.read()) }) else {
      return pass(start, len);
   };
   let mut result = if at > start {
      pass(start, at - start)
   } else {
      0
   };
   if result == 0 {
      // SAFETY: as above. The draw only lends the sampler to Direct3D, and the
      // renderer's own is back before anything else reads the slot.
      unsafe {
         let smooth = slot.replace(sharp);
         result = pass(at, 1);
         slot.write(smooth);
      }
   }
   let rest = start + len - at - 1;
   if result == 0 && rest > 0 {
      result = pass(at + 1, rest);
   }
   result
}

/// The marked picture among the `len` of the scene from `start`.
///
/// # Safety
/// `scene` is 0 or the live scene being drawn, with its pictures' `Vec` at
/// `pictures`.
unsafe fn marked(scene: usize, pictures: usize, start: usize, len: usize) -> Option<usize> {
   /// `PolychromeSprite`, verified by `picture_draw`, whose corner radii are
   /// four floats at `CORNERS`.
   const WORDS: usize = 96 / 4;
   const CORNERS: usize = 80 / 4;
   if scene == 0 {
      return None;
   }
   // SAFETY: the caller's `Vec`: its `cap`, `ptr` and `len`.
   let [_, list, count] = unsafe { ((scene + pictures) as *const [usize; 3]).read() };
   if start.checked_add(len)? > count {
      return None;
   }
   // SAFETY: the list holds `count` pictures of this size.
   let run = unsafe { std::slice::from_raw_parts((list as *const [f32; WORDS]).add(start), len) };
   let at = run.iter().rposition(|picture| {
      picture[CORNERS..CORNERS + 4]
         .iter()
         .all(|corner| MARKED.contains(corner))
   })?;
   Some(start + at)
}

/// `smooth` without its smoothing, made once per sampler.
///
/// # Safety
/// `smooth` is 0 or a live `ID3D11SamplerState`.
unsafe fn sharp(smooth: usize) -> Option<usize> {
   /// `D3D11_SAMPLER_DESC`, whose filter comes first.
   type Desc = [u32; 13];
   /// Places in the vtables of `IUnknown`, `ID3D11DeviceChild`,
   /// `ID3D11SamplerState` and `ID3D11Device`.
   const RELEASE: usize = 2;
   const GET_DEVICE: usize = 3;
   const GET_DESC: usize = 7;
   const CREATE_SAMPLER: usize = 23;
   type Out<T> = unsafe extern "system" fn(*mut c_void, *mut T);
   type Create = unsafe extern "system" fn(*mut c_void, *const Desc, *mut *mut c_void) -> i32;
   type Release = unsafe extern "system" fn(*mut c_void) -> u32;

   let (from, made) = SAMPLERS.get();
   if smooth == 0 || from == smooth {
      return (smooth != 0 && made != 0).then_some(made);
   }
   let object = smooth as *mut c_void;
   let mut device = std::ptr::null_mut::<c_void>();
   let mut desc = Desc::default();
   let mut sampler = std::ptr::null_mut::<c_void>();
   // SAFETY: the caller's live sampler and the device it gives out, called at
   // the places Direct3D 11's frozen interfaces have these methods.
   unsafe {
      let method = |object: *mut c_void, at: usize| (*object.cast::<*const usize>()).add(at).read();
      std::mem::transmute::<usize, Out<*mut c_void>>(method(object, GET_DEVICE))(
         object,
         &raw mut device,
      );
      if device.is_null() {
         return None;
      }
      std::mem::transmute::<usize, Out<Desc>>(method(object, GET_DESC))(object, &raw mut desc);
      desc[0] = POINT;
      let failed = std::mem::transmute::<usize, Create>(method(device, CREATE_SAMPLER))(
         device,
         &raw const desc,
         &raw mut sampler,
      );
      let release = |object| {
         std::mem::transmute::<usize, Release>(method(object, RELEASE))(object);
      };
      release(device);
      if made != 0 {
         release(made as *mut c_void);
      }
      if failed < 0 {
         log::warn!("sharp pictures: no sampler: {failed:#x}");
      }
   }
   SAMPLERS.set((smooth, sampler.expose_provenance()));
   (!sampler.is_null()).then(|| sampler.expose_provenance())
}
