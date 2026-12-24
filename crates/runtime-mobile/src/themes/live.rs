//! Redrawing the screen after a theme change, on the guest thread.
//!
//! Writes into the tables reach every later render, but views on screen keep
//! their colors until they render again. Phoenix renders everything again when
//! its theme key changes, so a change is shown by a pulse: the other system
//! appearance moves the key away and the real one brings it back, each sent
//! once the guest has rendered the previous. The other bases' tables hold the
//! current base's colors meanwhile, so the interim render looks the same.
//!
//! Discord answers each appearance by switching Ash, Onyx, or a fixed theme
//! the appearance does not match to plain Light or Dark (Android 359201), so a
//! pulse runs only while the base is already the plain one for the system's
//! appearance. Elsewhere, and when the key does not move, the change shows as
//! views render and fully after a restart, and the next change tries the pulse
//! again.

use std::{
   sync::{
      Mutex,
      MutexGuard,
      OnceLock,
      PoisonError,
      atomic::{
         AtomicBool,
         AtomicU8,
         Ordering,
      },
      mpsc::{
         self,
         RecvTimeoutError,
      },
   },
   thread,
   time::{
      Duration,
      Instant,
   },
};

use phoenix_sigs::locate::mobile_theme::BASES;
use phoenix_themes::mobile::{
   Base,
   Rgba,
};
use phoenix_wire::{
   HostCall,
   Value,
};

use super::tables::{
   Cell,
   Tables,
};
use crate::host::{
   self,
   Event,
   Field,
};

/// The base Discord settles on when told the system is `dark`.
const fn plain(dark: bool) -> Base {
   if dark { Base::Darker } else { Base::Light }
}

/// What every base's table holds after a change.
pub type Painted = [Vec<Rgba>; BASES];

/// How long each step waits for the guest to render.
const STEP: Duration = Duration::from_millis(1500);
/// How long a change waits for the cell to take a system appearance the guest
/// was just told about, before it counts as a theme a pulse would replace.
const SETTLE: Duration = Duration::from_millis(300);

/// The system appearance from the last `@appearance` or `UIKit` read: 0 before
/// one, 1 dark, 2 light.
static APPEARANCE: AtomicU8 = AtomicU8::new(0);

fn keep(dark: bool) {
   APPEARANCE.store(if dark { 1 } else { 2 }, Ordering::Relaxed);
}

enum Sent {
   Queued,
   /// The host's names load just after startup.
   NotYet,
   /// This build has no `@appearance` or `dark`.
   Missing,
}

/// A pulse in flight.
struct Pulse {
   /// The base the cell held when it began.
   from:     u8,
   /// The system appearance it began on.
   dark:     bool,
   painted:  Box<Painted>,
   deadline: Instant,
}

enum Step {
   Idle,
   /// The other appearance went out, waiting for the cell to leave `from`.
   Away(Pulse),
   /// The real appearance went out, waiting for the cell to reach `to`.
   Back {
      pulse: Pulse,
      to:    u8,
   },
   /// Written, waiting until `until` for the cell to reach the plain base.
   Settle {
      painted: Box<Painted>,
      until:   Instant,
   },
}

struct Live {
   step:    Step,
   /// Tables waiting for the next tick. A newer change replaces them.
   next:    Option<Box<Painted>>,
   /// Wait for the slider to settle before redrawing mounted views.
   redraw:  Option<Instant>,
   /// A change since the last start, restart or full redraw did not redraw.
   pending: bool,
   /// Whether the guest's first theme read was checked against the swap.
   checked: bool,
   /// While a pulse runs, the `dark` its interim `AppState.setTheme` carries.
   interim: Option<bool>,
}

static LIVE: Mutex<Live> = Mutex::new(Live::new());
/// Whether [`tick`] has anything to do, read on every dispatch.
static BUSY: AtomicBool = AtomicBool::new(true);
/// Set while a step waits on a render, so the next UI batch wakes the guest.
static WAKE_ON_RENDER: AtomicBool = AtomicBool::new(false);

/// The base the guest showed when no pulse ran, or `u8::MAX` before it read
/// a table.
static BASE: AtomicU8 = AtomicU8::new(u8::MAX);

