//! A lease for the terminal brand in Discord's native Windows caption.

use std::{
   cell::RefCell,
   sync::{
      Arc, LazyLock,
      atomic::{AtomicBool, AtomicUsize, Ordering},
      mpsc,
   },
   time::Duration,
};

use phoenix_runtime::js::background::{Settlement, in_background};
use rquickjs::{Ctx, Exception, Function, Object, Value};

use super::Desktop;
use crate::os::{DesktopOs, Os};

const RELEASED: usize = usize::MAX;
const MAX_BRAND: usize = 64;
const MAX_CAPTION: usize = 4096;
const GA_ROOT: u32 = 2;
const GA_ROOTOWNER: u32 = 3;

static DEFAULT: LazyLock<Vec<u16>> = LazyLock::new(|| "Discord".encode_utf16().collect());
static CLASS: LazyLock<Vec<u16>> = LazyLock::new(|| "Zed::Window".encode_utf16().collect());
static SEPARATOR: [u16; 3] = [32, 45, 32];
static PROPERTY: LazyLock<Vec<u16>> =
   LazyLock::new(|| "Sunbird.CaptionBrand.Lease\0".encode_utf16().collect());

thread_local! {
   static LEASE: RefCell<Option<Lease>> = const { RefCell::new(None) };
}

#[link(name = "user32")]
unsafe extern "system" {
   fn GetForegroundWindow() -> isize;
   fn GetAncestor(window: isize, kind: u32) -> isize;
   fn GetWindowThreadProcessId(window: isize, process: *mut u32) -> u32;
   fn GetClassNameW(window: isize, out: *mut u16, count: i32) -> i32;
   fn IsWindowVisible(window: isize) -> i32;
   fn EnumWindows(callback: unsafe extern "system" fn(isize, isize) -> i32, context: isize) -> i32;
   fn GetWindowTextW(window: isize, out: *mut u16, count: i32) -> i32;
   fn SetWindowTextW(window: isize, text: *const u16) -> i32;
   fn GetPropW(window: isize, name: *const u16) -> usize;
   fn SetPropW(window: isize, name: *const u16, value: usize) -> i32;
   fn RemovePropW(window: isize, name: *const u16) -> usize;
}

#[derive(Default)]
pub(super) struct Owner {
   request: AtomicUsize,
   leased:  AtomicBool,
}

impl Owner {
   fn next(&self) -> Option<usize> {
      self.request
         .try_update(Ordering::AcqRel, Ordering::Acquire, |last| {
            last.checked_add(1).filter(|&next| next != RELEASED)
         })
         .ok()
         .map(|last| last + 1)
   }

   fn revoked(&self) -> bool {
      self.request.load(Ordering::Acquire) == RELEASED
   }
}

enum Brand {
   Release,
   Replace(Vec<u16>),
}

pub(super) fn bind<'js>(ctx: &Ctx<'js>, ui: &Object<'js>, plugin: &str) -> rquickjs::Result<()> {
   let desktop = ctx
      .userdata::<Desktop<'_>>()
      .ok_or_else(|| Exception::throw_internal(ctx, "no desktop registry"))?;
   let owner = desktop
      .caption_owners
      .borrow_mut()
      .entry(plugin.to_owned())
      .or_insert_with(|| Arc::new(Owner::default()))
      .clone();
   let plugin = plugin.to_owned();
   ui.set(
      "setWindowCaptionBrand",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, input: Value<'js>| {
         let choice = if input.is_null() {
            Some(Brand::Release)
         } else if let Some(text) = input.as_string() {
            brand(&text.to_string()?)
         } else {
            None
         };
         let owner = Arc::clone(&owner);
         let request = choice.and_then(|choice| owner.next().map(|request| (request, choice)));
         in_background(&ctx, &plugin, move || {
            Settlement::Bool(Ok(request.is_some_and(|(request, choice)| {
               dispatch(owner, request, choice)
            })))
         })
      })?,
   )
}

