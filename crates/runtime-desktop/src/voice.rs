//! Mute, deafen and leave voice through Discord's own buttons' functions
//! ([`phoenix_sigs::locate::voice_controls`]).

use std::{
   ffi::c_void,
   sync::{
      Arc,
      OnceLock,
      atomic::{
         AtomicBool,
         Ordering,
      },
      mpsc,
   },
   time::Duration,
};

use phoenix_runtime::{
   VoiceAction,
   discord::DiscordError,
};
use phoenix_sigs::locate::voice_controls::{
   LEAVE_LABEL,
   VoiceControls,
};

static CONTROLS: OnceLock<VoiceControls> = OnceLock::new();

/// The `source` Discord's own Mute and Deafen buttons pass.
const SOURCE: u8 = 8;
/// How long a caller waits for the UI thread to start the task, as Mark As
/// Read does.
const WAIT: Duration = Duration::from_secs(5);

pub fn install(ix: &crate::located::LazyIndex<'_>) {
   match crate::located::VOICE_CONTROLS.get(ix) {
      Ok(found) => drop(CONTROLS.set(found)),
      Err(err) => log::warn!("voice controls: {err}"),
   }
}

/// Runs `action` on Discord's UI thread, as its button would.
pub fn run(action: VoiceAction) -> Result<(), DiscordError> {
   if let VoiceAction::Join(channel) = action {
      #[cfg(all(windows, x86_desktop))]
      return crate::voice_join::join(channel.get());
      #[cfg(not(all(windows, x86_desktop)))]
      {
         let _ = channel;
         return Err(DiscordError::NotInBuild { what: "the voice channel join" });
      }
   }
   let found = *CONTROLS.get().ok_or(DiscordError::NotInBuild {
      what: "the voice controls",
   })?;
   with_app(move |app| {
      // SAFETY: located functions taking `(source, cx: &mut App)` or
      // `(cx, label, len)`, called with the live App inside an update.
      unsafe {
         match action {
            VoiceAction::ToggleMute | VoiceAction::ToggleDeafen => {
               let entry = if action == VoiceAction::ToggleMute {
                  found.toggle_mute
               } else {
                  found.toggle_deafen
               };
               let toggle: extern "C" fn(u8, *mut c_void) = std::mem::transmute(entry);
               toggle(SOURCE, app);
            },
            VoiceAction::Join(_) => {},
            VoiceAction::Leave => {
               let leave: extern "C" fn(*mut c_void, *const u8, usize) =
                  std::mem::transmute(found.leave);
               leave(app, LEAVE_LABEL.as_ptr(), LEAVE_LABEL.len());
            },
         }
      }
      Ok(())
   })
}

pub fn with_app(
   run: impl FnOnce(*mut c_void) -> Result<(), DiscordError> + Send + 'static,
) -> Result<(), DiscordError> {
   // The task claims this to start and a caller giving up claims it to cancel,
   // so exactly one of them wins.
   let claimed = Arc::new(AtomicBool::new(false));
   let (done, ran) = mpsc::channel();
   let started = Arc::clone(&claimed);
   let task = Box::new(move |app: *mut c_void| {
      if started.swap(true, Ordering::AcqRel) {
         return;
      }
      let _ = done.send(run(app));
   });
   if !crate::redraw::with_app(task) {
      return Err(DiscordError::NoWindow);
   }
   // A task the queue drops unrun drops `done`. Only starting has a deadline:
   // a started task runs to the end, so the call waits for that.
   match ran.recv_timeout(WAIT) {
      Ok(result) => result,
      Err(_) if claimed.swap(true, Ordering::AcqRel) => {
         ran.recv().unwrap_or(Err(DiscordError::NoWindow))
      },
      Err(_) => Err(DiscordError::NoWindow),
   }
}