fn live() -> MutexGuard<'static, Live> {
   LIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Shows `painted` from the guest's next dispatch on.
pub fn show(painted: Painted) {
   let mut live = live();
   live.next = Some(Box::new(painted));
   live.redraw = None;
   drop(live);
   BUSY.store(true, Ordering::Release);
   crate::bridge::wake();
}

pub fn redraw_radius() {
   let at = Instant::now() + Duration::from_millis(300);
   live().redraw = Some(at);
   BUSY.store(true, Ordering::Release);
   wake_at(at);
}

/// A real `@appearance` the guest is about to handle. A pulse running ends
/// with the tables in full, so that event redraws with them, and runs again
/// from the new appearance.
pub fn appeared(tables: &Tables, dark: bool) {
   keep(dark);
   live().appeared(Instant::now(), tables);
   BUSY.store(true, Ordering::Release);
}

/// The host's names loaded, so a change that could not send `@appearance`
/// before can now.
pub fn names_loaded() {
   if BUSY.load(Ordering::Acquire) {
      crate::bridge::wake();
   }
}

/// Whether an `AppState.setTheme` with `dark` is the interim one of the
/// pulse running.
pub fn interim(dark: bool) -> bool {
   live().interim == Some(dark)
}

/// A UI batch went to the host. While a step waits, this is the render it
/// waits for, so the guest is woken to check.
pub fn rendered(tables: &Tables) {
   // A mode change can render before the next dispatch samples the base.
   // Keep the real base while a redraw temporarily flips the appearance.
   if BUSY.load(Ordering::Acquire) && live().interim.is_none() {
      // SAFETY: Phoenix is paused in its UI batch host call on the guest thread.
      track_base(unsafe { tables.cell() });
   }
   if WAKE_ON_RENDER.swap(false, Ordering::AcqRel) {
      crate::bridge::wake();
   }
}

fn track_base(cell: Option<Cell>) {
   if let Some(cell) = cell
      && BASE.swap(cell.base, Ordering::AcqRel) != cell.base
   {
      crate::settings::repaint();
   }
}

/// Advances a pending change. Runs on the guest thread at the start of each
/// dispatch, before the frames it queues are delivered.
pub fn tick(tables: &Tables) {
   if !BUSY.load(Ordering::Acquire) {
      return;
   }
   // SAFETY: `tick` runs on the guest thread before the dispatch reaches the
   // guest.
   let cell = unsafe { tables.cell() };
   let mut live = live();
   let pending = live.pending;
   if !live.checked
      && let Some(cell) = cell
   {
      live.checked = true;
      // A cell holding a const or derived table resolved before the swap, so
      // the screen needs one redraw to show the saved theme. Stock copies look
      // the same as the const tables, so only a theme needs it.
      if (cell.tag != 0 || tables.is_stock(cell.colors)) && live.next.is_none() {
         let copies = Base::ALL.map(|base| tables.read(base.index()));
         if copies != *tables.map.stock() {
            live.next = Some(Box::new(copies));
         }
      }
   }
   let now = Instant::now();
   live.advance(cell, now, tables);
   if !live.busy()
      && let Some(at) = live.redraw
   {
      if now < at {
         wake_at(at);
      } else {
         live.redraw = None;
         let painted = Box::new(Base::ALL.map(|base| tables.read(base.index())));
         live.start(cell, painted, now, tables);
         crate::settings::repaint();
      }
   }
   let busy = live.busy();
   let now_pending = live.pending;
   BUSY.store(busy || live.redraw.is_some(), Ordering::Release);
   drop(live);
   if !busy {
      track_base(cell);
      WAKE_ON_RENDER.store(false, Ordering::Release);
   }
   if now_pending != pending {
      // Leaving Sunbird's settings offers the restart, and the Themes page
      // says why it is needed.
      if now_pending {
         phoenix_runtime::request_restart("Themes");
      } else {
         phoenix_runtime::cancel_restart("Themes");
      }
      crate::settings::refresh();
   }
}

impl Live {
   const fn new() -> Self {
      Self {
         step:    Step::Idle,
         next:    None,
         redraw:  None,
         pending: false,
         checked: false,
         interim: None,
      }
   }

