//! The `composer-count` decoration: the message box's character count
//! ([`phoenix_sigs::locate::char_count`]).
//!
//! Hooks the count state Discord draws under the message box. While a plugin
//! decorates the count and the state comes back `None` (tag 2), which it does
//! until the text nears the limit, the sibling that always builds a count
//! fills the same slot for any non-empty text. The call writing that count's
//! digits then writes what the decorators drew for `limit << 32 | length` in
//! place of the characters left, while the text is within the limit; over it
//! Discord's own negative count stays.

use std::{
   cell::RefCell,
   sync::{
      Mutex,
      OnceLock,
      PoisonError,
   },
};

use phoenix_hook::image::Image;
use phoenix_runtime::Decoration;
use phoenix_sigs::locate::char_count;

/// `fn(out, text_ptr, text_len, limit) -> out`, `out` an `Option<CharCount>`
/// whose first word is its tag.
type CountFn = unsafe extern "C" fn(*mut u64, *const u8, usize, usize) -> *mut u64;

/// Rust's ABI: `fn(value, buf, cap) -> &str`, the digits written at the end of
/// `buf`, returned in RAX:RDX.
type DigitsFn = unsafe fn(u64, *mut u8, usize) -> Digits;

#[repr(C)]
#[derive(Clone, Copy)]
struct Digits {
   ptr: *const u8,
   len: usize,
}

/// The tag of `None`.
const NONE: u64 = 2;
/// The tag of `Some`.
const SOME: u64 = 1;

thread_local! {
   /// The characters left in the last count built on this thread, which the
   /// count's element draws next, and the decorators' text for it.
   static LAST: RefCell<Option<(u64, String)>> = const { RefCell::new(None) };
}

struct Drawn {
   generation: u64,
   entry:      Option<(u64, Option<String>)>,
}

/// Invalidation generation and the last id drawn with its text. A plugin that
/// would draw something else for the same id asks for a redraw, which bumps
/// the generation and clears the cached text.
static DRAWN: Mutex<Drawn> = Mutex::new(Drawn {
   generation: 0,
   entry:      None,
});

static DIGITS: OnceLock<DigitsFn> = OnceLock::new();
/// Byte offsets of the characters left, the limit and the length in a count.
static WORDS: OnceLock<[usize; 3]> = OnceLock::new();
static STATE: OnceLock<CountFn> = OnceLock::new();
static ALWAYS: OnceLock<CountFn> = OnceLock::new();

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = match crate::located::get("char_count::char_count", || char_count::char_count(ix)) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("char count: {err}");
         return;
      },
   };
   // SAFETY: `always` is a function in the image with `CountFn`'s ABI.
   let always = unsafe { std::mem::transmute::<usize, CountFn>(found.always) };
   let _ = ALWAYS.set(always);
   let _ = WORDS.set([found.left, found.limit, found.used]);
   let detour = state_detour as *const () as usize;
   // SAFETY: runs before Discord's threads; `detour` matches the state's ABI.
   let Some(orig) =
      (unsafe { crate::hook::<CountFn>(image, found.state, detour, "char count state") })
   else {
      return;
   };
   let _ = STATE.set(orig);
   let detour = digits_detour as *const () as usize;
   for &site in &found.digits {
      // SAFETY: runs before Discord's threads; `detour` takes the formatter's
      // arguments and returns its pair the same way, and every site calls the
      // same formatter.
      if let Some(orig) =
         unsafe { crate::hook_call::<DigitsFn>(image, site, detour, "char count digits") }
      {
         let _ = DIGITS.set(orig);
      }
   }
   log::info!(
      "char count: hooked state @ {:#x}, always @ {:#x}, digits @ {:x?}",
      found.state,
      found.always,
      found.digits
   );
}

/// An incomplete installation must leave the plugin's fallback editor available.
pub fn ready() -> bool {
   STATE.get().is_some() && ALWAYS.get().is_some() && WORDS.get().is_some() && DIGITS.get().is_some()
}

/// Forgets what was drawn, after a decorator came, went or asked to redraw.
pub fn redecorate() {
   let mut drawn = DRAWN.lock().unwrap_or_else(PoisonError::into_inner);
   drawn.generation = drawn.generation.wrapping_add(1);
   drawn.entry = None;
   drop(drawn);
   crate::accessories::invalidate_discord_windows();
}

/// What the decorators draw for `id`, asked once per id. A plugin busy with
/// something else is asked again on the next draw.
fn text_for(id: u64) -> Option<String> {
   let generation = {
      let drawn = DRAWN.lock().unwrap_or_else(PoisonError::into_inner);
      if let Some((at, text)) = drawn.entry.as_ref()
         && *at == id
      {
         return text.clone();
      }
      drawn.generation
   };
   let text = phoenix_runtime::wasm_try_decorate(Decoration::ComposerCount, id)?
      .first()
      .and_then(|rendered| rendered.pieces.first())
      .map(|piece| piece.text.clone());
   let mut drawn = DRAWN.lock().unwrap_or_else(PoisonError::into_inner);
   if drawn.generation == generation {
      drawn.entry = Some((id, text.clone()));
   }
   text
}

unsafe extern "C" fn state_detour(
   out: *mut u64,
   ptr: *const u8,
   len: usize,
   limit: usize,
) -> *mut u64 {
   // SAFETY: forwards to the original state with its arguments.
   let mut ret = unsafe { STATE.wait()(out, ptr, len, limit) };
   if DIGITS.get().is_none() || !phoenix_runtime::wasm_decorates(Decoration::ComposerCount) {
      LAST.set(None);
      return ret;
   }
   // SAFETY: the state wrote its tag at `out`.
   if len > 0
      && unsafe { *out } == NONE
      && let Some(always) = ALWAYS.get()
   {
      // SAFETY: the sibling takes the same arguments and fills the same slot.
      ret = unsafe { always(out, ptr, len, limit) };
   }
   let [left_at, limit_at, used_at] = *WORDS.wait();
   let word = |offset: usize| {
      // SAFETY: `out` is a whole count, its words read only when it is `Some`.
      unsafe { out.cast::<u8>().add(offset).cast::<u64>().read_unaligned() }
   };
   // SAFETY: the state wrote its tag at `out`.
   let last = (unsafe { *out } == SOME)
      .then(|| (word(left_at), word(limit_at), word(used_at)))
      .filter(|&(left, limit, used)| {
         used <= limit && left == limit - used && u32::try_from(limit).is_ok()
      })
      .and_then(|(left, limit, used)| Some((left, text_for(limit << 32 | used)?)));
   LAST.set(last);
   ret
}

unsafe fn digits_detour(value: u64, buf: *mut u8, cap: usize) -> Digits {
   let text = LAST.with_borrow(|last| {
      last
         .as_ref()
         .filter(|(left, text)| *left == value && text.len() <= cap)
         .map(|(_, text)| {
            let start = cap - text.len();
            // SAFETY: `buf` holds `cap` bytes and `text` fits at their end.
            unsafe { std::ptr::copy_nonoverlapping(text.as_ptr(), buf.add(start), text.len()) };
            Digits {
               // SAFETY: inside `buf`, as the original returns its digits.
               ptr: unsafe { buf.add(start) },
               len: text.len(),
            }
         })
   });
   // SAFETY: forwards the formatter's own arguments.
   text.unwrap_or_else(|| unsafe { DIGITS.wait()(value, buf, cap) })
}
