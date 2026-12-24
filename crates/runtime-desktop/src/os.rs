//! The few places Desktop Phoenix differs between Windows, Linux and macOS.
//! Every other file in this crate is the same on all three.

use phoenix_hook::image::Image;
use phoenix_runtime::HeldKeys;
use phoenix_sigs::locate::gpui::ForceUpdate;

/// What this crate needs from the OS it runs on, picked at build time as
/// [`Os`].
pub trait DesktopOs {
   /// Hooks what [`Self::force_redraw`] needs, from `prepare` before
   /// Discord's own code runs.
   fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>);

   /// Makes every visible GPUI window in this process render a frame soon,
   /// from any thread. `update` is the message GPUI's Windows window
   /// procedure redraws for and where it keeps the token that message
   /// carries, `None` when not found.
   fn force_redraw(update: Option<ForceUpdate>);

   /// Asks every visible GPUI window for a frame, which presents its last
   /// scene again when it set `needs_present`, for animated native plugins.
   /// Where views can't be left alone, as on Windows, they re-render too.
   fn request_frames() {
      Self::force_redraw(None);
   }

   /// From inside a window's present: asks for that window's next frame as
   /// soon as the compositor shows this one, so animated content keeps pace
   /// with the display rather than with a timer. Only Wayland, where GPUI
   /// waits on the compositor between frames, needs it.
   #[cfg_attr(
      not(all(x86_desktop, target_os = "linux")),
      expect(dead_code, reason = "only x86 Linux frames chain on Wayland")
   )]
   fn frame_again() {}

   /// The calling thread's id as the OS and debuggers show it.
   #[cfg_attr(
      not(any(x86_desktop, target_os = "macos", windows)),
      expect(dead_code, reason = "phoenix.native.hook, its one reader, has no arm64 Linux stub")
   )]
   fn current_thread_id() -> u32;

   /// Where `image` is mapped, so addresses print as the offsets `sigscan`
   /// shows for the file.
   fn image_base(image: &Image<'_>) -> usize;

   /// Copies `len` bytes of this process's memory at `addr`, or the readable
   /// start of them. Unmapped memory gives `None` instead of a fault.
   fn read_memory(addr: usize, len: usize) -> Option<Vec<u8>>;

   /// The OS and its version, for `/debug`.
   fn system() -> String;

   /// Whether the primary mouse button is down right now, where the OS says.
   fn primary_held() -> Option<bool>;

   /// Called on the UI thread before a double click reaches plugins.
   fn tap_modifiers() -> phoenix_runtime::TapModifiers;

   /// Whether a visible Discord window has stopped answering, where the OS
   /// can tell.
   // ponytail: Windows only; Linux and macOS have no cheap hung-window query.
   fn hung() -> bool {
      false
   }

   /// The keys held down for a click on Discord's window, `None` where this
   /// OS can't tell.
   fn keys_held() -> Option<HeldKeys>;
}

#[cfg(target_os = "linux")] pub use linux::Linux as Os;
#[cfg(target_os = "macos")] pub use macos::Macos as Os;
#[cfg(windows)] pub use windows::Windows as Os;

#[cfg(windows)]
mod windows {
   use std::ffi::c_void;

   use phoenix_hook::{
      image::Image,
      x86,
   };
   use phoenix_runtime::HeldKeys;

   use super::{
      DesktopOs,
      ForceUpdate,
   };

   const GWLP_USERDATA: i32 = -21;

   #[link(name = "kernel32")]
   unsafe extern "system" {
      fn GetCurrentThreadId() -> u32;
   }

   #[link(name = "user32")]
   unsafe extern "system" {
      fn EnumWindows(cb: unsafe extern "system" fn(isize, isize) -> i32, lparam: isize) -> i32;
      fn GetWindowThreadProcessId(hwnd: isize, pid: *mut u32) -> u32;
      fn IsWindowVisible(hwnd: isize) -> i32;
      fn GetClassNameW(hwnd: isize, buf: *mut u16, max_count: i32) -> i32;
      fn GetWindowLongPtrW(hwnd: isize, index: i32) -> isize;
      fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
      fn InvalidateRect(hwnd: isize, rect: *const c_void, erase: i32) -> i32;
      fn IsHungAppWindow(hwnd: isize) -> i32;
   }

   #[repr(C)]
   struct OsVersionInfo {
      size:     u32,
      major:    u32,
      minor:    u32,
      build:    u32,
      platform: u32,
      service:  [u16; 128],
   }

   #[link(name = "ntdll")]
   unsafe extern "system" {
      fn RtlGetVersion(info: *mut OsVersionInfo) -> i32;
   }

   #[link(name = "user32")]
   unsafe extern "system" {
      fn GetAsyncKeyState(key: i32) -> i16;
      fn GetKeyState(key: i32) -> i16;
      fn GetSystemMetrics(index: i32) -> i32;
   }

   pub struct Windows;

   impl DesktopOs for Windows {
      fn tap_modifiers() -> phoenix_runtime::TapModifiers {
         // SAFETY: valid virtual keys, queried on the thread processing the
         // click.
         let (ctrl, shift) = unsafe { (GetKeyState(0x11) < 0, GetKeyState(0x10) < 0) };
         phoenix_runtime::TapModifiers { ctrl, shift }
      }

      fn install(_image: &Image<'static>, _ix: &crate::located::LazyIndex<'_>) {}

      fn force_redraw(update: Option<ForceUpdate>) {
         let target = (std::process::id(), update);
         // SAFETY: `redraw_zed_window` reads `target` only during this call.
         unsafe { EnumWindows(redraw_zed_window, (&raw const target).addr().cast_signed()) };
      }

      fn current_thread_id() -> u32 {
         // SAFETY: no preconditions.
         unsafe { GetCurrentThreadId() }
      }

      fn image_base(image: &Image<'_>) -> usize {
         image.pdata.map_or(0, |pdata| pdata.image_base)
      }

      fn read_memory(addr: usize, len: usize) -> Option<Vec<u8>> {
         x86::read_memory(addr, len)
      }

      /// `RtlGetVersion`, which reports the real version where
      /// `GetVersionEx` answers per the exe's manifest.
      fn system() -> String {
         let mut info = OsVersionInfo {
            size:     u32::try_from(size_of::<OsVersionInfo>()).unwrap_or_default(),
            major:    0,
            minor:    0,
            build:    0,
            platform: 0,
            service:  [0; 128],
         };
         // SAFETY: `info` is an `OSVERSIONINFOW` with its size filled in.
         unsafe { RtlGetVersion(&raw mut info) };
         format!("Windows {}.{}.{}", info.major, info.minor, info.build)
      }

      /// The physical button the primary one is, `VK_RBUTTON` when swapped.
      /// `GetKeyState` would miss a release outside Discord's windows, which
      /// never reaches its thread.
      fn primary_held() -> Option<bool> {
         const SM_SWAPBUTTON: i32 = 23;
         // SAFETY: no preconditions.
         let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0;
         // SAFETY: no preconditions.
         let state = unsafe { GetAsyncKeyState(if swapped { 0x02 } else { 0x01 }) };
         Some(state < 0)
      }