   const fn busy(&self) -> bool {
      !matches!(self.step, Step::Idle) || self.next.is_some() || !self.checked
   }

   fn advance(&mut self, cell: Option<Cell>, now: Instant, tables: &Tables) {
      match std::mem::replace(&mut self.step, Step::Idle) {
         Step::Idle => {
            if let Some(painted) = self.next.take() {
               self.start(cell, painted, now, tables);
            }
         },
         Step::Away(pulse) => {
            if cell.is_some_and(|cell| cell.base != pulse.from) {
               // Back to the appearance the pulse started from, whatever the
               // system says now.
               appear(pulse.dark);
               let deadline = now + STEP;
               wake_by(deadline);
               self.step = Step::Back {
                  pulse: Pulse { deadline, ..pulse },
                  to:    pulse.from,
               };
            } else if now >= pulse.deadline {
               log::warn!(
                  "themes: Discord did not redraw, so the change shows as it redraws and fully \
                   after a restart"
               );
               appear(system_dark().unwrap_or(pulse.dark));
               self.pending = true;
               self.finish(&pulse, tables);
            } else {
               wake_by(pulse.deadline);
               self.step = Step::Away(pulse);
            }
         },
         Step::Settle { painted, until } => {
            match self.next.take() {
               Some(newer) => self.start(cell, newer, now, tables),
               None => self.pulse(cell, painted, now, until, tables),
            }
         },
         Step::Back { pulse, to } => {
            if cell.is_some_and(|cell| cell.base == to) {
               self.pending = false;
               if to != pulse.from && self.next.is_none() {
                  // Views rendered on `to` read `from`'s colors.
                  self.next = Some(pulse.painted.clone());
               }
               self.finish(&pulse, tables);
            } else if now >= pulse.deadline {
               log::warn!("themes: Discord did not redraw for the real appearance");
               self.pending = true;
               self.finish(&pulse, tables);
            } else {
               wake_by(pulse.deadline);
               self.step = Step::Back { pulse, to };
            }
         },
      }
      // Without the host's names the change waits for `names_loaded`, since
      // waking now would only find them missing again.
      if self.next.is_some() && matches!(self.step, Step::Idle) && host::table().is_some() {
         wake_by(now);
      }
   }

   fn start(&mut self, cell: Option<Cell>, painted: Box<Painted>, now: Instant, tables: &Tables) {
      write(tables, &painted);
      self.pulse(cell, painted, now, now + SETTLE, tables);
   }

   /// Sends the other appearance for tables already written.
   fn pulse(
      &mut self,
      cell: Option<Cell>,
      painted: Box<Painted>,
      now: Instant,
      settle: Instant,
      tables: &Tables,
   ) {
      // No cell yet means the guest has not read a table, so its first read
      // takes these.
      let Some(cell) = cell else {
         return;
      };
      // Without the system's appearance (iOS until UIKit answers), a plain
      // base says which one the guest shows, and the pulse returns to it.
      let held = |dark| plain(dark).index() == usize::from(cell.base);
      let Some(dark) =
         system_dark().or_else(|| [true, false].into_iter().find(|&dark| held(dark)))
      else {
         log::warn!("themes: the system appearance is unknown, so the change shows on restart");
         self.pending = true;
         return;
      };
      if usize::from(cell.base) != plain(dark).index() {
         if now < settle {
            wake_by(settle);
            self.step = Step::Settle {
               painted,
               until: settle,
            };
         } else {
            // The pulse would replace the user's theme with `plain(dark)`.
            let shown = Base::ALL
               .get(usize::from(cell.base))
               .map_or_else(|| format!("base {}", cell.base), |base| format!("{base:?}"));
            log::warn!(
               "themes: Discord shows {shown} where the system appearance gives {:?}, so the \
                change shows after a restart",
               plain(dark)
            );
            self.pending = true;
         }
         return;
      }
      match appear(!dark) {
         Sent::Queued => {},
         Sent::NotYet => {
            self.next = Some(painted);
            return;
         },
         Sent::Missing => {
            log::warn!(
               "themes: this build has no @appearance event or dark field, so the change shows \
                after a restart"
            );
            self.pending = true;
            return;
         },
      }
      copy_over(tables, cell.base);
      self.interim = Some(!dark);
      let deadline = now + STEP;
      wake_by(deadline);
      self.step = Step::Away(Pulse {
         from: cell.base,
         dark,
         painted,
         deadline,
      });
   }

