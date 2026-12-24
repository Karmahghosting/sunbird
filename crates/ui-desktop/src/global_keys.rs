//! Keys pressed in any app, for plugin shortcuts that fire while Discord is in
//! the background or a game is fullscreen.
//!
//! A `WH_KEYBOARD_LL` hook runs on its own thread, which must pump messages for
//! Windows to call it. It is set only while [`watch`] is on, or a key the
//! handler took is still down, since every key press on the system waits on
//! it. It passes each key on unless the handler takes it, and then also takes
//! that key's repeats and release. While Discord's window is focused the hook
//! sees none of its keys (measured on 2.0.100825), so [`window_key`] takes
//! them from that window's queue instead.

use std::{
   ffi::c_void,
   mem::MaybeUninit,
   ptr,
   sync::{
      Mutex,
      MutexGuard,
      OnceLock,
      PoisonError,
      atomic::{
         AtomicU64,
         Ordering,
      },
      mpsc,
   },
   thread,
};

use crate::windows::Msg;

const WH_KEYBOARD_LL: i32 = 13;
const HC_ACTION: i32 = 0;
const WM_QUIT: u32 = 0x0012;
const WM_KEYDOWN: usize = 0x0100;
const WM_KEYUP: usize = 0x0101;
const WM_SYSKEYDOWN: usize = 0x0104;
const WM_SYSKEYUP: usize = 0x0105;
const PM_NOREMOVE: u32 = 0;
const MAPVK_VK_TO_CHAR: u32 = 2;

const VK_SHIFT: i32 = 0x10;
const VK_CONTROL: i32 = 0x11;
const VK_MENU: i32 = 0x12;
const VK_LCONTROL: i32 = 0xA2;
const VK_RCONTROL: i32 = 0xA3;
const VK_LMENU: i32 = 0xA4;
const VK_RMENU: i32 = 0xA5;
const VK_LWIN: i32 = 0x5B;
const VK_RWIN: i32 = 0x5C;

/// A key pressed in any app, by its name on a US layout's key or the character
/// the user's layout gives it, with the modifiers held.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Press {
   pub key:   String,
   pub ctrl:  bool,
   pub shift: bool,
   pub alt:   bool,
}

type HookProc = unsafe extern "system" fn(i32, usize, isize) -> isize;

#[link(name = "user32")]
unsafe extern "system" {
   fn SetWindowsHookExW(id: i32, proc: HookProc, module: *mut c_void, thread: u32) -> *mut c_void;
   fn UnhookWindowsHookEx(hook: *mut c_void) -> i32;
   fn CallNextHookEx(hook: *mut c_void, code: i32, wparam: usize, lparam: isize) -> isize;
   fn GetMessageW(msg: *mut Msg, hwnd: *mut c_void, min: u32, max: u32) -> i32;
   fn PeekMessageW(msg: *mut Msg, hwnd: *mut c_void, min: u32, max: u32, remove: u32) -> i32;
   fn PostThreadMessageW(thread: u32, message: u32, wparam: usize, lparam: isize) -> i32;
   fn GetAsyncKeyState(vk: i32) -> i16;
   fn GetKeyState(vk: i32) -> i16;
   fn MapVirtualKeyW(code: u32, map: u32) -> u32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
   fn GetCurrentThreadId() -> u32;
   fn GetTickCount() -> u32;
   fn GetModuleHandleW(name: *const u16) -> *mut c_void;
}

static HANDLER: OnceLock<fn(&Press) -> bool> = OnceLock::new();
/// Every key message is handled under this lock, and the hook is set and
/// removed under it, so a message an old hook still handles can't change a
/// newer hook's keys.
static STATE: Mutex<State> = Mutex::new(State {
   hook:   0,
   wanted: false,
   down:   [false; 256],
   taken:  [false; 256],
   since:  [0; 256],
});
/// The hook's last key press, as its time above its virtual key code, which
/// Discord's window queue sees again with the same time when the hook saw it.
static HOOKED: AtomicU64 = AtomicU64::new(0);