      fn hung() -> bool {
         let mut found = (std::process::id(), false);
         // SAFETY: `hung_window` reads and writes `found` only during this
         // call.
         unsafe { EnumWindows(hung_window, (&raw mut found).addr().cast_signed()) };
         found.1
      }

      fn keys_held() -> Option<HeldKeys> {
         // SAFETY: no preconditions.
         let down = |key: i32| unsafe { GetAsyncKeyState(key) } < 0;
         Some(HeldKeys {
            backspace: down(0x08),
            shift:     down(0x10),
            ctrl:      down(0x11),
            alt:       down(0x12),
         })
      }
   }

   /// Sets the flag in `lparam`'s `(pid, hung)` when `hwnd` is one of that
   /// process's visible windows and has stopped answering.
   unsafe extern "system" fn hung_window(hwnd: isize, lparam: isize) -> i32 {
      // SAFETY: `lparam` is the `(pid, hung)` `hung` passed.
      let found = unsafe { &mut *(lparam as *mut (u32, bool)) };
      let mut pid = 0u32;
      // SAFETY: Win32 queries on a window handle EnumWindows passed.
      let hung = unsafe {
         GetWindowThreadProcessId(hwnd, &raw mut pid);
         pid == found.0 && IsWindowVisible(hwnd) != 0 && IsHungAppWindow(hwnd) != 0
      };
      found.1 |= hung;
      i32::from(!hung)
   }

   /// Posts GPUI's forced update with its validated window token to each of
   /// this process's visible `Zed::Window`s, which redraws from any thread
   /// where `InvalidateRect` alone waits for the next input.
   unsafe extern "system" fn redraw_zed_window(hwnd: isize, lparam: isize) -> i32 {
      // SAFETY: `lparam` is the `(pid, update)` `force_redraw` passed.
      let (want_pid, update) = unsafe { *(lparam as *const (u32, Option<ForceUpdate>)) };
      let mut pid = 0u32;
      // SAFETY: Win32 window queries for this process's own visible
      // `Zed::Window`s, whose user data is GPUI's `Rc<WindowsWindowInner>`.
      unsafe {
         GetWindowThreadProcessId(hwnd, &raw mut pid);
         if pid != want_pid || IsWindowVisible(hwnd) == 0 {
            return 1;
         }
         if let Some(update) = update {
            let mut cls = [0u16; 32];
            let n = GetClassNameW(hwnd, cls.as_mut_ptr(), 32).cast_unsigned() as usize;
            if cls
               .get(..n)
               .is_some_and(|name| String::from_utf16_lossy(name) == "Zed::Window")
            {
               // This runs off GPUI's thread, which may be freeing the window,
               // so the words behind the user data are copied, not
               // dereferenced.
               let user_data = GetWindowLongPtrW(hwnd, GWLP_USERDATA).cast_unsigned();
               let word = |at: usize| {
                  x86::read_memory(at, 8)
                     .and_then(|bytes| bytes.try_into().ok())
                     .map(usize::from_le_bytes)
               };
               let pointer =
                  |at: usize| word(at).filter(|&value| value != 0 && value != usize::MAX);
               if let Some(rc) = pointer(user_data)
                  && pointer(rc).is_some()
                  && let Some(validation) = rc.checked_add(update.validation).and_then(word)
               {
                  PostMessageW(hwnd, update.message, validation, 0);
                  return 1;
               }
            }
         }
         InvalidateRect(hwnd, std::ptr::null(), 0);
      }
      1
   }
}

#[cfg(target_os = "linux")]
mod linux {
   use std::{
      cell::Cell,
      ffi::{
         CStr,
         c_char,
         c_void,
      },
      ptr::NonNull,
      sync::{
         Mutex,
         OnceLock,
         PoisonError,
         atomic::{
            AtomicBool,
            AtomicPtr,
            AtomicU8,
            AtomicU64,
            AtomicUsize,
            Ordering,
         },
      },
      time::Instant,
   };

   use phoenix_hook::{
      Inline,
      image::Image,
      x86,
   };
   use phoenix_runtime::HeldKeys;

   use super::{
      DesktopOs,
      ForceUpdate,
   };

   /// `WaylandWindowStatePtr::frame(&window, requested, force)`.
   type FrameFn = unsafe fn(*const usize, usize, usize, usize) -> usize;
   /// calloop's `Ping::ping(&ping)`.
   type PingFn = unsafe fn(*const usize);
   /// `X11WindowStatePtr::refresh(state, callbacks, &options)`, with the
   /// state in the argument `state_arg` names.
   type X11RefreshFn = unsafe extern "C" fn(usize, usize, usize, usize);

   struct Frame {
      orig:         FrameFn,
      force_render: usize,
      ping:         PingFn,
   }

   /// A window's `status`, `ping` and `requested`, each holding one extra
   /// reference so they outlive the window.
   #[derive(Clone, Copy, PartialEq, Eq)]
   struct Window {
      status:    usize,
      ping:      usize,
      requested: usize,
   }

   /// `WaylandWindow`'s `status`: idle, requested, in flight, and in flight
   /// with another frame wanted.
   const IDLE: u8 = 7;
   const REQUESTED: u8 = 5;
   const IN_FLIGHT: u8 = 1;
   const AGAIN: u8 = 2;
   /// Where an `Rc`'s or `Arc`'s value starts, after its two counts.
   const RC_VALUE: usize = 0x10;
   /// A few frames at 60 Hz, so every window renders one forced frame.
   const FORCE_MS: u64 = 100;

   struct X11Refresh {
      orig:         X11RefreshFn,
      state_arg:    usize,
      force_render: usize,
   }

   static FRAME: OnceLock<Frame> = OnceLock::new();
   static X11: OnceLock<X11Refresh> = OnceLock::new();
   /// Whether GPUI asked an X11 window for a frame, so it runs on X11.
   static X11_SEEN: AtomicBool = AtomicBool::new(false);
   static WINDOWS: Mutex<Vec<Window>> = Mutex::new(Vec::new());
   static EPOCH: OnceLock<Instant> = OnceLock::new();
   static FORCE_UNTIL: AtomicU64 = AtomicU64::new(0);

   thread_local! {
      /// Set by [`DesktopOs::frame_again`] during the frame running on this
      /// thread.
      static AGAIN_WANTED: Cell<bool> = const { Cell::new(false) };
   }

   fn now_ms() -> u64 {
      u64::try_from(EPOCH.get_or_init(Instant::now).elapsed().as_millis()).unwrap_or(u64::MAX)
   }