pub(super) fn unload(desktop: &Desktop<'_>, plugin: &str) {
   if let Some(owner) = desktop.caption_owners.borrow_mut().remove(plugin) {
      owner.request.store(RELEASED, Ordering::Release);
      if owner.leased.load(Ordering::Acquire) {
         crate::redraw::on_window_thread(true, move || {
            with_lease(|lease| restore(lease, &owner));
         });
      }
   }
}

fn brand(text: &str) -> Option<Brand> {
   if text == "Discord" {
      return Some(Brand::Release);
   }
   if text.trim().is_empty()
      || text.ends_with(" - Discord")
      || text.chars().any(|c| {
         c.is_control() || matches!(c, '\u{061c}' | '\u{200e}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
      })
   {
      return None;
   }
   let units: Vec<_> = text.encode_utf16().take(MAX_BRAND + 1).collect();
   (units.len() <= MAX_BRAND).then_some(Brand::Replace(units))
}

fn dispatch(owner: Arc<Owner>, request: usize, choice: Brand) -> bool {
   let (send, receive) = mpsc::channel();
   let claimed = Arc::new(AtomicBool::new(false));
   let claim = Arc::clone(&claimed);
   let posted = crate::redraw::on_window_thread(false, move || {
      if !claim.swap(true, Ordering::AcqRel) {
         let result = with_lease(|lease| {
            if owner.request.load(Ordering::Acquire) != request {
               return false;
            }
            match choice {
               Brand::Release => restore(lease, &owner),
               Brand::Replace(choice) => apply(lease, &owner, choice),
            }
         });
         let _ = send.send(result);
      }
   });
   if !posted {
      return false;
   }
   match receive.recv_timeout(Duration::from_secs(2)) {
      Ok(result) => result,
      Err(mpsc::RecvTimeoutError::Disconnected) => false,
      Err(mpsc::RecvTimeoutError::Timeout) => {
         // Cancel unclaimed work. An operation that has started reports its actual outcome.
         claimed.swap(true, Ordering::AcqRel) && receive.recv().unwrap_or(false)
      },
   }
}

fn with_lease(task: impl FnOnce(&mut Option<Lease>) -> bool) -> bool {
   // Win32 caption messages are synchronous; a nested window dispatch must not
   // use the lease while a title change is in progress.
   LEASE.with(|lease| lease.try_borrow_mut().is_ok_and(|mut lease| task(&mut lease)))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Window(isize);

impl Window {
   fn is_root(self, thread: Option<u32>) -> bool {
      let mut process = 0;
      // SAFETY: documented read-only Win32 window queries with a writable PID.
      unsafe {
         let tid = GetWindowThreadProcessId(self.0, &raw mut process);
         tid != 0
            && thread.is_none_or(|thread| thread == tid)
            && process == std::process::id()
            && GetAncestor(self.0, GA_ROOT) == self.0
            && GetAncestor(self.0, GA_ROOTOWNER) == self.0
            && self.has_class()
      }
   }

   fn has_class(self) -> bool {
      let mut class = [0; 32];
      // SAFETY: Win32 writes at most 32 UTF-16 units to the provided buffer.
      let count = unsafe { GetClassNameW(self.0, class.as_mut_ptr(), 32) };
      class.get(..count.cast_unsigned() as usize) == Some(CLASS.as_slice())
   }

   fn focused() -> Self {
      // SAFETY: no preconditions or storage shared with other processes.
      Self(unsafe { GetForegroundWindow() })
   }

   fn foreground() -> Option<Self> {
      let window = Self::focused();
      if !window.is_root(Some(Os::current_thread_id()))
         // SAFETY: this is a verified same-thread window.
         || unsafe { IsWindowVisible(window.0) } == 0
      {
         return None;
      }
      let mut roots = 0u32;
      // SAFETY: EnumWindows calls count_root synchronously while roots is alive.
      let context = (&raw mut roots).expose_provenance().cast_signed();
      let ok = unsafe { EnumWindows(count_root, context) };
      // Refuse to choose between multiple Discord root windows, including hidden ones.
      (ok != 0 && roots == 1).then_some(window)
   }

   fn property(self) -> usize {
      // SAFETY: this getter only looks up the static NUL-terminated property name.
      unsafe { GetPropW(self.0, PROPERTY.as_ptr()) }
   }

   fn text(self) -> Option<Vec<u16>> {
      const BUFFER: i32 = 4098;
      let mut text = vec![0; BUFFER.cast_unsigned() as usize];
      // SAFETY: called only on a verified window's own thread. The writable
      // buffer includes room for the terminator and a truncation check.
      let count = unsafe { GetWindowTextW(self.0, text.as_mut_ptr(), BUFFER) };
      let count = usize::try_from(count).ok()?;
      if count == 0 || count > MAX_CAPTION {
         return None;
      }
      text.truncate(count);
      Some(text)
   }

   fn write(self, mut text: Vec<u16>) -> bool {
      text.push(0);
      // SAFETY: the target window was verified on its own thread, and the
      // NUL-terminated UTF-16 buffer lives through the synchronous call.
      unsafe { SetWindowTextW(self.0, text.as_ptr()) != 0 }
   }
}

unsafe extern "system" fn count_root(window: isize, context: isize) -> i32 {
   // SAFETY: Window::foreground passes this live counter to synchronous EnumWindows.
   let roots =
      unsafe { &mut *std::ptr::with_exposed_provenance_mut::<u32>(context.cast_unsigned()) };
   *roots += u32::from(Window(window).is_root(None));
   i32::from(*roots < 2)
}

struct Lease {
   owner:   Arc<Owner>,
   window:  Window,
   marker:  usize,
   applied: Vec<u16>,
}

impl Lease {
   fn claim(owner: &Arc<Owner>, window: Window) -> Option<Self> {
      static NEXT: AtomicUsize = AtomicUsize::new(1);
      let marker = NEXT
         .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
         .ok()?;
      // SAFETY: on the verified window thread. Win32 stores this nonzero
      // scalar as opaque property data; nobody dereferences it.
      if window.property() != 0 || unsafe { SetPropW(window.0, PROPERTY.as_ptr(), marker) } == 0 {
         return None;
      }
      owner.leased.store(true, Ordering::Release);
      Some(Self { owner: Arc::clone(owner), window, marker, applied: DEFAULT.clone() })
   }

   fn owns_window(&self) -> bool {
      self.window.is_root(Some(Os::current_thread_id())) && self.window.property() == self.marker
   }

   fn text(&self) -> Option<Vec<u16>> {
      let caption = self.owns_window().then(|| self.window.text()).flatten()?;
      self.owns_window().then_some(caption)
   }

   fn write(&self, caption: Vec<u16>) -> bool {
      caption.len() <= MAX_CAPTION && self.owns_window() && self.window.write(caption)
   }

   fn release(self) {
      if self.owns_window() {
         // SAFETY: remove only our matching property from its owning thread.
         unsafe { RemovePropW(self.window.0, PROPERTY.as_ptr()) };
      }
      self.owner.leased.store(false, Ordering::Release);
   }
}

fn prefix<'a>(caption: &'a [u16], expected: &[u16]) -> Option<&'a [u16]> {
   let before = caption.strip_suffix(expected)?;
   (before.is_empty() || before.ends_with(&SEPARATOR)).then_some(before)
}

