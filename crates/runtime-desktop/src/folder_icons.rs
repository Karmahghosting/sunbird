//! Pictures in place of a collapsed server folder's icons. The detour has
//! Discord draw the tile with no servers, which also drops the voice badge,
//! and pushes one image layer onto its mask where the grid hands it to the
//! mention badge, or to the plain wrap while the folder slides open or
//! closed, the picture sliding as the servers would. Until a link loads, the
//! layer keeps the image it drew last, or the first server's icon.
//!
//! While `plain-folder-icons` is held, a folder with no picture shows the
//! glyph Discord draws for an open folder, in the folder's colour, laid over
//! the folder drawn with no servers, which keeps its background and mention
//! badge but drops the voice badge. Where the plain wrap was not found, it
//! shows the open folder's tile alone, without either badge.

use std::{
   cell::Cell,
   ffi::c_void,
   panic::{
      self,
      AssertUnwindSafe,
   },
   sync::{
      Arc,
      OnceLock,
      PoisonError,
      RwLock,
      atomic::{
         AtomicBool,
         Ordering,
      },
   },
   thread::LocalKey,
};

use phoenix_hook::image::Image;
use phoenix_sigs::{
   index::Isa,
   locate::folder_icon::{
      FIELDS,
      FOLDER,
      FolderId,
      ID_BYTES,
      IdLayout,
      LAYER_BYTES,
      MASK_SIZES,
      OpenTile,
      SOURCE_BYTES,
   },
};

use crate::{
   gpui::{
      self,
      RawAnyElement,
   },
   server_list,
};

/// The tile's mask rounds the picture.
const TILE: u16 = 48;
const POSITION_ABSOLUTE: u8 = 1;

// Each is over 16 bytes, so every C ABI returns it through a hidden slot as
// Discord does. Linux x86-64 keeps a mask 8 past a 16-byte boundary, so none
// is aligned past 8.
#[repr(C, align(8))]
struct Mask<const N: usize>([u8; N]);

#[repr(C, align(8))]
struct Source([u8; SOURCE_BYTES]);

#[repr(C, align(8))]
struct Layer {
   source: Source,
   fields: [u8; LAYER_BYTES - SOURCE_BYTES],
}

#[repr(C, align(8))]
struct Id([u8; ID_BYTES]);

// `FolderGrid::check` accepts a grid only for buffers of these sizes.
const _: () = assert!(
   size_of::<Mask<{ MASK_SIZES[0] }>>() == MASK_SIZES[0]
      && size_of::<Mask<{ MASK_SIZES[1] }>>() == MASK_SIZES[1]
      && size_of::<Source>() == SOURCE_BYTES
      && size_of::<Layer>() == LAYER_BYTES
      && size_of::<Id>() == ID_BYTES
);

/// Win64 passes the slide in the stack slot after the badge, so it sits
/// there. Hooked plainly, since `crate::hook_sret` would take `cx` in `x7`.
type GridFn = unsafe extern "C" fn(
   *const u8,
   *const u8,
   *const usize,
   usize,
   *const u8,
   f32,
   usize,
   usize,
   *mut c_void,
) -> RawAnyElement;
/// [`GridFn`] where the grid takes the badge's element id as a `&str` before
/// `cx`.
type NamedGridFn = unsafe extern "C" fn(
   *const u8,
   *const u8,
   *const usize,
   usize,
   *const u8,
   f32,
   usize,
   usize,
   *const u8,
   usize,
   *mut c_void,
) -> RawAnyElement;
/// `fn(out, badge, mask, cx) -> out`, with the return slot first as
/// `crate::hook_sret` hooks it.
type BadgedFn<const N: usize> =
   unsafe extern "C" fn(*mut u8, *const u8, *mut Mask<N>, *mut c_void) -> *mut u8;