   /// Runs on GPUI's main thread for every frame of every window. While a
   /// forced redraw is due it sets the window's `force_render`, which
   /// re-renders every view, cached ones included. A frame that called
   /// [`DesktopOs::frame_again`] leaves its window wanting the next one.
   unsafe fn frame_detour(window: *const usize, requested: usize, b: usize, c: usize) -> usize {
      let Some(frame) = FRAME.get() else {
         return 0;
      };
      // SAFETY: `window` is the 5-word `WaylandWindow` `frame` was called on.
      let [state, _, status, ping, requested_cell] =
         unsafe { std::ptr::read(window.cast::<[usize; 5]>()) };
      if now_ms() < FORCE_UNTIL.load(Ordering::Acquire) {
         // SAFETY: `state` is the live `Rc<RefCell<WaylandWindowState>>`,
         // unborrowed until `frame` runs.
         unsafe { *((state + frame.force_render) as *mut u8) = 1 };
      }
      remember(Window {
         status,
         ping,
         requested: requested_cell,
      });
      let outer = AGAIN_WANTED.replace(false);
      // SAFETY: forwards `frame`'s own arguments.
      let result = unsafe { (frame.orig)(window, requested, b, c) };
      if AGAIN_WANTED.replace(outer) {
         // SAFETY: `remember` keeps `status` alive, and GPUI only moves it
         // on this thread, between frames.
         let status = unsafe { AtomicU8::from_ptr((status + RC_VALUE) as *mut u8) };
         // In flight means this frame was committed, so the compositor's
         // frame callback comes and GPUI draws again right then.
         let _ = status.compare_exchange(IN_FLIGHT, AGAIN, Ordering::AcqRel, Ordering::Acquire);
      }
      result
   }

   fn remember(window: Window) {
      let mut windows = WINDOWS.lock().unwrap_or_else(PoisonError::into_inner);
      if windows.contains(&window) {
         return;
      }
      // ponytail: a closed window's two small cells and ping stay allocated,
      // one set per window ever opened.
      for counted in [window.status, window.ping, window.requested] {
         // SAFETY: each is a live `Rc` or `Arc` whose strong count leads it;
         // GPUI's main thread, this one, is the only other user of the `Rc`s.
         unsafe { AtomicU64::from_ptr(counted as *mut u64).fetch_add(1, Ordering::Relaxed) };
      }
      windows.push(window);
   }