   fn finish(&mut self, pulse: &Pulse, tables: &Tables) {
      write(tables, &pulse.painted);
      self.interim = None;
   }

   fn appeared(&mut self, now: Instant, tables: &Tables) {
      let pulse = match std::mem::replace(&mut self.step, Step::Idle) {
         Step::Away(pulse) | Step::Back { pulse, .. } => pulse,
         waiting => {
            self.step = waiting;
            return;
         },
      };
      self.next.get_or_insert_with(|| pulse.painted.clone());
      self.finish(&pulse, tables);
      wake_by(now);
   }
}

fn write(tables: &Tables, painted: &Painted) {
   // SAFETY: pulses run on the guest thread between its dispatches.
   unsafe { tables.write(painted) };
}

fn copy_over(tables: &Tables, from: u8) {
   // SAFETY: as in `write`.
   unsafe { tables.copy_over(usize::from(from)) };
}

/// Queues a host `@appearance` for the guest.
fn appear(dark: bool) -> Sent {
   let Some(table) = host::table() else {
      return Sent::NotYet;
   };
   let (Some(event), Some(key)) = (table.event(Event::Appearance), table.key(Field::Dark)) else {
      return Sent::Missing;
   };
   let mut frame = HostCall {
      module: 0,
      method: event,
      args:   Value::Obj(vec![(key, Value::Bool(dark))]),
      body:   Vec::new(),
   }
   .encode();
   // A host event is laid out like a call, with kind 3.
   if let Some(kind) = frame.first_mut() {
      *kind = 3;
   }
   crate::bridge::defer_here(frame);
   Sent::Queued
}

/// The system appearance, when Sunbird can tell.
fn system_dark() -> Option<bool> {
   #[cfg(target_os = "android")]
   if let Some(dark) = night_mode() {
      keep(dark);
      return Some(dark);
   }
   // The answer lands after this returns, so the next call has it.
   #[cfg(target_os = "ios")]
   ask_ios();
   match APPEARANCE.load(Ordering::Relaxed) {
      1 => Some(true),
      2 => Some(false),
      _ => None,
   }
}

/// Reads the screen's interface style on the main queue, where `UIKit`'s
/// traits are valid. The screen's, since a window's follows any style the app
/// overrides it with.
#[cfg(target_os = "ios")]
fn ask_ios() {
   use std::{
      ffi::c_void,
      ptr,
   };

   use crate::{
      bridge::ios::{
         _dispatch_main_q,
         dispatch_async_f,
      },
      objc::{
         Id,
         class,
         objc_autoreleasePoolPop,
         objc_autoreleasePoolPush,
         send,
      },
   };

   extern "C" fn read(_: *mut c_void) {
      // SAFETY: popped below on the same thread.
      let pool = unsafe { objc_autoreleasePoolPush() };
      // A message to nil answers nil or 0, so a missing UIKit reads as
      // unspecified.
      let screen = send!(class(c"UIScreen"), "mainScreen"; Id);
      let traits = send!(screen, "traitCollection"; Id);
      let style = send!(traits, "userInterfaceStyle"; isize);
      // SAFETY: the pool pushed above.
      unsafe { objc_autoreleasePoolPop(pool) };
      // `UIUserInterfaceStyleLight` and `UIUserInterfaceStyleDark`.
      match style {
         1 => keep(false),
         2 => keep(true),
         _ => {},
      }
   }

   // SAFETY: the main queue lives as long as the process, and `read` takes no
   // context.
   unsafe { dispatch_async_f(&raw const _dispatch_main_q, ptr::null_mut(), read) };
}

/// Has the guest dispatch again by `at`, whether it renders or not.
fn wake_by(at: Instant) {
   WAKE_ON_RENDER.store(true, Ordering::Release);
   wake_at(at);
}