/// `fn(out, mask, caller) -> out` the same way. The detour forwards the next
/// argument register too, and the locator checked the wrap reads no stack
/// argument.
type WrapFn<const N: usize> = unsafe extern "C" fn(*mut u8, *mut Mask<N>, usize, usize) -> *mut u8;
type LayerFn<const N: usize> = unsafe extern "C" fn(*mut Mask<N>, *mut Layer) -> Mask<N>;
/// [`OpenTile::tile`], taking the folder's context and `&cx`. It fills the
/// slot the folder hands the grid with the same element.
type TileFn = unsafe extern "C" fn(*const u8, *const *mut c_void) -> RawAnyElement;
type SourceFn = unsafe extern "C" fn(*const u8, usize) -> Source;
type FolderIdFn = unsafe extern "C" fn(*const u8, usize, u64) -> Id;

/// Picture id, folder `ElementId` key and URL, oldest first. A folder shows
/// its latest.
static ICONS: RwLock<Vec<(u64, u64, Arc<str>)>> = RwLock::new(Vec::new());
/// Read before every grid draws.
static ANY: AtomicBool = AtomicBool::new(false);
/// Whether `plain-folder-icons` is held.
static PLAIN: AtomicBool = AtomicBool::new(false);
static HOOKED: OnceLock<Hooked> = OnceLock::new();
/// The badge wrap's trampoline, a [`BadgedFn`] for the hooked mask size.
static BADGED: OnceLock<usize> = OnceLock::new();
/// The plain wrap's trampoline, a [`WrapFn`] for the hooked mask size.
static WRAPPED: OnceLock<usize> = OnceLock::new();

thread_local! {
   /// The picture for the grid running on this thread, which its call of the
   /// badge wrap, or of the plain wrap while it slides, takes.
   static PENDING: Cell<Option<(Arc<str>, Layer)>> = const { Cell::new(None) };
   /// Where the open folder's tile drawn on this thread keeps its hover
   /// state, which its call of the plain wrap clears.
   static HOVER: Cell<Option<usize>> = const { Cell::new(None) };
}

/// `original` is a [`GridFn`] (or [`NamedGridFn`] for [`grid_named`]), and
/// `layer` a [`LayerFn`] for the mask size whose badge wrap is hooked.
struct Hooked {
   original:  usize,
   layer:     usize,
   source:    SourceFn,
   /// `None` where the folder builds its id in place, keyed by the folder id.
   folder_id: Option<FolderIdFn>,
   id:        IdLayout,
   image:     u16,
   /// Where the layer's fields start past its source.
   gap:       usize,
   /// `None` where the open folder's tile was not found.
   open:      Option<OpenTile>,
   /// Whether the plain wrap is hooked.
   wraps:     bool,
   /// The tile's hover state in its mask, where the plain wrap is hooked.
   hover:     Option<usize>,
}