struct State {
   /// The hook thread's id, 0 while no hook is set.
   hook:   u32,
   /// Whether [`watch`] is on. The hook stays while a taken key is down.
   wanted: bool,
   /// Keys whose press reached the handler and that are still down, so
   /// their repeats don't fire again.
   down:   [bool; 256],
   /// Keys of `down` the handler took, whose repeats and release no app gets
   /// either.
   taken:  [bool; 256],
   /// When each key of `down` went down, in the tick count key messages carry.
   since:  [u32; 256],
}

impl State {
   /// Asks the hook thread to remove its hook and end.
   fn unhook(&mut self) {
      // SAFETY: posts to the hook thread's queue, which `run` made before it
      // sent its id.
      unsafe { PostThreadMessageW(self.hook, WM_QUIT, 0, 0) };
      self.hook = 0;
      self.down = [false; 256];
      self.taken = [false; 256];
   }
}

fn state() -> MutexGuard<'static, State> {
   STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Sets what sees each key press while [`watch`] is on. It runs on the hook's
/// thread, which Windows waits on for every key, so it must return at once:
/// true takes the key from the focused app.
pub fn set_handler(handler: fn(&Press) -> bool) {
   let _ = HANDLER.set(handler);
}

/// Windows refused the hook, so no key reaches the handler.
#[derive(Debug)]
pub struct Unhooked;

/// Sets the hook when `on`, and otherwise removes it once no key the handler
/// took is down. A refused hook is tried again on the next call.
pub fn watch(on: bool) -> Result<(), Unhooked> {
   let mut state = state();
   state.wanted = on;
   if !on {
      if state.hook != 0 && !state.taken.contains(&true) {
         state.unhook();
      }
      return Ok(());
   }
   if state.hook != 0 {
      return Ok(());
   }
   // The new hook's keys wait on this lock until it is noted.
   let (tx, rx) = mpsc::channel();
   let spawned = thread::Builder::new()
      .name("sunbird-global-keys".to_owned())
      .spawn(move || run(&tx));
   let id = if spawned.is_ok() {
      rx.recv().unwrap_or(0)
   } else {
      0
   };
   if id == 0 {
      state.wanted = false;
      return Err(Unhooked);
   }
   // A key let go while no hook was set never cleared its state, and one
   // held from before the hook counts as down, so its repeats and release
   // reach the app that saw it pressed instead of reading as a new press.
   state.down = held();
   state.taken = [false; 256];
   // SAFETY: reads the system's tick count.
   state.since = [unsafe { GetTickCount() }; 256];
   state.hook = id;
   drop(state);
   Ok(())
}

/// The keys held now.
fn held() -> [bool; 256] {
   let mut keys = [false; 256];
   for code in 1..=u8::MAX {
      // SAFETY: reads the system's key state.
      if unsafe { GetAsyncKeyState(i32::from(code)) } < 0 {
         keys[usize::from(code)] = true;
      }
   }
   keys
}

/// Sets the hook and pumps this thread's messages until [`watch`] posts
/// `WM_QUIT`, sending the thread's id once the hook is set, or 0.
fn run(started: &mpsc::Sender<u32>) {
   let mut msg = MaybeUninit::<Msg>::uninit();
   let msg = msg.as_mut_ptr();
   // SAFETY: a low-level hook takes any module of this process, and the
   // calls only touch this thread's own queue and write `msg`.
   unsafe {
      // Makes the queue `watch` posts `WM_QUIT` to. Pumping it once the hook
      // is set would run `key_hook`, which waits on the state `watch` holds
      // until this thread sends its id.
      PeekMessageW(msg, ptr::null_mut(), 0, 0, PM_NOREMOVE);
      let hook = SetWindowsHookExW(WH_KEYBOARD_LL, key_hook, GetModuleHandleW(ptr::null()), 0);
      if hook.is_null() {
         log::warn!("global keys: SetWindowsHookExW failed");
         let _ = started.send(0);
         return;
      }
      let _ = started.send(GetCurrentThreadId());
      while GetMessageW(msg, ptr::null_mut(), 0, 0) > 0 {}
      UnhookWindowsHookEx(hook);
   }
}

