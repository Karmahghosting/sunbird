//! One-use WASM leases for saving or previewing a public soundboard clip.

use std::sync::{Arc, atomic::{AtomicU8, Ordering}};

use wasmtime::component::{Accessor, HasSelf, Resource};

use super::{Guest, bindings::sunbird::plugin::{
   soundboard_media::{self, SaveResult, Sound},
   soundboard_preview::{self, PreviewResult},
}};
use crate::permissions::Permission;

const FRESH: u8 = 0;
#[cfg(any(test, all(windows, target_arch = "x86_64")))]
const STARTED: u8 = 1;
const CANCELLED: u8 = 2;

pub struct SaveTicket(Arc<AtomicU8>);
pub struct PreviewTicket(SaveTicket);

impl SaveTicket {
   fn new() -> Self {
      Self(Arc::new(AtomicU8::new(FRESH)))
   }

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
      self.table.push(SaveTicket::new()).map_err(|_| SaveResult::Unavailable)
   }
}

impl soundboard_preview::HostPreviewTicket for Guest {
   fn cancel(&mut self, ticket: Resource<PreviewTicket>) {
      if let Ok(ticket) = self.table.get(&ticket) {
         ticket.0.cancel();
      }
   }

   fn drop(&mut self, ticket: Resource<PreviewTicket>) -> wasmtime::Result<()> {
      self.table.delete(ticket)?;
      Ok(())
   }
}

impl soundboard_preview::Host for Guest {
   fn new_preview_ticket(&mut self) -> Result<Resource<PreviewTicket>, PreviewResult> {
      if self.blocking || !self.plugin.permissions.allows(Permission::SoundboardPreview)
         || !cfg!(all(windows, target_arch = "x86_64"))
      {
         return Err(PreviewResult::Unavailable);
      }
      self.table.push(PreviewTicket(SaveTicket::new())).map_err(|_| PreviewResult::Unavailable)
   }
}

impl<T: Send> soundboard_media::HostWithStore<T> for HasSelf<Guest> {
   async fn save_for_foreground(
      accessor: &Accessor<T, Self>, ticket: Resource<SaveTicket>, clip: Sound,
   ) -> SaveResult {
      #[cfg(all(windows, target_arch = "x86_64"))]
      {
         windows::start_save(accessor, ticket, clip, false).await
      }
      #[cfg(not(all(windows, target_arch = "x86_64")))]
      {
         let _ = (accessor, ticket, clip);
         SaveResult::Unavailable
      }
   }

   async fn save_wav_for_foreground(
      accessor: &Accessor<T, Self>, ticket: Resource<SaveTicket>, clip: Sound,
   ) -> SaveResult {
      #[cfg(all(windows, target_arch = "x86_64"))]
      {
         windows::start_save(accessor, ticket, clip, true).await
      }
      #[cfg(not(all(windows, target_arch = "x86_64")))]
      {
         let _ = (accessor, ticket, clip);
         SaveResult::Unavailable
      }
   }
}

impl<T: Send> soundboard_preview::HostWithStore<T> for HasSelf<Guest> {
   async fn preview_for_foreground(
      accessor: &Accessor<T, Self>, ticket: Resource<PreviewTicket>, clip: soundboard_preview::Sound,
   ) -> PreviewResult {
      #[cfg(all(windows, target_arch = "x86_64"))]
      {
         windows::start_preview(accessor, ticket, clip).await
      }
      #[cfg(not(all(windows, target_arch = "x86_64")))]
      {
         let _ = (accessor, ticket, clip);
         PreviewResult::Unavailable
      }
   }
}

#[cfg(all(windows, target_arch = "x86_64"))]
mod windows {
   use std::{sync::Weak, time::{Duration, Instant}};

   use crate::{Platform, SoundboardPreviewResult, SoundboardSaveRequest, SoundboardSaveResult, store::SessionSelection};
   use super::{super::{Session, host, session::off_thread}, *};

   enum ScopeError { Unavailable, Stale }