/// Runs before `server_list` hooks the entry the locator reads.
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = crate::located::FOLDER_GRID.get(ix).and_then(|found| {
      let id = found.check(Isa::HOST, || Ok(crate::located::SCALE_FADE.get(ix)?.layout))?;
      Ok((found, id))
   });
   let (found, id) = match found {
      Ok(found) => found,
      Err(err) => {
         log::warn!("folder icons: {err}, no folder pictures");
         return;
      },
   };
   let (badged, wrapped) = match MASK_SIZES.iter().position(|&size| size == found.mask_size) {
      Some(0) => {
         (
            badged::<{ MASK_SIZES[0] }> as *const () as usize,
            wrapped::<{ MASK_SIZES[0] }> as *const () as usize,
         )
      },
      Some(1) => {
         (
            badged::<{ MASK_SIZES[1] }> as *const () as usize,
            wrapped::<{ MASK_SIZES[1] }> as *const () as usize,
         )
      },
      _ => {
         log::warn!(
            "folder icons: no buffer for a {:#x} byte mask",
            found.mask_size
         );
         return;
      },
   };
   // SAFETY: the locator found these with these signatures on this build,
   // and `check` matched the sizes they return by value.
   let (source, folder_id) = unsafe {
      (
         std::mem::transmute::<usize, SourceFn>(found.source),
         match found.folder_id {
            FolderId::Ctor(ctor) => Some(std::mem::transmute::<usize, FolderIdFn>(ctor)),
            FolderId::Inline => None,
         },
      )
   };
   let open = crate::located::FOLDER_OPEN
      .get(ix)
      .inspect_err(|err| log::warn!("folder icons: {err}, no plain folders"))
      .ok();
   // SAFETY: runs before Discord's threads, and `badged` takes the badge
   // wrap's arguments with the return slot first. With the grid unhooked it
   // only forwards them.
   let Some(trampoline) =
      (unsafe { crate::hook_sret::<usize>(image, found.badged, badged, "folder badges") })
   else {
      return;
   };
   let _ = BADGED.set(trampoline);
   let wraps = found.wrap.map_or_else(
      || {
         log::warn!("folder icons: no plain wrap, plain folders without their badge");
         false
      },
      |wrap| {
         // SAFETY: as above for the plain wrap, which `wrapped` takes the
         // same way, forwarding them untouched until the grid is hooked.
         unsafe { crate::hook_sret::<usize>(image, wrap, wrapped, "folder masks") }
            .is_some_and(|trampoline| WRAPPED.set(trampoline).is_ok())
      },
   );
   let hover = wraps
      .then(|| {
         crate::located::FOLDER_HOVER
            .get(ix)
            .inspect_err(|err| log::warn!("folder icons: {err}, plain folders light on hover"))
            .ok()
      })
      .flatten()
      .filter(|&at| at < found.mask_size);
   let detour = if found.takes_name {
      grid_named as *const () as usize
   } else {
      grid as *const () as usize
   };
   // SAFETY: as above, and `grid` has the grid's native ABI.
   let Some(original) =
      (unsafe { crate::hook::<usize>(image, found.grid, detour, "folder icons") })
   else {
      return;
   };
   let _ = HOOKED.set(Hooked {
      original,
      layer: found.layer,
      source,
      folder_id,
      id,
      image: found.layout.image,
      gap: found.layout.fields - SOURCE_BYTES,
      open,
      wraps,
      hover,
   });
   log::info!(
      "folder icons: hooked the folder grid @ {:#x} and its badges @ {:#x}",
      found.grid,
      found.badged
   );
}

/// False when the grid is not hooked.
pub fn set(id: u64, folder: u64, url: &str) -> bool {
   let Some(key) = HOOKED.get().and_then(|hooked| hooked.key(folder)) else {
      return false;
   };
   let mut icons = ICONS.write().unwrap_or_else(PoisonError::into_inner);
   icons.retain(|&(held, ..)| held != id);
   icons.push((id, key, url.into()));
   ANY.store(true, Ordering::Release);
   drop(icons);
   server_list::invalidate();
   true
}

/// Whether [`show_plain`] has a tile to show.
pub fn plain_ready() -> bool {
   HOOKED.get().is_some_and(|hooked| hooked.open.is_some())
}

pub fn show_plain(on: bool) {
   if PLAIN.swap(on, Ordering::AcqRel) != on {
      server_list::invalidate();
   }
}

pub fn remove(id: u64) {
   let mut icons = ICONS.write().unwrap_or_else(PoisonError::into_inner);
   let before = icons.len();
   icons.retain(|&(held, ..)| held != id);
   if icons.len() != before {
      ANY.store(!icons.is_empty(), Ordering::Release);
      drop(icons);
      server_list::invalidate();
   }
}

impl Hooked {
   /// The key in folder `folder`'s `ElementId`.
   fn key(&self, folder: u64) -> Option<u64> {
      let Some(folder_id) = self.folder_id else {
         return Some(folder);
      };
      // SAFETY: `folder_id` builds an `ElementId` named by `FOLDER`, a static,
      // into a slot larger than any `ElementId`.
      let id = unsafe { folder_id(FOLDER.as_ptr(), FOLDER.len(), folder) };
      let at = &self.id;
      if *id.0.get(at.tag_at)? != at.tag {
         return None;
      }
      let key = id.0.get(at.key_at..at.key_at + 8)?;
      Some(u64::from_ne_bytes(key.try_into().ok()?))
   }