unsafe extern "system" fn key_hook(code: i32, wparam: usize, lparam: isize) -> isize {
   if code == HC_ACTION && lparam != 0 {
      // SAFETY: for `WH_KEYBOARD_LL`, `lparam` is the key's
      // `KBDLLHOOKSTRUCT`: its virtual key code, scan code, flags and time.
      let [vk, _, _, time] = unsafe { *(lparam as *const [u32; 4]) };
      let mut state = state();
      // SAFETY: reads this thread's id.
      if state.hook == unsafe { GetCurrentThreadId() } {
         if matches!(wparam, WM_KEYDOWN | WM_SYSKEYDOWN) {
            HOOKED.store(u64::from(time) << 32 | u64::from(vk), Ordering::Relaxed);
         }
         // The hook runs before the key reaches anyone, so the keyboard's
         // state now is its state then.
         // SAFETY: reads the system's key state.
         let taken = take(
            &mut state,
            wparam,
            vk,
            time,
            |held| unsafe { GetAsyncKeyState(held) } < 0,
         );
         drop(state);
         if taken {
            return 1;
         }
      }
   }
   // SAFETY: passes the key on to the next hook.
   unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) }
}

/// Whether the handler takes the key message Discord's window thread takes
/// from its queue, for a key the hook did not see.
#[must_use]
pub fn window_key(message: u32, wparam: usize, time: u32) -> bool {
   let Ok(vk) = u32::try_from(wparam) else {
      return false;
   };
   let kind = message as usize;
   let press = matches!(kind, WM_KEYDOWN | WM_SYSKEYDOWN);
   let mut state = state();
   if state.hook == 0
      || (press && HOOKED.load(Ordering::Relaxed) == u64::from(time) << 32 | u64::from(vk))
   {
      return false;
   }
   // The window can take the key from its queue after its modifiers came up,
   // and its thread's key state is the one that goes with the message.
   // SAFETY: reads the calling window thread's key state.
   let taken = take(
      &mut state,
      kind,
      vk,
      time,
      |held| unsafe { GetKeyState(held) } < 0,
   );
   drop(state);
   taken
}

/// Whether the handler takes key `vk`'s `message`, sent at tick `time`, with
/// `down` telling which keys were held at the time.
fn take(state: &mut State, message: usize, vk: u32, time: u32, down: impl Fn(i32) -> bool) -> bool {
   let Ok(code) = u8::try_from(vk) else {
      return false;
   };
   match message {
      WM_KEYUP | WM_SYSKEYUP => {
         // Discord's window can drain a release of an earlier press after
         // the hook saw the key go down again, and that press is still held.
         if state.down[usize::from(code)]
            && time
               .wrapping_sub(state.since[usize::from(code)])
               .cast_signed()
               < 0
         {
            return false;
         }
         let taken = state.taken[usize::from(code)];
         state.down[usize::from(code)] = false;
         state.taken[usize::from(code)] = false;
         // The hook outlived `watch` only for this key's release.
         if taken && !state.wanted && !state.taken.contains(&true) {
            state.unhook();
         }
         taken
      },
      WM_KEYDOWN | WM_SYSKEYDOWN => {
         // Windows repeats a held key's press.
         if state.down[usize::from(code)] {
            return state.taken[usize::from(code)];
         }
         // A press the handler can't see still counts as down, so its
         // repeats stay ignored once the key that hid it comes up.
         let taken = press(vk, down)
            .is_some_and(|press| HANDLER.get().is_some_and(|handler| handler(&press)));
         state.down[usize::from(code)] = true;
         state.taken[usize::from(code)] = taken;
         state.since[usize::from(code)] = time;
         taken
      },
      _ => false,
   }
}

