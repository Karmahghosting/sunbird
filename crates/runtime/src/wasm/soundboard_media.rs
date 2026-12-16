//! The one-use, cancellable WASM grant for saving a public soundboard clip.

use std::sync::{Arc, atomic::{AtomicU8, Ordering}};

use wasmtime::component::{Accessor, HasSelf, Resource};

use super::{Guest, bindings::sunbird::plugin::soundboard_media::{self, SaveResult, Sound}};
use crate::permissions::Permission;

const FRESH: u8 = 0;
#[cfg(any(test, all(windows, target_arch = "x86_64")))]
const STARTED: u8 = 1;
const CANCELLED: u8 = 2;

pub struct SaveTicket(Arc<AtomicU8>);

impl SaveTicket {
   fn cancel(&self) {
      self.0.store(CANCELLED, Ordering::Release);
   }

   #[cfg(any(test, all(windows, target_arch = "x86_64")))]
   fn start(&self) -> Option<Arc<AtomicU8>> {
      self.0.compare_exchange(FRESH, STARTED, Ordering::AcqRel, Ordering::Acquire).ok()?;
      Some(Arc::clone(&self.0))
   }
}

impl Drop for SaveTicket {
   fn drop(&mut self) {
      self.cancel();
   }
}

impl soundboard_media::HostSaveTicket for Guest {
   fn cancel(&mut self, ticket: Resource<SaveTicket>) {
      if let Ok(ticket) = self.table.get(&ticket) {
         ticket.cancel();
      }
   }

   fn drop(&mut self, ticket: Resource<SaveTicket>) -> wasmtime::Result<()> {
      self.table.delete(ticket)?;
      Ok(())
   }
}

impl soundboard_media::Host for Guest {
   fn new_save_ticket(&mut self) -> Result<Resource<SaveTicket>, SaveResult> {
      if self.blocking || !self.plugin.permissions.allows(Permission::SoundboardSave)
         || !cfg!(all(windows, target_arch = "x86_64"))
      {
         return Err(SaveResult::Unavailable);
      }
      self.table.push(SaveTicket(Arc::new(AtomicU8::new(FRESH)))).map_err(|_| SaveResult::Unavailable)
   }
}

impl<T: Send> soundboard_media::HostWithStore<T> for HasSelf<Guest> {
   async fn save_for_foreground(
      accessor: &Accessor<T, Self>, ticket: Resource<SaveTicket>, clip: Sound,
   ) -> SaveResult {
      #[cfg(all(windows, target_arch = "x86_64"))]
      {
         windows::start_save(accessor, ticket, clip).await
      }
      #[cfg(not(all(windows, target_arch = "x86_64")))]
      {
         let _ = (accessor, ticket, clip);
         SaveResult::Unavailable
      }
   }
}

#[cfg(all(windows, target_arch = "x86_64"))]
mod windows {
   use std::{sync::Weak, time::{Duration, Instant}};

   use crate::{SoundboardSaveRequest, SoundboardSaveResult};
   use super::{super::{Session, host, session::off_thread}, *};

   const TICKET_LIFETIME: Duration = Duration::from_secs(60);

   pub(super) async fn start_save<T: Send>(
      accessor: &Accessor<T, HasSelf<Guest>>, ticket: Resource<SaveTicket>, clip: Sound,
   ) -> SaveResult {
      let Sound { account, guild, channel, sound_id } = clip;
      if [account, guild, channel, sound_id].contains(&0) {
         return SaveResult::Unavailable;
      }
      let Some(platform) = crate::platform() else { return SaveResult::Unavailable };
      let Some((plugin, session, started)) = accessor.with(|mut access| {
         let guest = access.get();
         if guest.blocking || !guest.plugin.permissions.allows(Permission::SoundboardSave) {
            return None;
         }
         let started = guest.table.get(&ticket).ok()?.start()?;
         Some((Arc::clone(&guest.plugin), guest.session.clone(), started))
      }) else { return SaveResult::Unavailable };
      let deadline = Instant::now() + TICKET_LIFETIME;
      let Some(selection) = crate::state().and_then(|state| crate::store::session_selection(&state.files_dir())) else {
         return SaveResult::Stale;
      };
      if selection.account != account {
         return SaveResult::Stale;
      }
      let result = off_thread(&plugin, move || {
         let live = || Instant::now() < deadline && started.load(Ordering::Acquire) == STARTED
            && running(&session);
         if !live() {
            return SoundboardSaveResult::Stale;
         }
         platform.save_soundboard_sound(SoundboardSaveRequest { account, guild, channel, sound_id }, &selection, deadline, &live)
      }).await;
      match result.unwrap_or(SoundboardSaveResult::Unavailable) {
         SoundboardSaveResult::Saved => SaveResult::Saved,
         SoundboardSaveResult::Cancelled => SaveResult::Cancelled,
         SoundboardSaveResult::Stale => SaveResult::Stale,
         SoundboardSaveResult::Unavailable => SaveResult::Unavailable,
         SoundboardSaveResult::Exists => SaveResult::Exists,
         SoundboardSaveResult::InvalidLocation => SaveResult::InvalidLocation,
         SoundboardSaveResult::InvalidAudio => SaveResult::InvalidAudio,
         SoundboardSaveResult::Failed => SaveResult::Failed,
      }
   }

   fn running(lease: &Weak<Session>) -> bool {
      let Some(session) = lease.upgrade() else { return false };
      let Some(plugin) = session.plugin.upgrade() else { return false };
      host().and_then(|host| host.plugin(&session.shared.name)).is_some_and(|current| {
         Arc::ptr_eq(&plugin, &current) && current.session().is_some_and(|now| Arc::ptr_eq(&session, &now))
      })
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn a_lease_is_single_use_and_is_revoked_on_drop() {
      let ticket = SaveTicket(Arc::new(AtomicU8::new(FRESH)));
      let worker = ticket.start().unwrap();
      assert_eq!(worker.load(Ordering::Acquire), STARTED);
      assert!(ticket.start().is_none());
      drop(ticket);
      assert_eq!(worker.load(Ordering::Acquire), CANCELLED);
   }

   #[test]
   fn cancellation_also_refuses_a_save_not_yet_started() {
      let ticket = SaveTicket(Arc::new(AtomicU8::new(FRESH)));
      ticket.cancel();
      assert!(ticket.start().is_none());
   }

   #[test]
   fn soundboard_grant_does_not_authorize_generic_http() {
      let permissions = crate::permissions::Permissions::Declared([Permission::SoundboardSave].into());
      assert!(permissions.allows(Permission::SoundboardSave));
      assert!(!permissions.fetch("https://cdn.discordapp.com/soundboard-sounds/42"));
      assert!(!permissions.allows(Permission::DiscordRead));
      assert!(!permissions.allows(Permission::DiscordWrite));
   }
}