   fn picked(&self, id: *const u8) -> Option<(Arc<str>, Layer)> {
      let at = &self.id;
      // SAFETY: Discord hands the folder's live `ElementId`, inside which the
      // located tag and key sit.
      if unsafe { id.add(at.tag_at).read() } != at.tag {
         return None;
      }
      // SAFETY: as above, the tag naming the variant with the key.
      let key = unsafe { id.add(at.key_at).cast::<u64>().read_unaligned() };
      let url = ICONS
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .iter()
         .rev()
         .find(|&&(_, held, _)| held == key)
         .map(|(.., url)| Arc::clone(url))?;
      Some((url, layer(self.image, self.gap, 0)))
   }

   /// The open folder's tile and the context the folder built for it, while
   /// `plain-folder-icons` is held.
   fn plain(&self, id: *const u8) -> Option<(TileFn, *const u8)> {
      let open = self
         .open
         .filter(|_| PLAIN.load(Ordering::Acquire) && !id.is_null())?;
      let ctx = id.wrapping_offset(open.ctx);
      // SAFETY: only the folder calls the grid, with `id` in its frame, which
      // also holds the context `open.ctx` past it, filled before either call.
      // Its first word pointing back at `id` confirms the frame.
      let first = unsafe { ctx.cast::<[u8; size_of::<usize>()]>().read() };
      if usize::from_ne_bytes(first) != id.addr() {
         return None;
      }
      // SAFETY: the locator found the tile, taking this context, on this
      // build.
      let tile = unsafe { std::mem::transmute::<usize, TileFn>(open.tile) };
      Some((tile, ctx))
   }
}

/// Discord leaves the `gap` bytes before the fields zero. `y` moves the
/// picture down as a sliding folder moves its servers.
fn layer(image: u16, gap: usize, y: u16) -> Layer {
   let mut layer = Layer {
      source: Source([0; SOURCE_BYTES]),
      fields: [0; LAYER_BYTES - SOURCE_BYTES],
   };
   // Kind, four corner radii, x and y, width and height.
   let fields: [u16; FIELDS] = [image, 0, 0, 0, 0, 0, y, TILE, TILE];
   let after = layer.fields.get_mut(gap..).unwrap_or_default();
   for (into, field) in after.as_chunks_mut().0.iter_mut().zip(fields) {
      *into = field.to_ne_bytes();
   }
   layer
}

/// Calls Discord's grid once either way, since nothing located could drop a
/// second mask.
unsafe extern "C" fn grid(
   id: *const u8,
   color: *const u8,
   guilds: *const usize,
   count: usize,
   badge: *const u8,
   slide: f32,
   a5: usize,
   a6: usize,
   cx: *mut c_void,
) -> RawAnyElement {
   // The jump is written just before `HOOKED` is set, all before Discord
   // runs.
   let hooked = HOOKED.wait();
   // SAFETY: `install` hooked this detour for a grid without the name.
   let original = unsafe { std::mem::transmute::<usize, GridFn>(hooked.original) };
   draw(hooked, id, slide, count, cx, |count| {
      // SAFETY: the trampoline runs the grid with Discord's own arguments,
      // the server count aside.
      unsafe { original(id, color, guilds, count, badge, slide, a5, a6, cx) }
   })
}

/// [`grid`] for grids taking the badge's element id.
unsafe extern "C" fn grid_named(
   id: *const u8,
   color: *const u8,
   guilds: *const usize,
   count: usize,
   badge: *const u8,
   slide: f32,
   a5: usize,
   a6: usize,
   name: *const u8,
   name_len: usize,
   cx: *mut c_void,
) -> RawAnyElement {
   let hooked = HOOKED.wait();
   // SAFETY: `install` hooked this detour for a grid taking the name.
   let original = unsafe { std::mem::transmute::<usize, NamedGridFn>(hooked.original) };
   draw(hooked, id, slide, count, cx, |count| {
      // SAFETY: as in `grid`.
      unsafe {
         original(
            id, color, guilds, count, badge, slide, a5, a6, name, name_len, cx,
         )
      }
   })
}