/// `vk` with the modifiers held, or `None` for a modifier itself, a key with
/// no name, or a key typed with `AltGr` or held with Windows, which a shortcut
/// can't hold, so it would stand for the key alone.
fn press(vk: u32, down: impl Fn(i32) -> bool) -> Option<Press> {
   // AltGr arrives as left Ctrl plus right Alt and types a character.
   if down(VK_LCONTROL) && down(VK_RMENU) && !down(VK_RCONTROL) && !down(VK_LMENU) {
      return None;
   }
   if down(VK_LWIN) || down(VK_RWIN) {
      return None;
   }
   Some(Press {
      key:   key_name(vk)?,
      ctrl:  down(VK_CONTROL),
      shift: down(VK_SHIFT),
      alt:   down(VK_MENU),
   })
}

/// Key names [`key_name`] gives.
const NAMED: &[(u32, &str)] = &[
   (0x08, "backspace"),
   (0x09, "tab"),
   (0x0D, "enter"),
   (0x13, "pause"),
   (0x1B, "escape"),
   (0x20, "space"),
   (0x21, "pageup"),
   (0x22, "pagedown"),
   (0x23, "end"),
   (0x24, "home"),
   (0x25, "left"),
   (0x26, "up"),
   (0x27, "right"),
   (0x28, "down"),
   (0x2C, "printscreen"),
   (0x2D, "insert"),
   (0x2E, "delete"),
   (0x6A, "numpad*"),
   (0x6B, "numpad+"),
   (0x6D, "numpad-"),
   (0x6E, "numpad."),
   (0x6F, "numpad/"),
   (0x91, "scrolllock"),
];

/// Whether a press can come with key `name`: one a key code is named, or a
/// character some layout's punctuation key types.
#[must_use]
pub fn is_key_name(name: &str) -> bool {
   let numbered = |prefix: &str, range: std::ops::RangeInclusive<u32>| {
      name
         .strip_prefix(prefix)
         // `parse` takes a sign too, and the hook never names a key `f+1`.
         .filter(|number| number.bytes().all(|byte| byte.is_ascii_digit()))
         .filter(|number| !number.starts_with('0') || *number == "0")
         .and_then(|number| number.parse::<u32>().ok())
         .is_some_and(|number| range.contains(&number))
   };
   let mut chars = name.chars();
   let single = match (chars.next(), chars.next()) {
      (Some(key), None) => !key.is_control() && !key.is_whitespace() && !key.is_uppercase(),
      _ => false,
   };
   single
      || NAMED.iter().any(|&(_, key)| key == name)
      || numbered("f", 1..=24)
      || numbered("numpad", 0..=9)
}

fn key_name(vk: u32) -> Option<String> {
   match vk {
      0x30..=0x39 | 0x41..=0x5A => {
         char::from_u32(vk).map(|key| key.to_ascii_lowercase().to_string())
      },
      0x60..=0x69 => Some(format!("numpad{}", vk - 0x60)),
      0x70..=0x87 => Some(format!("f{}", vk - 0x6F)),
      // Punctuation, which differs by layout.
      0xBA..=0xC0 | 0xDB..=0xDF | 0xE2 => {
         // SAFETY: a pure lookup in the active layout. The top bit marks a
         // dead key.
         let unit = unsafe { MapVirtualKeyW(vk, MAPVK_VK_TO_CHAR) } & 0xFFFF;
         char::from_u32(unit)
            .filter(|key| !key.is_control())
            .map(|key| key.to_lowercase().to_string())
      },
      _ => {
         NAMED
            .iter()
            .find(|(code, _)| *code == vk)
            .map(|(_, name)| (*name).to_owned())
      },
   }
}