fn rebrand(caption: &[u16], expected: &[u16], choice: &[u16]) -> Option<Vec<u16>> {
   Some([prefix(caption, expected)?, choice].concat())
}

fn apply(slot: &mut Option<Lease>, owner: &Arc<Owner>, choice: Vec<u16>) -> bool {
   if let Some(lease) = slot.as_ref().filter(|lease| lease.owner.revoked()) {
      let revoked = Arc::clone(&lease.owner);
      restore(slot, &revoked);
   }
   if let Some(lease) = slot.take_if(|lease| !lease.owns_window()) {
      lease.release();
   }
   let Some(window) = Window::foreground() else { return false };
   if slot
      .as_ref()
      .is_some_and(|lease| !Arc::ptr_eq(&lease.owner, owner) || lease.window != window)
   {
      return false;
   }
   let fresh = slot.is_none();
   if fresh {
      let canonical = window.text().is_some_and(|text| prefix(&text, &DEFAULT).is_some());
      if !canonical || owner.revoked() || Window::foreground() != Some(window) {
         return false;
      }
      *slot = Lease::claim(owner, window);
   }
   let Some(lease) = slot else { return false };
   let applied = lease.apply(choice);
   if owner.revoked() {
      restore(slot, owner);
      return false;
   }
   if fresh && !applied
      && let Some(lease) = slot.take_if(|lease| lease.applied.as_slice() == DEFAULT.as_slice())
   {
      lease.release();
   }
   applied
}