/// Whether Android's configuration is in night mode, which the host gives the
/// guest as `dark`: in `DeviceInfo.constants` at start and in `@appearance`
/// on each change, so Sunbird sees no event before the first change.
#[cfg(target_os = "android")]
fn night_mode() -> Option<bool> {
   use std::ptr;

   use crate::jvm::{
      self,
      Class,
      class,
      jni,
      signature,
   };

   const RESOURCES: Class = class!(android::content::res::Resources);
   const CONFIGURATION: Class = class!(android::content::res::Configuration);
   /// `Configuration.UI_MODE_NIGHT_MASK` and `UI_MODE_NIGHT_YES`.
   const NIGHT_MASK: i32 = 0x30;
   const NIGHT_YES: i32 = 0x20;

   let env = jvm::env()?;
   // SAFETY: `env` is this thread's, every local reference is made inside
   // the frame popped below, and each call's exception is cleared and its
   // result checked before it is used.
   unsafe {
      if jni!(env, PushLocalFrame, 8) != 0 {
         jvm::clear_exception(env);
         return None;
      }
      let mode = (|| {
         let app = crate::install::application(env).ok()?;
         let get = jvm::method(
            env,
            jni!(env, GetObjectClass, app),
            c"getResources",
            signature!(() -> RESOURCES),
         )
         .ok()?;
         let resources = jni!(env, CallObjectMethodA, app, get, ptr::null());
         if jvm::clear_exception(env) || resources.is_null() {
            return None;
         }
         let get = jvm::method(
            env,
            jni!(env, GetObjectClass, resources),
            c"getConfiguration",
            signature!(() -> CONFIGURATION),
         )
         .ok()?;
         let configuration = jni!(env, CallObjectMethodA, resources, get, ptr::null());
         if jvm::clear_exception(env) || configuration.is_null() {
            return None;
         }
         let field = jni!(
            env,
            GetFieldID,
            jni!(env, GetObjectClass, configuration),
            c"uiMode".as_ptr(),
            c"I".as_ptr()
         );
         if field.is_null() {
            jvm::clear_exception(env);
            return None;
         }
         Some(jni!(env, GetIntField, configuration, field))
      })();
      jni!(env, PopLocalFrame, ptr::null_mut());
      mode.map(|mode| mode & NIGHT_MASK == NIGHT_YES)
   }
}

/// Wakes the guest at `at` from one long-lived thread, so a step that sees
/// no render still ends.
fn wake_at(at: Instant) {
   static TIMER: OnceLock<Option<mpsc::Sender<Instant>>> = OnceLock::new();
   let timer = TIMER.get_or_init(|| {
      let (send, deadlines) = mpsc::channel::<Instant>();
      let spawned = thread::Builder::new()
         .name("theme-timer".to_owned())
         .spawn(move || {
            let mut due: Option<Instant> = None;
            loop {
               let next = match due {
                  None => deadlines.recv().ok(),
                  Some(at) => {
                     match deadlines.recv_timeout(at.saturating_duration_since(Instant::now())) {
                        Ok(next) => Some(next),
                        Err(RecvTimeoutError::Timeout) => {
                           due = None;
                           crate::bridge::wake();
                           continue;
                        },
                        Err(RecvTimeoutError::Disconnected) => None,
                     }
                  },
               };
               let Some(next) = next else {
                  return;
               };
               due = Some(due.map_or(next, |due| due.min(next)));
            }
         });
      spawned.ok().map(|_| send)
   });
   if let Some(timer) = timer {
      let _ = timer.send(at);
   }
}

/// The guest asked the host for a new theme, so its cell may name a new base
/// by the next dispatch.
pub fn look_again() {
   BUSY.store(true, Ordering::Release);
}

/// The base the guest shows, once it has read a table.
pub fn base() -> Option<Base> {
   Base::ALL
      .get(usize::from(BASE.load(Ordering::Acquire)))
      .copied()
}

/// The guest restarted in place, so the screen shows the tables in full.
#[cfg(target_os = "ios")]
pub fn restarted() {
   live().pending = false;
}

/// Whether a change waits on a restart to show fully.
pub fn needs_restart() -> bool {
   live().pending
}