   /// What `WaylandWindow::request_frame` does, with the status moves made
   /// atomic since this runs off GPUI's main thread.
   ///
   /// ponytail: GPUI moves the same status with plain loads and stores at the
   /// end of a frame, so a request landing between them is lost and the modal
   /// waits for the next input; owning the frame state would close that.
   fn request_frame(frame: &Frame, window: Window) {
      // SAFETY: `remember` keeps `status` alive; GPUI stores its `Cell<u8>`
      // byte-wise.
      let status = unsafe { AtomicU8::from_ptr((window.status + RC_VALUE) as *mut u8) };
      if status
         .compare_exchange(IDLE, REQUESTED, Ordering::AcqRel, Ordering::Acquire)
         .is_err()
      {
         let _ = status.compare_exchange(IN_FLIGHT, AGAIN, Ordering::AcqRel, Ordering::Acquire);
         return;
      }
      let mut now = libc::timespec {
         tv_sec:  0,
         tv_nsec: 0,
      };
      // SAFETY: `now` is a valid out pointer; `Instant` reads this clock.
      unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut now) };
      let requested = window.requested + RC_VALUE;
      // SAFETY: `remember` keeps `requested`, a `Cell<Option<Instant>>`, alive.
      unsafe {
         *(requested as *mut i64) = now.tv_sec;
         *((requested + 8) as *mut u32) = u32::try_from(now.tv_nsec).unwrap_or(0);
      }
      let ping = window.ping;
      // SAFETY: `ping` is the `Ping`'s one word, its `Arc`, kept alive by
      // `remember`; pinging is calloop's cross-thread wake-up.
      unsafe { (frame.ping)(&raw const ping) };
   }

   /// Builds clip pipelines without `vapostproc`, whose frames fail on some VA
   /// drivers and freeze the clip.
   fn skip_va_scaler(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
      let skip = crate::located::get("locate::video::va_scaler", || {
         phoenix_sigs::locate::video::va_scaler(ix)
      });
      let skip = match skip {
         Ok(skip) => skip,
         Err(err) => {
            log::warn!("desktop video: {err}, clips keep vapostproc");
            return;
         },
      };
      // SAFETY: rewrites one branch to its unconditional form, from `prepare`
      // before Discord's threads run.
      match unsafe { image.write_code(skip.site, &skip.patched[..skip.len]) } {
         Ok(()) => log::info!("desktop video: skipping vapostproc @ {:#x}", skip.site),
         Err(err) => log::warn!("desktop video: {err}"),
      }
   }

   #[cfg(target_arch = "x86_64")]
   fn check_http_video_source(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
      let patch = match crate::located::get("locate::http_source_check", || {
         phoenix_sigs::locate::video::http_source_check(ix)
      }) {
         Ok(patch) => patch,
         Err(err) => {
            log::warn!("desktop video: {err}, HTTP video keeps downloading before playback");
            return;
         },
      };
      if patch.shipped == patch.patched {
         return;
      }
      if !supports_video_tls() {
         log::warn!("desktop video: no GIO TLS backend, HTTPS video keeps downloading before playback");
         return;
      }
      // SAFETY: the locator found the argument's byte, and prepare runs before
      // the client starts playback threads.
      match unsafe { image.write_code(patch.site, &patch.patched[..patch.len]) } {
         Ok(()) => log::info!("desktop video: enabled HTTP source detection"),
         Err(err) => log::warn!("desktop video: {err}"),
      }
   }

   #[cfg(target_arch = "x86_64")]
   fn supports_video_tls() -> bool {
      type DefaultBackend = unsafe extern "C" fn() -> *mut c_void;
      type SupportsTls = unsafe extern "C" fn(*mut c_void) -> libc::c_int;

      // SAFETY: dlopen and dlsym take NUL-terminated names. The handle keeps
      // GIO loaded for the process and the returned backend is owned by GIO.
      unsafe {
         let gio = libc::dlopen(c"libgio-2.0.so.0".as_ptr(), libc::RTLD_NOW);
         if gio.is_null() {
            return false;
         }
         let default = libc::dlsym(gio, c"g_tls_backend_get_default".as_ptr());
         let supports = libc::dlsym(gio, c"g_tls_backend_supports_tls".as_ptr());
         if default.is_null() || supports.is_null() {
            return false;
         }
         let default = std::mem::transmute::<*mut c_void, DefaultBackend>(default);
         let supports = std::mem::transmute::<*mut c_void, SupportsTls>(supports);
         let backend = default();
         !backend.is_null() && supports(backend) != 0
      }
   }

   /// A Rust `&str` as Discord passes it.
   #[repr(C)]
   struct Str {
      ptr: *const u8,
      len: usize,
   }

   impl Str {
      /// # Safety
      ///
      /// `self` is a live `&str`.
      unsafe fn is(&self, text: &[u8]) -> bool {
         // SAFETY: forwarded from the caller.
         self.len == text.len() && unsafe { std::slice::from_raw_parts(self.ptr, self.len) } == text
      }
   }

   /// `<[(&str, &str)]>::contains(table, &(plugin, element))`.
   type ContainsFn = unsafe extern "C" fn(*const [Str; 2], usize, usize) -> bool;

   static FALLBACK_TABLE: AtomicUsize = AtomicUsize::new(0);
   static CONTAINS: OnceLock<ContainsFn> = OnceLock::new();

   /// Adds `GStreamer`'s `avdec_h264` to the software decoders Linux playback
   /// allows (`vp8dec`, `vp9dec`, `dav1ddec`), which only take H.264 when no
   /// hardware decoder does. Linux arm64 builds pin no `OpenH264` binary, so
   /// without it H.264 never plays on machines without a hardware decoder.
   fn allow_avdec_h264(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
      let found = crate::located::get("locate::video_fallbacks", || {
         phoenix_sigs::locate::video::video_fallbacks(ix)
      });
      let found = match found {
         Ok(found) => found,
         Err(err) => {
            log::warn!("desktop video: {err}, avdec_h264 stays refused");
            return;
         },
      };
      FALLBACK_TABLE.store(found.table, Ordering::Release);
      // SAFETY: from `prepare`, before Discord's threads run, so `CONTAINS` is
      // set before the detour's first call; the detour keeps `contains`' ABI.
      let Some(trampoline) = (unsafe {
         crate::hook::<ContainsFn>(
            image,
            found.contains,
            contains_detour as *const () as usize,
            "desktop video",
         )
      }) else {
         return;
      };
      let _ = CONTAINS.set(trampoline);
      log::info!("desktop video: avdec_h264 allowed @ {:#x}", found.contains);
   }

   unsafe extern "C" fn contains_detour(key: *const [Str; 2], table: usize, len: usize) -> bool {
      if table == FALLBACK_TABLE.load(Ordering::Acquire) {
         // SAFETY: Discord passes a live `(&str, &str)`.
         let [plugin, element] = unsafe { &*key };
         // SAFETY: as above.
         if unsafe { plugin.is(b"libav") && element.is(b"avdec_h264") } {
            return true;
         }
      }
      let Some(contains) = CONTAINS.get() else {
         return false;
      };
      // SAFETY: the trampoline runs `contains` with Discord's own arguments.
      unsafe { contains(key, table, len) }
   }

   /// `gst_caps_from_string(text)`.
   type CapsFromStringFn = unsafe extern "C" fn(*const c_char) -> *mut c_void;

   static CAPS_FROM_STRING: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

   /// Lets the zero-copy video sink take frames in system memory as well, so
   /// a stream only a software fallback decodes negotiates instead of
   /// playbin skipping the decoder as incompatible with the sink. Hardware
   /// decoders still take the DMA-BUF caps, which come first.
   fn offer_system_frames() {
      // SAFETY: a NUL-terminated name; Discord plays video through the same
      // library, so this only loads it earlier.
      let lib = unsafe { libc::dlopen(c"libgstreamer-1.0.so.0".as_ptr(), libc::RTLD_NOW) };
      if lib.is_null() {
         log::info!("desktop video: no libgstreamer, zero-copy caps stay");
         return;
      }
      // SAFETY: a live handle and a NUL-terminated name.
      let target = NonNull::new(unsafe { libc::dlsym(lib, c"gst_caps_from_string".as_ptr()) });
      let detour = NonNull::new((caps_from_string_detour as *const ()).cast_mut().cast());
      let (Some(target), Some(detour)) = (target, detour) else {
         log::warn!("desktop video: libgstreamer has no gst_caps_from_string");
         return;
      };
      // SAFETY: from `prepare`, before Discord's threads run; the detour has
      // the target's C signature and reads the original from the slot sunhook
      // fills before the jump.
      match unsafe { Inline::attach_into(target, detour, &CAPS_FROM_STRING) } {
         Ok(_) => log::info!("desktop video: zero-copy sink also takes system memory"),
         Err(err) => log::warn!("desktop video: {err}"),
      }
   }

   unsafe extern "C" fn caps_from_string_detour(text: *const c_char) -> *mut c_void {
      const ZERO_COPY: &[u8] = b"video/x-raw(memory:DMABuf),format=DMA_DRM,";
      const SYSTEM: &[u8] = b";video/x-raw,format=(string){NV12,I420}";
      // SAFETY: sunhook stores the original before the jump goes in.
      let original = unsafe {
         std::mem::transmute::<*mut c_void, CapsFromStringFn>(
            CAPS_FROM_STRING.load(Ordering::Acquire),
         )
      };
      if !text.is_null() {
         // SAFETY: GStreamer takes a NUL-terminated string.
         let caps = unsafe { CStr::from_ptr(text) }.to_bytes();
         if caps.starts_with(ZERO_COPY) {
            let both = [caps, SYSTEM, b"\0"].concat();
            // SAFETY: `both` is NUL-terminated and outlives the call, which
            // copies what it parses.
            return unsafe { original(both.as_ptr().cast()) };
         }
      }
      // SAFETY: Discord's own argument.
      unsafe { original(text) }
   }

   /// `Option<Rc<dyn PlatformDisplay>>`, `ptr` 0 for `None`.
   #[repr(C)]
   #[derive(Clone, Copy)]
   struct DisplayRc {
      ptr:    usize,
      vtable: usize,
   }

   #[repr(C)]
   struct DisplayVec {
      cap: usize,
      ptr: *const DisplayRc,
      len: usize,
   }

   type PrimaryDisplayFn = unsafe extern "C" fn(*const u8) -> DisplayRc;
   type DisplaysFn = unsafe extern "C" fn(*mut DisplayVec, *const u8);

   struct PrimaryDisplay {
      orig:     PrimaryDisplayFn,
      displays: DisplaysFn,
   }

   static PRIMARY_DISPLAY: OnceLock<PrimaryDisplay> = OnceLock::new();
   static FALLBACK_DISPLAY: OnceLock<Option<(usize, usize)>> = OnceLock::new();

   /// Wayland has no primary display, which leaves the overlay without one on
   /// `KWin`, so fall back to the first display.
   unsafe extern "C" fn primary_display_detour(platform: *const u8) -> DisplayRc {
      let Some(hook) = PRIMARY_DISPLAY.get() else {
         return DisplayRc {
            ptr:    0,
            vtable: 0,
         };
      };
      // SAFETY: same argument.
      let primary = unsafe { (hook.orig)(platform) };
      if primary.ptr != 0 {
         return primary;
      }
      let Some((ptr, vtable)) = *FALLBACK_DISPLAY.get_or_init(|| first_display(hook, platform))
      else {
         return primary;
      };
      // SAFETY: the cache owns one strong count; this hands out another. Main
      // thread only.
      unsafe { *(ptr as *mut usize) += 1 };
      DisplayRc {
         ptr,
         vtable,
      }
   }

   fn first_display(hook: &PrimaryDisplay, platform: *const u8) -> Option<(usize, usize)> {
      let mut displays = DisplayVec {
         cap: 0,
         ptr: std::ptr::null(),
         len: 0,
      };
      // SAFETY: same platform.
      unsafe { (hook.displays)(&raw mut displays, platform) };
      if displays.len == 0
         || displays.cap < displays.len
         || displays.ptr.is_null()
         || !displays.ptr.is_aligned()
      {
         log::warn!("desktop overlay: displays() returned no readable Vec");
         return None;
      }
      // SAFETY: `len > 0`. The `Vec` and the rest are leaked, once.
      let first = unsafe { *displays.ptr };
      log::info!(
         "desktop overlay: no primary display, using the first of {}",
         displays.len
      );
      Some((first.ptr, first.vtable))
   }

   fn install_primary_display(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
      let found = crate::located::PRIMARY_DISPLAY.get(ix);
      let found = match found {
         Ok(found) => found,
         Err(err) => {
            log::warn!("desktop overlay: {err}");
            return;
         },
      };
      // `displays` returns through `x8` on arm64.
      let displays = if crate::X86_CODE {
         Some(found.displays)
      } else {
         phoenix_hook::image::sret_caller(found.displays)
      };
      let Some(displays) = displays else {
         log::warn!("desktop overlay: no memory for a displays thunk");
         return;
      };
      // SAFETY: from `prepare`, before Discord's threads run.
      let trampoline = match unsafe {
         image.hook_entry(
            found.primary_display,
            primary_display_detour as *const () as usize,
         )
      } {
         Ok(trampoline) => trampoline,
         Err(err) => {
            log::warn!("desktop overlay: {err}");
            return;
         },
      };
      // SAFETY: located by sigs.
      let _ = PRIMARY_DISPLAY.set(unsafe {
         PrimaryDisplay {
            orig:     std::mem::transmute::<usize, PrimaryDisplayFn>(trampoline),
            displays: std::mem::transmute::<usize, DisplaysFn>(displays),
         }
      });
      log::info!(
         "desktop overlay: hooked primary_display @ {:#x}",
         found.primary_display
      );
   }

   /// Runs on GPUI's main thread each time it asks an X11 window for a frame,
   /// from the window's refresh timer or an `Expose`. While a forced redraw is
   /// due it sets the window's `force_render_after_recovery`, which `refresh`
   /// hands on as a forced frame, so GPUI refreshes the whole window, cached
   /// views included.
   unsafe extern "C" fn x11_refresh_detour(a0: usize, a1: usize, a2: usize, a3: usize) {
      // Set right after the hook goes in, before Discord's threads run.
      let x11 = X11.wait();
      X11_SEEN.store(true, Ordering::Relaxed);
      if now_ms() < FORCE_UNTIL.load(Ordering::Acquire)
         && let Some(&state) = [a0, a1, a2, a3].get(x11.state_arg)
         && state != 0
      {
         // SAFETY: `state` is the window's live `Rc<RefCell<X11WindowState>>`,
         // unborrowed until `refresh` runs, and the flag is its plain `bool`.
         unsafe { *((state + x11.force_render) as *mut u8) = 1 };
      }
      // SAFETY: forwards `refresh`'s own argument registers.
      unsafe { (x11.orig)(a0, a1, a2, a3) };
   }

   fn install_x11_frame(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
      let found = match crate::located::X11_FRAME.get(ix) {
         Ok(found) => found,
         Err(err) => {
            log::warn!("desktop redraw: {err}, X11 windows redraw on their next input");
            return;
         },
      };
      // SAFETY: from `prepare`, before Discord's threads run; the detour takes
      // `refresh`'s argument registers and forwards them.
      let detour = x11_refresh_detour as *const () as usize;
      let trampoline = match unsafe { image.hook_entry(found.refresh, detour) } {
         Ok(trampoline) => trampoline,
         Err(err) => {
            log::warn!("desktop redraw: X11 refresh @ {:#x}: {err}", found.refresh);
            return;
         },
      };
      let _ = X11.set(X11Refresh {
         // SAFETY: the original entry of `refresh`, which takes these
         // registers.
         orig:         unsafe { std::mem::transmute::<usize, X11RefreshFn>(trampoline) },
         state_arg:    found.state_arg,
         force_render: found.force_render,
      });
      log::info!("desktop redraw: hooked X11 refresh @ {:#x}", found.refresh);
   }

   pub struct Linux;

   impl DesktopOs for Linux {
      fn tap_modifiers() -> phoenix_runtime::TapModifiers {
         crate::shortcuts::linux::tap_modifiers()
      }

      fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
         skip_va_scaler(image, ix);
         allow_avdec_h264(image, ix);
         offer_system_frames();
         #[cfg(target_arch = "x86_64")]
         check_http_video_source(image, ix);
         install_primary_display(image, ix);
         install_x11_frame(image, ix);
         let found = crate::located::WAYLAND_FRAME.get(ix);
         let found = match found {
            Ok(found) => found,
            Err(err) => {
               log::warn!("desktop redraw: {err}, plugin UI waits for the next frame");
               return;
            },
         };
         // SAFETY: from `prepare`, before Discord's threads run; the detour
         // has `frame`'s signature.
         let trampoline =
            match unsafe { image.hook_entry(found.frame, frame_detour as *const () as usize) } {
               Ok(trampoline) => trampoline,
               Err(err) => {
                  log::warn!("desktop redraw: {err}");
                  return;
               },
            };
         // SAFETY: both are functions of these signatures, located by sigs.
         let _ = FRAME.set(unsafe {
            Frame {
               orig:         std::mem::transmute::<usize, FrameFn>(trampoline),
               force_render: found.force_render,
               ping:         std::mem::transmute::<usize, PingFn>(found.ping),
            }
         });
         log::info!("desktop redraw: hooked Wayland frame @ {:#x}", found.frame);
      }

      fn force_redraw(_update: Option<ForceUpdate>) {
         FORCE_UNTIL.store(now_ms() + FORCE_MS, Ordering::Release);
         Self::request_frames();
         if X11_SEEN.load(Ordering::Relaxed) {
            x11::expose();
         }
      }

      fn request_frames() {
         let Some(frame) = FRAME.get() else {
            return;
         };
         let windows = WINDOWS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
         for window in windows {
            request_frame(frame, window);
         }
      }

      fn frame_again() {
         AGAIN_WANTED.set(true);
      }

      fn current_thread_id() -> u32 {
         // SAFETY: no preconditions.
         unsafe { libc::gettid() }.cast_unsigned()
      }

      fn image_base(image: &Image<'_>) -> usize {
         // The first PT_LOAD of a PIE maps file offset 0 at the load bias.
         image
            .segments
            .iter()
            .map(|segment| segment.addr)
            .min()
            .map_or(0, |addr| addr & !0xFFF)
      }

      fn read_memory(addr: usize, len: usize) -> Option<Vec<u8>> {
         x86::read_memory(addr, len)
      }

      /// The distribution's `PRETTY_NAME` and the kernel release.
      fn system() -> String {
         let distro = std::fs::read_to_string("/etc/os-release")
            .ok()
            .and_then(|release| {
               release.lines().find_map(|line| {
                  line
                     .strip_prefix("PRETTY_NAME=")
                     .map(|name| name.trim_matches('"').to_owned())
               })
            })
            .unwrap_or_else(|| "Linux".to_owned());
         let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
         format!("{distro}, kernel {}", kernel.trim())
      }

      fn primary_held() -> Option<bool> {
         None
      }

      fn keys_held() -> Option<HeldKeys> {
         Some(crate::shortcuts::linux::held())
      }
   }

   /// Wakes GPUI's X11 event loop, whose refresh timer stops while nothing
   /// draws: an `Expose` sent to each of this process's windows makes GPUI
   /// ask that window for a frame through `refresh`, which a due forced redraw
   /// then forces. It goes over a connection of its own, and with no event
   /// mask the server hands it to the window's creator alone.
   mod x11 {
      use std::{
         ffi::{
            CStr,
            c_char,
            c_int,
            c_void,
         },
         sync::OnceLock,
      };

      type Connect = unsafe extern "C" fn(*const c_char, *mut c_int) -> *mut c_void;
      type HasError = unsafe extern "C" fn(*mut c_void) -> c_int;
      type GetSetup = unsafe extern "C" fn(*mut c_void) -> *const c_void;
      type RootsIterator = unsafe extern "C" fn(*const c_void) -> ScreenIter;
      type ScreenNext = unsafe extern "C" fn(*mut ScreenIter);
      type InternAtom = unsafe extern "C" fn(*mut c_void, u8, u16, *const c_char) -> u32;
      type QueryTree = unsafe extern "C" fn(*mut c_void, u32) -> u32;
      type GetProperty = unsafe extern "C" fn(*mut c_void, u8, u32, u32, u32, u32, u32) -> u32;
      type Reply = unsafe extern "C" fn(*mut c_void, u32, *mut *mut c_void) -> *mut u8;
      type Children = unsafe extern "C" fn(*const u8) -> *const u32;
      type Length = unsafe extern "C" fn(*const u8) -> c_int;
      type SendEvent = unsafe extern "C" fn(*mut c_void, u8, u32, u32, *const u8) -> u32;
      type Flush = unsafe extern "C" fn(*mut c_void) -> c_int;

      /// `xcb_screen_iterator_t`.
      #[repr(C)]
      struct ScreenIter {
         data:  *const u32,
         rem:   c_int,
         index: c_int,
      }

      /// The libxcb calls this needs, all from the copy Discord loaded.
      struct Xcb {
         connect:         Connect,
         has_error:       HasError,
         get_setup:       GetSetup,
         roots:           RootsIterator,
         screen_next:     ScreenNext,
         intern_atom:     InternAtom,
         atom_reply:      Reply,
         query_tree:      QueryTree,
         tree_reply:      Reply,
         children:        Children,
         children_length: Length,
         get_property:    GetProperty,
         property_reply:  Reply,
         value:           Children,
         value_length:    Length,
         send_event:      SendEvent,
         flush:           Flush,
      }

      /// A connection with its root window and atoms.
      struct Display {
         conn:        *mut c_void,
         root:        u32,
         pid_atom:    u32,
         client_list: u32,
      }

      // SAFETY: an xcb connection is safe to use from any thread, and the
      // rest are plain ids.
      unsafe impl Send for Display {}
      // SAFETY: as above.
      unsafe impl Sync for Display {}

      const EXPOSE: u8 = 12;
      const CARDINAL: u32 = 6;
      const WINDOW: u32 = 33;
      /// More windows than any screen holds means a reply was misread.
      const MOST: usize = 1 << 16;

      static XCB: OnceLock<Option<Xcb>> = OnceLock::new();
      /// `None` once connecting failed, so it is not tried again.
      static DISPLAY: OnceLock<Option<Display>> = OnceLock::new();

      /// libxcb's `name`, of type `T`.
      ///
      /// # Safety
      ///
      /// `lib` is a live handle, and `T` the function pointer type of `name`.
      unsafe fn sym<T: Copy>(lib: *mut c_void, name: &CStr) -> Option<T> {
         const { assert!(size_of::<T>() == size_of::<*mut c_void>()) };
         // SAFETY: a live handle and a NUL-terminated name.
         let found = unsafe { libc::dlsym(lib, name.as_ptr()) };
         // SAFETY: the caller names `T` as the symbol's type, a pointer wide.
         (!found.is_null()).then(|| unsafe { std::mem::transmute_copy(&found) })
      }

      fn xcb() -> Option<&'static Xcb> {
         XCB.get_or_init(|| {
            // SAFETY: a NUL-terminated name; GPUI and xkbcommon-x11 already
            // loaded it, so this only takes a reference.
            let lib = unsafe { libc::dlopen(c"libxcb.so.1".as_ptr(), libc::RTLD_NOW) };
            if lib.is_null() {
               return None;
            }
            // SAFETY: each field's type is its libxcb function's signature.
            unsafe {
               Some(Xcb {
                  connect:         sym(lib, c"xcb_connect")?,
                  has_error:       sym(lib, c"xcb_connection_has_error")?,
                  get_setup:       sym(lib, c"xcb_get_setup")?,
                  roots:           sym(lib, c"xcb_setup_roots_iterator")?,
                  screen_next:     sym(lib, c"xcb_screen_next")?,
                  intern_atom:     sym(lib, c"xcb_intern_atom")?,
                  atom_reply:      sym(lib, c"xcb_intern_atom_reply")?,
                  query_tree:      sym(lib, c"xcb_query_tree")?,
                  tree_reply:      sym(lib, c"xcb_query_tree_reply")?,
                  children:        sym(lib, c"xcb_query_tree_children")?,
                  children_length: sym(lib, c"xcb_query_tree_children_length")?,
                  get_property:    sym(lib, c"xcb_get_property")?,
                  property_reply:  sym(lib, c"xcb_get_property_reply")?,
                  value:           sym(lib, c"xcb_get_property_value")?,
                  value_length:    sym(lib, c"xcb_get_property_value_length")?,
                  send_event:      sym(lib, c"xcb_send_event")?,
                  flush:           sym(lib, c"xcb_flush")?,
               })
            }
         })
         .as_ref()
      }

      /// Takes a reply off `cookie`, freeing any error, and hands it to `read`.
      fn reply<T>(
         reply: Reply,
         conn: *mut c_void,
         cookie: u32,
         read: impl FnOnce(*const u8) -> T,
      ) -> Option<T> {
         let mut error = std::ptr::null_mut::<c_void>();
         // SAFETY: `cookie` is a request of this kind on the live `conn`, and
         // xcb fills `error` or returns the reply, both ours to free.
         let got = unsafe { reply(conn, cookie, &raw mut error) };
         // SAFETY: xcb mallocs both; freeing null is a no-op.
         unsafe { libc::free(error) };
         if got.is_null() {
            return None;
         }
         let read = read(got);
         // SAFETY: as above.
         unsafe { libc::free(got.cast()) };
         Some(read)
      }

      /// The 32-bit values of a property reply of `kind`.
      ///
      /// # Safety
      ///
      /// `got` is a live `xcb_get_property_reply_t`.
      unsafe fn words(xcb: &Xcb, got: *const u8, kind: u32) -> Vec<u32> {
         // SAFETY: the reply's `format` is at 1 and `type` at 8, and xcb sizes
         // its value by `value_length`.
         unsafe {
            if *got.add(1) != 32 || got.add(8).cast::<u32>().read_unaligned() != kind {
               return Vec::new();
            }
            let len = usize::try_from((xcb.value_length)(got)).unwrap_or(0) / 4;
            let at = (xcb.value)(got);
            if at.is_null() || len > MOST {
               return Vec::new();
            }
            std::slice::from_raw_parts(at, len).to_vec()
         }
      }

      fn open(xcb: &Xcb) -> Option<Display> {
         let mut screen: c_int = 0;
         // SAFETY: a null name reads `DISPLAY`, and `screen` is an out
         // pointer.
         let conn = unsafe { (xcb.connect)(std::ptr::null(), &raw mut screen) };
         // SAFETY: xcb returns a connection object even when it failed.
         if conn.is_null() || unsafe { (xcb.has_error)(conn) } != 0 {
            return None;
         }
         // SAFETY: the setup and its screens live as long as `conn`, and the
         // iterator stops at the last screen.
         let root = unsafe {
            let mut iter = (xcb.roots)((xcb.get_setup)(conn));
            for _ in 0..screen {
               if iter.rem <= 1 {
                  break;
               }
               (xcb.screen_next)(&raw mut iter);
            }
            // `xcb_screen_t` opens with its root window.
            (!iter.data.is_null()).then(|| iter.data.read())?
         };
         let atom = |name: &CStr| {
            let bytes = name.to_bytes();
            // SAFETY: `name` holds `bytes.len()` bytes.
            let cookie = unsafe {
               (xcb.intern_atom)(conn, 0, u16::try_from(bytes.len()).ok()?, name.as_ptr())
            };
            // SAFETY: an intern-atom reply holds its atom at 8.
            reply(xcb.atom_reply, conn, cookie, |got| unsafe {
               got.add(8).cast::<u32>().read_unaligned()
            })
         };
         Some(Display {
            conn,
            root,
            pid_atom: atom(c"_NET_WM_PID")?,
            client_list: atom(c"_NET_CLIENT_LIST")?,
         })
      }

      /// This process's windows: the root's children and the window manager's
      /// clients, which it reparents into frames, whose `_NET_WM_PID` is ours.
      fn own_windows(xcb: &Xcb, display: &Display) -> Vec<u32> {
         let conn = display.conn;
         // SAFETY: plain requests on the live connection.
         let (tree, clients) = unsafe {
            (
               (xcb.query_tree)(conn, display.root),
               (xcb.get_property)(conn, 0, display.root, display.client_list, WINDOW, 0, 4096),
            )
         };
         let mut windows = reply(xcb.tree_reply, conn, tree, |got| {
            // SAFETY: xcb sizes the children by their length.
            unsafe {
               let len = usize::try_from((xcb.children_length)(got)).unwrap_or(0);
               let at = (xcb.children)(got);
               if at.is_null() || len > MOST {
                  return Vec::new();
               }
               std::slice::from_raw_parts(at, len).to_vec()
            }
         })
         .unwrap_or_default();
         // SAFETY: a get-property reply.
         let listed = reply(xcb.property_reply, conn, clients, |got| unsafe {
            words(xcb, got, WINDOW)
         });
         windows.extend(listed.unwrap_or_default());
         windows.sort_unstable();
         windows.dedup();
         let pid = std::process::id();
         let cookies = windows
            .iter()
            .map(|&window| {
               // SAFETY: a plain request on the live connection.
               unsafe { (xcb.get_property)(conn, 0, window, display.pid_atom, CARDINAL, 0, 1) }
            })
            .collect::<Vec<_>>();
         windows
            .into_iter()
            .zip(cookies)
            .filter(|&(_, cookie)| {
               // SAFETY: a get-property reply.
               let pids = reply(xcb.property_reply, conn, cookie, |got| unsafe {
                  words(xcb, got, CARDINAL)
               });
               pids.is_some_and(|pids| pids.first() == Some(&pid))
            })
            .map(|(window, _)| window)
            .collect()
      }

      /// Sends each of this process's windows an `Expose`.
      pub fn expose() {
         let Some(xcb) = xcb() else {
            return;
         };
         let Some(display) = DISPLAY.get_or_init(|| open(xcb)) else {
            return;
         };
         for window in own_windows(xcb, display) {
            let mut event = [0_u8; 32];
            event[0] = EXPOSE;
            event[4..8].copy_from_slice(&window.to_ne_bytes());
            // SAFETY: a 32-byte event on the live connection, to a window of
            // this process.
            unsafe { (xcb.send_event)(display.conn, 0, window, 0, event.as_ptr()) };
         }
         // SAFETY: the live connection.
         unsafe { (xcb.flush)(display.conn) };
      }
   }
}