impl Lease {
   fn apply(&mut self, choice: Vec<u16>) -> bool {
      let Some(caption) = self.text() else { return false };
      let Some(replacement) = rebrand(&caption, &self.applied, &choice)
         .or_else(|| rebrand(&caption, &DEFAULT, &choice)) else {
         return false;
      };
      if self.owner.revoked() || Window::focused() != self.window {
         return false;
      }
      if caption != replacement && !self.write(replacement) {
         return false;
      }
      self.applied = choice;
      self.text().is_some_and(|text| prefix(&text, &self.applied).is_some())
   }
}

fn restore(slot: &mut Option<Lease>, owner: &Arc<Owner>) -> bool {
   let Some(lease) = slot else { return true };
   if !Arc::ptr_eq(&lease.owner, owner) {
      return false;
   }
   let restored = if !lease.owns_window() {
      // A destroyed window cannot give its old property to a recycled HWND.
      true
   } else if let Some(caption) = lease.text() {
      rebrand(&caption, &lease.applied, &DEFAULT).is_none_or(|replacement| {
         replacement == caption || lease.write(replacement)
            && lease.text().is_some_and(|text| prefix(&text, &DEFAULT).is_some())
      })
   } else {
      false
   };
   if restored && let Some(lease) = slot.take() {
      lease.release();
   }
   restored
}

#[cfg(test)]
mod tests {
   use std::sync::atomic::Ordering;

   use super::{Brand, DEFAULT, MAX_BRAND, Owner, RELEASED, brand, prefix, rebrand};

   fn wide(text: &str) -> Vec<u16> {
      text.encode_utf16().collect()
   }

   #[test]
   fn brand_bounds_and_denies_controls() {
      assert!(matches!(brand("Discord"), Some(Brand::Release)));
      assert!(brand(&"🪐".repeat(MAX_BRAND / 2)).is_some());
      assert!(brand(&format!("{}x", "🪐".repeat(MAX_BRAND / 2))).is_none());
      assert!(brand("Night - beta").is_some());
      for invalid in [
         "", "  ", "Night - Discord", "a\0b", "a\nb", "a\u{061c}b", "a\u{202e}b", "a\u{2067}b",
      ] {
         assert!(brand(invalid).is_none(), "{invalid:?}");
      }
   }

   #[test]
   fn only_terminal_brand_is_replaced_and_live_prefix_is_preserved() {
      assert_eq!(prefix(&wide("Discord"), &DEFAULT), Some([].as_slice()));
      for other in ["MyDiscord", "page Discord", "Discord - Settings", "page - Discord Canary"] {
         assert!(prefix(&wide(other), &DEFAULT).is_none(), "{other}");
      }
      let current = wide("réglages 🪐 - New Brand");
      assert_eq!(
         rebrand(&current, &wide("New Brand"), &DEFAULT),
         Some(wide("réglages 🪐 - Discord")),
      );
   }

   #[test]
   fn accepts_navigation_rewrite_only_when_it_still_has_the_native_brand() {
      let applied = wide("New Brand");
      let after_navigation = wide("nouveau salon - Discord");
      assert!(rebrand(&after_navigation, &applied, &DEFAULT).is_none());
      assert_eq!(
         rebrand(&after_navigation, &DEFAULT, &applied),
         Some(wide("nouveau salon - New Brand")),
      );
      assert!(rebrand(&wide("new title"), &DEFAULT, &applied).is_none());
   }

   #[test]
   fn revoking_owner_prevents_future_requests() {
      let owner = Owner::default();
      assert_eq!(owner.next(), Some(1));
      assert_eq!(owner.next(), Some(2));
      owner.request.store(RELEASED, Ordering::Release);
      assert!(owner.revoked());
      assert_eq!(owner.next(), None);
   }
}