/// Draws the folder through `original` with its servers, with none and the
/// picked image left for [`badged`] or [`wrapped`], or with none, under the
/// open folder's glyph while it is closed.
fn draw(
   hooked: &Hooked,
   id: *const u8,
   slide: f32,
   count: usize,
   cx: *mut c_void,
   original: impl Fn(usize) -> RawAnyElement,
) -> RawAnyElement {
   let picked = if ANY.load(Ordering::Acquire) && !id.is_null() {
      panic::catch_unwind(AssertUnwindSafe(|| hooked.picked(id)))
         .ok()
         .flatten()
   } else {
      None
   };
   match picked {
      // A closed folder's grid hands its mask to the badge wrap, and a
      // sliding one to the plain wrap.
      Some(picked) if slide <= 0.0 => {
         let _pending = Lend::set(&PENDING, Some(picked));
         original(0)
      },
      Some((url, _)) if hooked.wraps => {
         let y = (0..=TILE)
            .rev()
            .find(|&y| f32::from(y) <= slide)
            .unwrap_or(0);
         let _pending = Lend::set(&PENDING, Some((url, layer(hooked.image, hooked.gap, y))));
         original(0)
      },
      Some(_) => original(count),
      None => {
         match hooked.plain(id) {
            // A sliding folder draws its open tile above the grid itself, so
            // the grid only slides its background away.
            Some(_) if slide > 0.0 && hooked.wraps => original(0),
            Some((tile, ctx)) => {
               let glyph = || {
                  let _hover = Lend::set(&HOVER, hooked.hover);
                  // SAFETY: `ctx` is the folder's live context for its tile
                  // and `cx` the app the grid was handed.
                  unsafe { tile(ctx, &raw const cx) }
               };
               // Without the plain wrap the glyph would light on hover over
               // the closed background, so it stands alone as when open.
               Layers::new()
                  .filter(|_| hooked.wraps)
                  .map_or_else(glyph, |layers| {
                     layers.stack(original(0), glyph(), || original(count))
                  })
            },
            None => original(count),
         }
      },
   }
}

/// A `Div` holding the folder's tile with a second one laid over it, built
/// before either element is drawn so neither is left without a parent.
struct Layers {
   base: gpui::RawDiv,
   over: gpui::RawDiv,
}

impl Layers {
   fn new() -> Option<Self> {
      if !gpui::supports_push_any() {
         return None;
      }
      Some(Self {
         base: gpui::raw_div()?,
         over: gpui::raw_div()?,
      })
   }

   /// `top` over `under`, where it covers the same box. `under` goes first so
   /// its opaque background paints below the glyph. `fallback` draws the
   /// folder again only if the `Div` cannot be turned into an element, which
   /// the primitives `new` checked rule out.
   fn stack(
      self,
      mut under: RawAnyElement,
      mut top: RawAnyElement,
      fallback: impl FnOnce() -> RawAnyElement,
   ) -> RawAnyElement {
      let Self { mut base, mut over } = self;
      gpui::style_div(&mut over, |s| {
         s.set(s.at.position, POSITION_ABSOLUTE);
         s.lengths(&s.at.inset, gpui::gpui_px(0.0));
      });
      // `new` checked the push the `Div`s need.
      let _ = gpui::push_any(&mut over, &mut top);
      let _ = gpui::push_any(&mut base, &mut under);
      gpui::div_any(gpui::push_div(base, over)).unwrap_or_else(fallback)
   }
}

/// Sets a thread-local for one call and clears it when the call returns,
/// whether or not the call took it.
struct Lend<T: 'static>(&'static LocalKey<Cell<Option<T>>>);