#[cfg(test)]
mod tests {
   use std::sync::{
      Mutex,
      MutexGuard,
      PoisonError,
      atomic::{
         AtomicUsize,
         Ordering,
      },
   };

   use super::{
      HOOKED,
      Press,
      State,
      VK_CONTROL,
      VK_LCONTROL,
      VK_LWIN,
      VK_MENU,
      VK_RMENU,
      VK_SHIFT,
      WM_KEYDOWN,
      WM_KEYUP,
      is_key_name,
      key_name,
      press,
      set_handler,
      state,
      take,
      window_key,
   };

   const VK_A: u32 = 0x41;
   const VK_B: u32 = 0x42;
   const VK_X: u32 = 0x58;
   const DOWN: u32 = 0x0100;
   const UP: u32 = 0x0101;

   static CALLS: AtomicUsize = AtomicUsize::new(0);
   /// Held by the tests that count [`CALLS`] or set [`STATE`](super::STATE).
   static SERIAL: Mutex<()> = Mutex::new(());

   fn serial() -> MutexGuard<'static, ()> {
      SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
   }

   /// Counts presses and takes X, as a recording would.
   fn handler(pressed: &Press) -> bool {
      CALLS.fetch_add(1, Ordering::Relaxed);
      pressed.key == "x"
   }

   fn none(_: i32) -> bool {
      false
   }

   /// A hook that `watch` wants, on no real thread.
   fn hooked() -> State {
      State {
         hook:   u32::MAX,
         wanted: true,
         down:   [false; 256],
         taken:  [false; 256],
         since:  [0; 256],
      }
   }

   #[test]
   fn knows_the_names_it_gives() {
      for name in [
         "a", "7", "f1", "f24", "numpad0", "numpad+", "space", "ж", ";",
      ] {
         assert!(is_key_name(name), "{name}");
      }
      for name in [
         "f0", "f25", "f01", "f+1", "numpad+0", "numpad10", "ab", "", " ", "A", "shift",
      ] {
         assert!(!is_key_name(name), "{name}");
      }
      // Punctuation keys ask the layout, which the test leaves out.
      for vk in (0..=0xFF).filter(|vk| !matches!(vk, 0xBA..=0xC0 | 0xDB..=0xDF | 0xE2)) {
         if let Some(name) = key_name(vk) {
            assert!(is_key_name(&name), "{name}");
         }
      }
   }

   #[test]
   fn reads_modifiers() {
      let held = |keys: &'static [i32]| move |vk: i32| keys.contains(&vk);
      let pressed = press(VK_A, held(&[VK_CONTROL, VK_LCONTROL, VK_SHIFT])).unwrap();
      assert_eq!(pressed, Press {
         key:   "a".to_owned(),
         ctrl:  true,
         shift: true,
         alt:   false,
      });
      // AltGr: left Ctrl with right Alt.
      assert!(press(VK_A, held(&[VK_CONTROL, VK_LCONTROL, VK_MENU, VK_RMENU])).is_none());
      assert!(press(VK_A, held(&[VK_LWIN])).is_none());
      assert!(press(VK_SHIFT as u32, none).is_none());
   }

   #[test]
   fn fires_once_per_press() {
      let _serial = serial();
      set_handler(handler);
      let calls = || CALLS.load(Ordering::Relaxed);
      let mut keys = hooked();
      let down = |keys: &mut State, vk| take(keys, WM_KEYDOWN, vk, 0, none);
      let up = |keys: &mut State, vk| take(keys, WM_KEYUP, vk, 0, none);

      let before = calls();
      assert!(!down(&mut keys, VK_A));
      // Repeats of a held key.
      assert!(!down(&mut keys, VK_A));
      assert!(!down(&mut keys, VK_A));
      assert_eq!(calls(), before + 1);
      // Another key pressed while A is held leaves A held.
      assert!(!down(&mut keys, VK_B));
      assert!(!down(&mut keys, VK_A));
      assert_eq!(calls(), before + 2);
      assert!(!up(&mut keys, VK_B));
      assert!(!up(&mut keys, VK_A));
      assert!(!down(&mut keys, VK_A));
      assert_eq!(calls(), before + 3);
      assert!(!up(&mut keys, VK_A));

      // A taken key stays taken while it repeats, and so is its release.
      assert!(down(&mut keys, VK_X));
      assert!(!down(&mut keys, VK_A));
      assert!(down(&mut keys, VK_X));
      assert_eq!(calls(), before + 5);
      assert!(up(&mut keys, VK_X));
      assert!(!up(&mut keys, VK_A));
   }

   #[test]
   fn ignores_a_release_older_than_the_press() {
      let _serial = serial();
      set_handler(handler);
      let calls = || CALLS.load(Ordering::Relaxed);
      let mut keys = hooked();
      let before = calls();
      assert!(!take(&mut keys, WM_KEYDOWN, VK_A, 10, none));
      assert!(!take(&mut keys, WM_KEYUP, VK_A, 20, none));
      assert!(!take(&mut keys, WM_KEYDOWN, VK_A, 30, none));
      // Discord's window drains the first press's release only now.
      assert!(!take(&mut keys, WM_KEYUP, VK_A, 20, none));
      assert!(!take(&mut keys, WM_KEYDOWN, VK_A, 40, none));
      assert_eq!(calls(), before + 2);
      assert!(!take(&mut keys, WM_KEYUP, VK_A, 50, none));
      assert!(!take(&mut keys, WM_KEYDOWN, VK_A, 60, none));
      assert_eq!(calls(), before + 3);
   }

   #[test]
   fn holds_a_key_pressed_with_windows() {
      let _serial = serial();
      set_handler(handler);
      let calls = || CALLS.load(Ordering::Relaxed);
      let mut keys = hooked();
      let before = calls();
      let win = |vk: i32| vk == VK_LWIN;
      assert!(!take(&mut keys, WM_KEYDOWN, VK_X, 0, win));
      // Windows comes up first, and X keeps repeating.
      assert!(!take(&mut keys, WM_KEYDOWN, VK_X, 0, none));
      assert_eq!(calls(), before);
      assert!(!take(&mut keys, WM_KEYUP, VK_X, 0, none));
      assert!(take(&mut keys, WM_KEYDOWN, VK_X, 0, none));
      assert_eq!(calls(), before + 1);
   }

   #[test]
   fn keeps_the_hook_for_a_taken_keys_release() {
      let _serial = serial();
      set_handler(handler);
      let mut keys = hooked();
      assert!(take(&mut keys, WM_KEYDOWN, VK_X, 0, none));
      // The recording ended while X is still down.
      keys.wanted = false;
      assert!(take(&mut keys, WM_KEYDOWN, VK_X, 0, none));
      assert_ne!(keys.hook, 0);
      // The test's hook has no thread, so the quit it posts goes nowhere.
      assert!(take(&mut keys, WM_KEYUP, VK_X, 0, none));
      assert_eq!(keys.hook, 0);
   }

   #[test]
   fn takes_from_discords_window_only_what_the_hook_missed() {
      let _serial = serial();
      set_handler(handler);
      let calls = || CALLS.load(Ordering::Relaxed);
      *state() = hooked();
      let before = calls();
      // A press the hook saw reaches Discord's window with the same time.
      HOOKED.store(7 << 32 | u64::from(VK_A), Ordering::Relaxed);
      assert!(!window_key(DOWN, VK_A as usize, 7));
      assert_eq!(calls(), before);
      assert!(!window_key(DOWN, VK_A as usize, 8));
      assert_eq!(calls(), before + 1);
      assert!(!window_key(UP, VK_A as usize, 9));
      state().hook = 0;
      assert!(!window_key(DOWN, VK_A as usize, 10));
      assert_eq!(calls(), before + 1);
   }
}