   async fn with_scope<T: Send, R: Send + 'static>(
      accessor: &Accessor<T, HasSelf<Guest>>,
      clip: SoundboardSaveRequest,
      permission: Permission,
      lifetime: Duration,
      consume: impl FnOnce(&Guest) -> Option<Arc<AtomicU8>>,
      work: impl FnOnce(&dyn Platform, &SessionSelection, Instant, &dyn Fn() -> bool) -> R + Send + 'static,
   ) -> Result<R, ScopeError> {
      if [clip.account, clip.guild, clip.channel, clip.sound_id].contains(&0) {
         return Err(ScopeError::Unavailable);
      }
      let platform = crate::platform().ok_or(ScopeError::Unavailable)?;
      let Some((plugin, session, started)) = accessor.with(|mut access| {
         let guest = access.get();
         if guest.blocking || !guest.plugin.permissions.allows(permission) {
            return None;
         }
         let started = consume(guest)?;
         Some((Arc::clone(&guest.plugin), guest.session.clone(), started))
      }) else { return Err(ScopeError::Unavailable) };
      let deadline = Instant::now() + lifetime;
      let selection = crate::state().and_then(|state| crate::store::session_selection(&state.files_dir()))
         .ok_or(ScopeError::Stale)?;
      if selection.account != clip.account {
         return Err(ScopeError::Stale);
      }
      off_thread(&plugin, move || {
         let live = || Instant::now() < deadline && started.load(Ordering::Acquire) == STARTED
            && running(&session);
         if !live() {
            return Err(ScopeError::Stale);
         }
         Ok(work(platform, &selection, deadline, &live))
      }).await.ok_or(ScopeError::Unavailable)?
   }

   pub(super) async fn start_save<T: Send>(
      accessor: &Accessor<T, HasSelf<Guest>>, ticket: Resource<SaveTicket>, input: Sound, as_wav: bool,
   ) -> SaveResult {
      let Sound { account, guild, channel, sound_id } = input;
      let clip = SoundboardSaveRequest { account, guild, channel, sound_id };
      let result = with_scope(accessor, clip, Permission::SoundboardSave, Duration::from_secs(60),
         |guest| guest.table.get(&ticket).ok()?.start(),
         move |platform, selection, deadline, live| {
            if as_wav {
               platform.save_soundboard_wav(clip, selection, deadline, live)
            } else {
               platform.save_soundboard_sound(clip, selection, deadline, live)
            }
         },
      ).await;
      let result = match result {
         Ok(result) => result,
         Err(ScopeError::Stale) => return SaveResult::Stale,
         Err(ScopeError::Unavailable) => return SaveResult::Unavailable,
      };
      match result {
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

   pub(super) async fn start_preview<T: Send>(
      accessor: &Accessor<T, HasSelf<Guest>>, ticket: Resource<PreviewTicket>, input: soundboard_preview::Sound,
   ) -> PreviewResult {
      let soundboard_preview::Sound { account, guild, channel, sound_id, volume } = input;
      let clip = SoundboardSaveRequest { account, guild, channel, sound_id };
      let result = with_scope(accessor, clip, Permission::SoundboardPreview, Duration::from_secs(30),
         |guest| guest.table.get(&ticket).ok()?.0.start(),
         move |platform, selection, deadline, live| platform.preview_soundboard_sound(clip, volume, selection, deadline, live),
      ).await;
      match result {
         Ok(SoundboardPreviewResult::Played) => PreviewResult::Played,
         Ok(SoundboardPreviewResult::Cancelled) => PreviewResult::Cancelled,
         Ok(SoundboardPreviewResult::Stale) | Err(ScopeError::Stale) => PreviewResult::Stale,
         Ok(SoundboardPreviewResult::Unavailable) | Err(ScopeError::Unavailable) => PreviewResult::Unavailable,
         Ok(SoundboardPreviewResult::InvalidAudio) => PreviewResult::InvalidAudio,
         Ok(SoundboardPreviewResult::Failed) => PreviewResult::Failed,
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

   #[test]
   fn preview_is_separate_from_save_and_never_grants_network_or_capture_interfaces() {
      let permissions = crate::permissions::Permissions::Declared([Permission::SoundboardPreview].into());
      assert!(permissions.allows(Permission::SoundboardPreview));
      assert!(!permissions.allows(Permission::SoundboardSave));
      assert!(!permissions.fetch("https://cdn.discordapp.com/soundboard-sounds/42"));
      assert!(!permissions.allows(Permission::Native));
      assert!(!permissions.allows(Permission::DiscordWrite));
   }
}
