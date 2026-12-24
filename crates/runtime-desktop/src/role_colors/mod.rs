//! Role colors for names outside messages. Only the UI-specific adapters touch
//! native views. Cache queries run on one worker, never in a paint callback.

use std::{
   collections::HashMap,
   sync::{
      LazyLock,
      Mutex,
      PoisonError,
      atomic::{
         AtomicU8,
         Ordering,
      },
      mpsc::{
         self,
         SyncSender,
      },
   },
   time::{
      Duration,
      Instant,
   },
};

use phoenix_hook::image::Image;
use phoenix_runtime::{
   RoleColorPlace,
   markup::Server,
   store::{
      self,
      RoleColor,
   },
};

#[cfg(windows)]
mod composer;
mod dialogs;
mod member_list;
mod mentions;
mod voice;

static SHOWN: AtomicU8 = AtomicU8::new(0);

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   mentions::install(image, ix);
   // Linux builds the pill inline without the separate Windows tooltip.
   #[cfg(windows)]
   composer::install(image, ix);
   member_list::install(image, ix);
   voice::install(image, ix);
   dialogs::install(image, ix);
}

pub fn ready(place: RoleColorPlace) -> bool {
   match place {
      RoleColorPlace::Mentions => mentions::ready(),
      RoleColorPlace::MemberList => member_list::ready(),
      RoleColorPlace::VoiceUsers => voice::ready(),
      RoleColorPlace::Reactors => dialogs::REACTORS.ready(),
      RoleColorPlace::PollVoters => dialogs::VOTERS.ready(),
   }
}

pub fn show(places: impl Iterator<Item = RoleColorPlace>) {
   let shown = places.fold(0, |shown, place| shown | bit(place));
   let changed = SHOWN.swap(shown, Ordering::AcqRel) ^ shown;
   if changed & bit(RoleColorPlace::MemberList) != 0 {
      crate::mana_theme::repaint();
   }
   if shown == 0 && changed != 0 {
      COLORS.lock().unwrap_or_else(PoisonError::into_inner).clear();
   }
   if changed != 0 {
      crate::mana_theme::request_apply();
      crate::accessories::invalidate_discord_windows();
   }
}

pub fn active() -> bool {
   SHOWN.load(Ordering::Acquire) != 0
}

const fn bit(place: RoleColorPlace) -> u8 {
   1 << place as u8
}

fn shows(place: RoleColorPlace) -> bool {
   SHOWN.load(Ordering::Acquire) & bit(place) != 0
}

pub fn reads_rows() -> bool {
   shows(RoleColorPlace::Mentions)
}

/// Node text takes RGBA, but mention pills take a role RGB.
fn text(color: RoleColor, message: Option<u64>) -> u32 {
   let opaque = |rgb: u32| phoenix_themes::Color::from_rgba_u32(rgb << 8 | 0xFF);
   let stops = color.stops.map(|stop| stop.map(opaque));
   crate::elements::gradient::text(opaque(color.primary), stops, message)
}

fn mention(color: RoleColor, message: u64) -> u32 {
   text(color, Some(message)) >> 8
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Label {
   Role(u64, u64),
   Member(u64, u64),
   /// The guild of a mention comes from its enclosing message.
   Mention(u64, u64),
}

fn member_color(guild: u64, user: u64) -> Option<u32> {
   Label::Member(guild, user).color().map(|color| text(color, None))
}

struct Entry {
   rgb:     Option<RoleColor>,
   checked: Option<Instant>,
}

static COLORS: LazyLock<Mutex<HashMap<Label, Entry>>> = LazyLock::new(Mutex::default);
static WORK: LazyLock<SyncSender<Label>> = LazyLock::new(|| {
   let (tx, rx) = mpsc::sync_channel::<Label>(512);
   std::thread::spawn(move || {
      while let Ok(first) = rx.recv() {
         let mut redraw = false;
         let mut headers = false;
         let database = phoenix_runtime::state().and_then(|s| store::database(&s.files_dir()).ok());
         for label in std::iter::once(first).chain(rx.try_iter().take(63)) {
            let rgb = database.as_deref().and_then(|db| label.lookup(db));
            let mut colors = COLORS.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = colors.get_mut(&label) {
               if entry.rgb != rgb {
                  headers |= matches!(label, Label::Role(..));
                  redraw = true;
               }
               entry.rgb = rgb;
               entry.checked = Some(Instant::now());
            }
         }
         if headers {
            crate::mana_theme::repaint();
         }
         if redraw {
            crate::accessories::invalidate_discord_windows();
         }
      }
   });
   tx
});

impl Label {
   fn color(self) -> Option<RoleColor> {
      let mut colors = COLORS.lock().unwrap_or_else(PoisonError::into_inner);
      if let Some(entry) = colors.get_mut(&self) {
         if entry
            .checked
            .is_some_and(|at| at.elapsed() >= Duration::from_secs(5))
            && WORK.try_send(self).is_ok()
         {
            entry.checked = None;
         }
         return entry.rgb;
      }
      if colors.len() >= 2048 {
         colors.retain(|_, entry| entry.checked.is_none());
      }
      if WORK.try_send(self).is_ok() {
         colors.insert(self, Entry {
            rgb:     None,
            checked: None,
         });
      }
      None
   }

   fn lookup(self, db: &std::path::Path) -> Option<RoleColor> {
      let (guild, id, role) = match self {
         Self::Role(guild, role) => (guild, role, true),
         Self::Member(guild, user) => (guild, user, false),
         Self::Mention(message, user) => {
            let Server::In(guild) = crate::markup::live_server(message)? else {
               return None;
            };
            (guild, user, false)
         },
      };
      store::role_color(db, guild, id, role)
   }
}