impl<T> Lend<T> {
   fn set(key: &'static LocalKey<Cell<Option<T>>>, value: Option<T>) -> Self {
      let _ = key.try_with(|cell| cell.set(value));
      Self(key)
   }
}

impl<T> Drop for Lend<T> {
   fn drop(&mut self) {
      let _ = self.0.try_with(Cell::take);
   }
}

/// Pushes the picture [`draw`] left onto the finished mask the grid hands
/// over, before Discord adds the badges and wraps it.
unsafe extern "C" fn badged<const N: usize>(
   out: *mut u8,
   badge: *const u8,
   mask: *mut Mask<N>,
   cx: *mut c_void,
) -> *mut u8 {
   // The jump is written just before `BADGED` is set, all before Discord
   // runs.
   // SAFETY: `install` hooked this instantiation for the located mask size.
   let original = unsafe { std::mem::transmute::<usize, BadgedFn<N>>(*BADGED.wait()) };
   let picked = PENDING.try_with(Cell::take).ok().flatten();
   let (Some(picked), Some(hooked)) = (picked, HOOKED.get()) else {
      // SAFETY: the trampoline runs the wrap with Discord's own arguments.
      return unsafe { original(out, badge, mask, cx) };
   };
   // SAFETY: the caller's mask, which the wrap owns.
   let mut pushed = unsafe { push(hooked, mask, picked) };
   // SAFETY: the wrap takes `pushed` as it would have the mask.
   unsafe { original(out, badge, &raw mut pushed, cx) }
}

/// Pushes the picture [`draw`] left onto a sliding folder's mask, or clears
/// the open folder tile's hover state, before Discord wraps the mask.
unsafe extern "C" fn wrapped<const N: usize>(
   out: *mut u8,
   mask: *mut Mask<N>,
   caller: usize,
   a3: usize,
) -> *mut u8 {
   // The jump is written just before `WRAPPED` is set, all before Discord
   // runs.
   // SAFETY: `install` hooked this instantiation for the located mask size.
   let original = unsafe { std::mem::transmute::<usize, WrapFn<N>>(*WRAPPED.wait()) };
   if let Some(at) = HOVER
      .try_with(Cell::take)
      .ok()
      .flatten()
      .filter(|&at| at < N)
   {
      // SAFETY: only the tile's own call runs with `HOVER` set, handing its
      // mask of `N` bytes, in which the located byte lies.
      unsafe { mask.cast::<u8>().add(at).write(0) };
   }
   let picked = PENDING.try_with(Cell::take).ok().flatten();
   let (Some(picked), Some(hooked)) = (picked, HOOKED.get()) else {
      // SAFETY: the trampoline runs the wrap with Discord's own arguments.
      return unsafe { original(out, mask, caller, a3) };
   };
   // SAFETY: the caller's mask, which the wrap owns.
   let mut pushed = unsafe { push(hooked, mask, picked) };
   // SAFETY: the wrap takes `pushed` as it would have the mask.
   unsafe { original(out, &raw mut pushed, caller, a3) }
}

/// `mask` with the picture's layer pushed on top.
///
/// # Safety
///
/// `mask` is the grid's own mask of `N` bytes, the located size, which the
/// push moves out of its buffer.
unsafe fn push<const N: usize>(
   hooked: &Hooked,
   mask: *mut Mask<N>,
   (url, mut layer): (Arc<str>, Layer),
) -> Mask<N> {
   // SAFETY: `install` hooked the instantiation for the located mask size.
   let push = unsafe { std::mem::transmute::<usize, LayerFn<N>>(hooked.layer) };
   // SAFETY: `url` is live UTF-8 for the call, and the source copies it.
   layer.source = unsafe { (hooked.source)(url.as_ptr(), url.len()) };
   // SAFETY: the caller's guarantees. The push moves the mask and `layer` out
   // of their buffers into the mask it returns.
   unsafe { push(mask, &raw mut layer) }
}