#[cfg(target_os = "macos")]
mod macos {
   use std::ffi::{
      CStr,
      CString,
      c_char,
      c_int,
      c_void,
   };

   use phoenix_hook::{
      image::Image,
      x86,
   };
   use phoenix_runtime::HeldKeys;
   use phoenix_sigs::locate::macos::{
      RELAUNCH_SCRIPT,
      Relaunch,
   };

   use super::{
      DesktopOs,
      ForceUpdate,
   };

   pub struct Macos;

   #[link(name = "CoreGraphics", kind = "framework")]
   unsafe extern "C" {
      fn CGEventSourceFlagsState(state: i32) -> u64;
   }

   unsafe extern "C" {
      fn getsectiondata(
         header: *const c_void,
         segment: *const c_char,
         section: *const c_char,
         size: *mut libc::c_ulong,
      ) -> *mut u8;
   }

   impl DesktopOs for Macos {
      fn tap_modifiers() -> phoenix_runtime::TapModifiers {
         // SAFETY: 1 is kCGEventSourceStateCombinedSessionState, with no
         // pointer arguments.
         let flags = unsafe { CGEventSourceFlagsState(1) };
         phoenix_runtime::TapModifiers {
            // Control-click opens the native context menu on macOS.
            ctrl:  flags & (1 << 20) != 0,
            shift: flags & (1 << 17) != 0,
         }
      }

