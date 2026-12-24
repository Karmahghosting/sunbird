//! The account's voice call and its Go Live share, as Discord plays them for
//! `discord-write.share-screen` and `stop-stream`, with the voice state
//! updates the gateway sends for them.

use phoenix_runtime::{
   Share,
   ShareSource,
   ShareSources,
};

use crate::recorder::ACCOUNT;

/// The account's own share in its call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stream {
   /// The screen, window or camera shared, by the id Go Live lists it under.
   pub source:  String,
   pub sound:   bool,
   /// Others see a preview of it, which Discord decides when it starts.
   pub preview: bool,
}

#[derive(Default)]
pub struct GoLive {
   /// The server and voice channel the account is in.
   call:             Option<(u64, u64)>,
   pub sources:      ShareSources,
   pub stream:       Option<Stream>,
   /// What the account's last share started with, from any path.
   last:             Option<Share>,
   /// Sunbird missed this build's share op, so it neither sets a share's
   /// sound nor notes what a share captures.
   pub missed:       bool,
   /// The account's setting that hides its streams' previews.
   pub previews_off: bool,
   /// Never reuse an unplugged source ID.
   made:             usize,
   /// The `VOICE_STATE_UPDATE` frames the gateway has yet to deliver.
   updates:          Vec<String>,
}

impl GoLive {
   /// Puts the account in voice channel `channel` of `server`. Joining another
   /// call ends the share of the one before.
   pub fn join(&mut self, server: u64, channel: u64) {
      self.call = Some((server, channel));
      self.stream = None;
      self.tell();
   }

   /// A new display, listed after the ones before, and its id.
   pub fn add_screen(&mut self, name: &str) -> String {
      self.made += 1;
      let id = format!("screen-handle:{}", 65_536 + self.made);
      self.sources.screens.push(ShareSource {
         id:   id.clone(),
         name: name.to_owned(),
      });
      id
   }

   /// A new camera or capture card, and the id a share of it names.
   pub fn add_camera(&mut self, name: &str) -> String {
      self.made += 1;
      let id = format!(r"camera:\\?\USB#VID_{:04X}", self.made);
      self.sources.cameras.push(ShareSource {
         id:   id.clone(),
         name: name.to_owned(),
      });
      id
   }

   /// Puts a window titled `title` in front of Discord, and gives its id.
   pub fn front_window(&mut self, title: &str) -> String {
      self.made += 1;
      let id = format!("window:{}", 1_000 + self.made);
      self.sources.front_window = Some(ShareSource {
         id:   id.clone(),
         name: title.to_owned(),
      });
      id
   }

   pub fn last(&self) -> Option<Share> {
      self.last.clone().filter(|_| !self.missed)
   }

   /// Shares display `at` from Discord's own picker, with sound, or switches
   /// the running share to it as Change Stream does.
   pub fn share_from_picker(&mut self, at: usize) {
      if let Some(screen) = self.sources.screens.get(at) {
         let source = screen.id.clone();
         self.share(&source, true);
      }
   }

   pub fn share(&mut self, source: &str, sound: bool) {
      let listed = self
         .sources
         .screens
         .iter()
         .chain(&self.sources.cameras)
         .chain(&self.sources.front_window)
         .any(|listed| listed.id == source);
      if self.call.is_none() || !listed {
         return;
      }
      let preview = self
         .stream
         .as_ref()
         .map_or(!self.previews_off, |running| running.preview);
      let started = self.stream.is_none();
      self.stream = Some(Stream {
         source: source.to_owned(),
         sound,
         preview,
      });
      self.last = Some(Share {
         source: source.to_owned(),
         sound,
      });
      if started {
         self.tell();
      }
   }

   /// Stops the account's share when `key` is its stream's. Discord sends any
   /// other key to the gateway, which ignores it.
   pub fn stop(&mut self, key: &str) {
      if let Some((server, channel)) = self.call
         && self.stream.is_some()
         && key == format!("guild:{server}:{channel}:{ACCOUNT}")
      {
         self.stream = None;
         self.tell();
      }
   }

   /// Queues the voice state update the gateway sends for the account now.
   fn tell(&mut self) {
      if let Some((server, channel)) = self.call {
         self.updates.push(crate::app::share_event(
            server,
            channel,
            self.stream.is_some(),
         ));
      }
   }

   /// The voice state updates the gateway has yet to deliver, oldest first.
   pub fn take_updates(&mut self) -> Vec<String> {
      std::mem::take(&mut self.updates)
   }
}