      /// Points Discord's relaunch after an update at the launcher in
      /// `$SUNBIRD`, set by the copy's Info.plist, since the updated bundle is
      /// signed by Discord again and ignores the loader.
      fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
         match crate::located::get("macos::relaunch", || {
            phoenix_sigs::locate::macos::relaunch(ix)
         }) {
            Ok(Relaunch::Script(at)) => rewrite_relaunch_script(image, at),
            Ok(Relaunch::Helper(_)) => redirect_relaunch_helper(image),
            Err(err) => log::warn!("relaunch: {err}, an update restarts without Sunbird"),
         }
      }

      fn force_redraw(_update: Option<ForceUpdate>) {
         phoenix_ui_desktop::redraw_windows();
      }

      fn current_thread_id() -> u32 {
         let mut id = 0u64;
         // SAFETY: a null thread is the calling one, and `id` is a valid out
         // pointer.
         unsafe { libc::pthread_threadid_np(0, &raw mut id) };
         #[expect(
            clippy::cast_possible_truncation,
            reason = "thread ids count up from boot and stay far below 2^32"
         )]
         let id = id as u32;
         id
      }

      fn image_base(image: &Image<'_>) -> usize {
         // The Mach-O header, so offsets match the file's `vmaddr -
         // 0x1_0000_0000`.
         let Some(inside) = image.segments.first().map(|segment| segment.addr) else {
            return 0;
         };
         let mut info = libc::Dl_info {
            dli_fname: std::ptr::null(),
            dli_fbase: std::ptr::null_mut(),
            dli_sname: std::ptr::null(),
            dli_saddr: std::ptr::null_mut(),
         };
         // SAFETY: dladdr fills `info` for an address inside a loaded image.
         if unsafe { libc::dladdr(inside as *const libc::c_void, &raw mut info) } == 0 {
            return 0;
         }
         info.dli_fbase.addr()
      }

      fn read_memory(addr: usize, len: usize) -> Option<Vec<u8>> {
         x86::read_memory(addr, len)
      }

      /// `kern.osproductversion`, like `13.5`.
      fn system() -> String {
         let mut buf = [0u8; 32];
         let mut len = buf.len();
         // SAFETY: the name is NUL-terminated and `buf` holds `len` bytes.
         let ok = unsafe {
            libc::sysctlbyname(
               c"kern.osproductversion".as_ptr(),
               buf.as_mut_ptr().cast(),
               &raw mut len,
               std::ptr::null_mut(),
               0,
            )
         } == 0;
         let version = buf.get(..len).filter(|_| ok).map(|bytes| {
            String::from_utf8_lossy(bytes).trim_end_matches('\0').to_owned()
         });
         format!("macOS {}", version.unwrap_or_default())
      }

      fn primary_held() -> Option<bool> {
         None
      }

      fn keys_held() -> Option<HeldKeys> {
         None
      }
   }

   fn rewrite_relaunch_script(image: &Image<'static>, at: usize) {
      const SCRIPT: &[u8] =
         br#"while kill -0 $0 2>&-;do sleep .2;done;/usr/bin/open -n "${SUNBIRD:-$1}";rm -rf "$2""#;

      let mut script = SCRIPT.to_vec();
      script.resize(RELAUNCH_SCRIPT.len(), b' ');
      // SAFETY: a string no thread reads while the loader's constructor
      // runs, replaced by one of the same length.
      match unsafe { image.write_code(at, &script) } {
         Ok(()) => log::info!("relaunch: Discord's updater restarts through Sunbird"),
         Err(err) => log::warn!("relaunch: {err}"),
      }
   }

   /// Swaps Discord's `posix_spawnp` import, which std's `Command` spawns the
   /// relaunch helper through.
   fn redirect_relaunch_helper(image: &Image<'static>) {
      if std::env::var_os("SUNBIRD").is_none() {
         log::warn!("relaunch: no SUNBIRD launcher, an update restarts without Sunbird");
         return;
      }
      let header = Macos::image_base(image);
      let mut len: libc::c_ulong = 0;
      // SAFETY: `header` is the Mach-O header dyld mapped for Discord, and the
      // names are NUL-terminated.
      let start = unsafe {
         getsectiondata(
            header as *const c_void,
            c"__DATA_CONST".as_ptr(),
            c"__got".as_ptr(),
            &raw mut len,
         )
      };
      if header == 0 || start.is_null() {
         log::warn!("relaunch: Discord has no __got, an update restarts without Sunbird");
         return;
      }
      let start = start.addr();
      let len = usize::try_from(len).unwrap_or(0);
      let target = libc::posix_spawnp as *const () as usize;
      let slots = (start..start + len)
         .step_by(size_of::<usize>())
         .filter(|&slot| image.read_usize(slot) == Some(target))
         .map(|slot| (slot, spawnp as *const () as usize))
         .collect::<Vec<_>>();
      if slots.is_empty() {
         log::warn!(
            "relaunch: Discord doesn't import posix_spawnp, an update restarts without Sunbird"
         );
         return;
      }
      // SAFETY: import slots in Discord's `__got`, swapped before its threads
      // spawn anything, and the detour has the import's C signature.
      match unsafe { image.swap_words(&slots) } {
         Ok(_) => log::info!("relaunch: Discord's relaunch helper restarts through Sunbird"),
         Err(err) => log::warn!("relaunch: {err}"),
      }
   }

   /// Runs a waiter that opens `$SUNBIRD` in place of the relaunch helper
   /// Discord starts after an update or for Restart, which would open the
   /// bundle itself without the loader or the launcher's loader update.
   unsafe extern "C" fn spawnp(
      pid: *mut libc::pid_t,
      file: *const c_char,
      actions: *const libc::posix_spawn_file_actions_t,
      attrs: *const libc::posix_spawnattr_t,
      argv: *const *mut c_char,
      envp: *const *mut c_char,
   ) -> c_int {
      const WAITER: &CStr =
         c"while kill -0 $0 2>&-;do sleep .2;done;exec /usr/bin/open -n \"$SUNBIRD\"";

      // SAFETY: std's NUL-terminated argv for the spawn.
      if unsafe { relaunches(argv) }
         && let Ok(waited) = CString::new(std::process::id().to_string())
      {
         log::info!("relaunch: Discord restarts through Sunbird's launcher");
         let shell = c"/bin/sh";
         let waiter = [
            shell.as_ptr().cast_mut(),
            c"-c".as_ptr().cast_mut(),
            WAITER.as_ptr().cast_mut(),
            waited.as_ptr().cast_mut(),
            std::ptr::null_mut(),
         ];
         // SAFETY: Discord's own spawn state, with an argv that outlives the
         // call.
         return unsafe {
            libc::posix_spawnp(pid, shell.as_ptr(), actions, attrs, waiter.as_ptr(), envp)
         };
      }
      // SAFETY: Discord's own arguments to the import.
      unsafe { libc::posix_spawnp(pid, file, actions, attrs, argv, envp) }
   }

   /// Whether `argv` starts Discord's relaunch helper for an update or Restart,
   /// `<exe> --phoenix-mac-relaunch update|restart <pid> ...`.
   ///
   /// # Safety
   ///
   /// `argv` is a null-terminated array of NUL-terminated strings.
   unsafe fn relaunches(argv: *const *mut c_char) -> bool {
      // SAFETY: forwarded from the caller. Each read below follows a non-null
      // entry, so it reaches at most the terminator.
      let arg = |index: usize| unsafe {
         let at = *argv.add(index);
         (!at.is_null()).then(|| CStr::from_ptr(at).to_bytes())
      };
      !argv.is_null()
         && arg(0).is_some()
         && arg(1) == Some(b"--phoenix-mac-relaunch".as_slice())
         && matches!(arg(2), Some(b"update" | b"restart"))
   }
}
