//! The servers and channels the signed-in account sees, written into its
//! cache the way Discord 0.1.0.2498 does ([`Discord::save`]), where the
//! plugins' SQL finds them.

use std::{
   collections::BTreeMap,
   iter,
   path::Path,
};

use base64::{
   Engine,
   engine::general_purpose::STANDARD,
};
use phoenix_runtime::{
   discord::DiscordError,
   store::StoreError,
};
use serde::Serialize;

use crate::{
   cache::{
      self,
      Row,
      Table,
   },
   go_live::GoLive,
   recorder::ACCOUNT,
};

#[derive(Default)]
struct Channel {
   unread:     bool,
   muted:      bool,
   mentions:   u32,
   kind:       u8,
   recipients: Vec<u64>,
   /// The newest message's id.
   last:       Option<u64>,
   cached:     Cached,
}

/// How the cache keeps a channel next to what Discord knows of it.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Cached {
   #[default]
   Current,
   /// Never opened, so the cache keeps no read state for it.
   Unopened,
   /// Its row in `channels` names the message before the newest, which only
   /// its read state has.
   Stale,
}

struct Server {
   muted:    bool,
   channels: Vec<u64>,
   members:  Vec<(u64, Member)>,
   /// How many members it has, and how many of them are online.
   counts:   (u64, u64),
}

#[derive(Default)]
struct Member {
   nick:      Option<String>,
   /// When their timeout ends, as Discord stamps it.
   timed_out: Option<String>,
}

/// A device the account is signed in on, as Discord's device list has it.
/// Discord leaves out what it does not know, here the empty ones.
#[derive(Clone, Copy, Serialize)]
pub struct Device {
   #[serde(skip_serializing_if = "str::is_empty")]
   pub os:     &'static str,
   #[serde(rename = "platform", skip_serializing_if = "str::is_empty")]
   pub client: &'static str,
   #[serde(rename = "location", skip_serializing_if = "str::is_empty")]
   pub place:  &'static str,
}

/// The username `user` gets.
pub fn username(user: u64) -> String {
   format!("user{user}")
}

/// Ids count up from here, clear of the ones tests make up and past 40 bits,
/// below which the desktop runtime takes an id for something other than a
/// user and draws no member decorations for it.
const FIRST: u64 = 1 << 50;

#[derive(Default)]
pub struct Discord {
   servers:   Vec<(u64, Server)>,
   channels:  Vec<(u64, Channel)>,
   users:     Vec<u64>,
   /// The display names of the users who set one.
   shown_as:  Vec<(u64, String)>,
   /// The channel on screen.
   open:      Option<u64>,
   /// The other devices the account is signed in on.
   devices:   Vec<Device>,
   /// The URLs of the account's favorite GIFs, in the picker's order.
   favorites: Vec<String>,
   /// The friends who are online.
   online:    Vec<u64>,
   /// Others do not see what the account plays.
   hidden:    bool,
   /// The language Discord is set to, American English when empty.
   language:  String,
   /// Messages Phoenix has flushed to SQLite, independent of gateway delivery.
   pub(crate) cached: BTreeMap<String, Vec<u8>>,
   last_said: u64,
   go_live:   GoLive,

   /// Server folders in the account's settings, in sidebar order.
   pub folders: Vec<u64>,
}

/// A server as `GET /users/@me/guilds?with_counts=true` lists one.
#[derive(Serialize)]
struct Counted {
   id:                         String,
   approximate_member_count:   u64,
   approximate_presence_count: u64,
}

/// The one switch in the account's settings the harness keeps.
pub const SHOW_CURRENT_GAME: &str = "status.show_current_game";
pub const DISABLE_STREAM_PREVIEWS: &str = "voice_and_video.disable_stream_previews";

/// A protobuf varint off the front of `bytes`.
fn varint(bytes: &mut &[u8]) -> Option<u64> {
   let mut value = 0;
   for shift in (0..64).step_by(7) {
      let (&byte, rest) = bytes.split_first()?;
      *bytes = rest;
      value |= u64::from(byte & 0x7F) << shift;
      if byte & 0x80 == 0 {
         return Some(value);
      }
   }
   None
}

enum Field<'proto> {
   Varint(u64),
   Bytes(&'proto [u8]),
}

/// Each varint and length-delimited field of `proto` with its number, or
/// `None` when it does not decode.
fn fields(mut proto: &[u8]) -> Option<Vec<(u64, Field<'_>)>> {
   let mut fields = Vec::new();
   while !proto.is_empty() {
      let key = varint(&mut proto)?;
      let value = match key & 7 {
         0 => Field::Varint(varint(&mut proto)?),
         1 | 5 => {
            let width = if key & 7 == 1 { 8 } else { 4 };
            proto = proto.get(width..)?;
            continue;
         },
         2 => {
            let len = usize::try_from(varint(&mut proto)?).ok()?;
            let (bytes, rest) = proto.split_at_checked(len)?;
            proto = rest;
            Field::Bytes(bytes)
         },
         _ => return None,
      };
      fields.push((key >> 3, value));
   }
   Some(fields)
}

/// The last message field `number` of `proto`, the one a reader keeps.
fn message(proto: &[u8], number: u64) -> Option<&[u8]> {
   fields(proto)?.into_iter().rev().find_map(|(at, value)| {
      match value {
         Field::Bytes(bytes) if at == number => Some(bytes),
         _ => None,
      }
   })
}

/// `status.show_current_game` in a `PreloadedUserSettings`, or `None` when
/// it leaves it out, as a partial write of other settings does.
pub fn shown_in(proto: &[u8]) -> Option<bool> {
   let wrapped = message(message(proto, 11)?, 3)?;
   Some(
      fields(wrapped)?
         .into_iter()
         .any(|(at, value)| at == 1 && matches!(value, Field::Varint(on) if on != 0)),
   )
}

/// A protobuf field of wire type 2, `bytes` under `number`.
fn field(number: u8, bytes: &[u8]) -> Vec<u8> {
   let mut out = vec![number << 3 | 2];
   let mut len = bytes.len();
   loop {
      let [low, ..] = len.to_le_bytes();
      len >>= 7;
      if len == 0 {
         out.push(low & 0x7F);
         break;
      }
      out.push(low | 0x80);
   }
   out.extend_from_slice(bytes);
   out
}

impl Discord {
   pub const fn open_channel(&mut self, channel: u64) {
      self.open = Some(channel);
   }

   pub const fn open(&self) -> Option<u64> {
      self.open
   }

   /// Makes `user` a friend who is online.
   pub fn befriend(&mut self, user: u64) {
      self.online.push(user);
   }

   /// The friends who are online.
   pub fn online_friends(&self) -> Vec<u64> {
      self.online.clone()
   }

   pub const fn shows_game(&self) -> bool {
      !self.hidden
   }

   pub const fn hide_game(&mut self) {
      self.hidden = true;
   }

   pub const fn set_shows_game(&mut self, shown: bool) {
      self.hidden = !shown;
   }

   /// Turns the account's switch `key` on or off, as the client's own
   /// settings code does.
   ///
   /// # Errors
   ///
   /// When `key` is a switch the harness does not keep.
   pub fn set_switch(&mut self, key: &str, on: bool) -> Result<(), DiscordError> {
      match key {
         SHOW_CURRENT_GAME => self.hidden = !on,
         DISABLE_STREAM_PREVIEWS => self.go_live.previews_off = on,
         _ => {
            return Err(DiscordError::SettingRefused {
               setting: key.to_owned(),
            });
         },
      }
      Ok(())
   }

   pub const fn go_live(&mut self) -> &mut GoLive {
      &mut self.go_live
   }

   /// Puts the account in a new voice channel of `server`.
   pub fn join_call(&mut self, server: u64) {
      let channel = self.add_channel(Some(server));
      self.go_live.join(server, channel);
   }

   pub fn set_language(&mut self, language: &str) {
      language.clone_into(&mut self.language);
   }

   pub fn set_counts(&mut self, server: u64, members: u64, online: u64) {
      if let Some((_, server)) = self.servers.iter_mut().find(|(id, _)| *id == server) {
         server.counts = (members, online);
      }
   }

   /// What `GET /users/@me/guilds?with_counts=true` answers.
   pub fn counted_reply(&self) -> Vec<u8> {
      let servers = self
         .servers
         .iter()
         .map(|(id, server)| {
            Counted {
               id:                         id.to_string(),
               approximate_member_count:   server.counts.0,
               approximate_presence_count: server.counts.1,
            }
         })
         .collect::<Vec<Counted>>();
      serde_json::to_vec(&servers).unwrap_or_default()
   }

   pub fn favorite(&mut self, url: &str) {
      self.favorites.push(url.to_owned());
   }

   pub fn sign_in(&mut self, device: Device) {
      self.devices.push(device);
   }

   /// What `GET /auth/sessions` answers: this device, then the others.
   pub fn sessions_reply(&self) -> Vec<u8> {
      #[derive(Serialize)]
      struct Sessions<'discord> {
         user_sessions: Vec<Session<'discord>>,
      }
      #[derive(Serialize)]
      struct Session<'discord> {
         id_hash:     String,
         client_info: &'discord Device,
      }

      let here = Device {
         os:     "Linux",
         client: "Discord Client",
         place:  "",
      };
      let devices = iter::once(&here).chain(&self.devices);
      let sessions = Sessions {
         user_sessions: devices
            .enumerate()
            .map(|(at, device)| {
               Session {
                  id_hash:     format!("session{at}"),
                  client_info: device,
               }
            })
            .collect(),
      };
      serde_json::to_vec(&sessions).unwrap_or_default()
   }

   /// What `GET /users/@me/settings-proto/2` answers: the account's
   /// `FrecencyUserSettings` in base64, with its favorite GIFs.
   pub fn favorites_reply(&self) -> Vec<u8> {
      #[derive(Serialize)]
      struct Settings {
         settings: String,
      }

      let gifs = self
         .favorites
         .iter()
         .zip(1_u8..)
         .flat_map(|(url, order)| {
            let gif = [field(2, url.as_bytes()), vec![5 << 3, order]].concat();
            field(1, &[field(1, url.as_bytes()), field(2, &gif)].concat())
         })
         .collect::<Vec<u8>>();
      let settings = Settings {
         settings: STANDARD.encode(field(2, &gifs)),
      };
      serde_json::to_vec(&settings).unwrap_or_default()
   }

   const fn next(&self) -> u64 {
      FIRST + (self.servers.len() + self.channels.len() + self.users.len()) as u64
   }

   pub fn add_server(&mut self) -> u64 {
      let id = self.next();
      self.servers.push((id, Server {
         muted:    false,
         channels: Vec::new(),
         members:  Vec::new(),
         counts:   (0, 0),
      }));
      id
   }

   pub fn add_user(&mut self) -> u64 {
      let id = self.next();
      self.users.push(id);
      id
   }

   pub fn show_as(&mut self, user: u64, name: &str) {
      self.shown_as.push((user, name.to_owned()));
   }

   /// What `user` is in `server`, joining it first.
   fn member(&mut self, server: u64, user: u64) -> Option<&mut Member> {
      let members = &mut self.server(server)?.members;
      let at = members
         .iter()
         .position(|(known, _)| *known == user)
         .unwrap_or_else(|| {
            members.push((user, Member::default()));
            members.len() - 1
         });
      members.get_mut(at).map(|(_, member)| member)
   }

   pub fn join(&mut self, server: u64, user: u64) {
      self.member(server, user);
   }

   pub fn nick(&mut self, server: u64, user: u64, nick: &str) {
      if let Some(member) = self.member(server, user) {
         member.nick = Some(nick.to_owned());
      }
   }

   pub fn time_out(&mut self, server: u64, user: u64, until: &str) {
      if let Some(member) = self.member(server, user) {
         member.timed_out = Some(until.to_owned());
      }
   }

   fn rows(&self) -> serde_json::Result<Vec<Row>> {
      let mut rows = vec![Row::new(Table::Meta, "me".to_owned(), &cache::Me {
         id:           ACCOUNT.to_string(),
         username:     "me".to_owned(),
         bot:          false,
         premium_type: 2,
      })?];
      for (key, json) in &self.cached {
         rows.push(Row(Table::Messages, key.clone(), json.clone()));
      }
      for user in &self.users {
         rows.push(Row::new(Table::Users, cache::key(*user), &cache::User {
            id:            user.to_string(),
            username:      username(*user),
            global_name:   self
               .shown_as
               .iter()
               .rev()
               .find(|(known, _)| known == user)
               .map(|(_, name)| name.clone()),
            discriminator: "0".to_owned(),
            bot:           false,
            system:        false,
         })?);
      }
      for (id, server) in &self.servers {
         rows.push(Row::new(Table::Guilds, cache::key(*id), &cache::Guild {
            properties:   cache::Properties {},
            member_count: u32::try_from(server.members.len()).unwrap_or(u32::MAX),
            joined_at_ms: 0,
         })?);
         for (user, member) in &server.members {
            let row = cache::Member {
               user_id: user.to_string(),
               nick: member.nick.clone(),
               communication_disabled_until: member.timed_out.clone(),
               roles: Vec::new(),
               deaf: false,
               mute: false,
               pending: false,
               flags: 0,
            };
            rows.push(Row::new(Table::Members, cache::key_in(*id, *user), &row)?);
         }
      }
      for (id, channel) in &self.channels {
         let server = self
            .servers
            .iter()
            .find(|(_, server)| server.channels.contains(id))
            .map(|(server, _)| *server);
         // A DM's key was not read off a real cache: server 0 is a guess.
         let key = cache::key_in(server.unwrap_or(0), *id);
         let listed = if channel.cached == Cached::Stale {
            channel.last.map(|last| last - 1)
         } else {
            channel.last
         };
         rows.push(Row::new(Table::Channels, key, &cache::Channel {
            id:              id.to_string(),
            guild_id:        server.map(|server| server.to_string()),
            nsfw:            false,
            kind:            if channel.kind != 0 {
               channel.kind
            } else {
               u8::from(server.is_none())
            },
            flags:           0,
            position:        0,
            last_message_id: listed.map(|last| last.to_string()),
            recipient_ids:   channel.recipients.iter().map(u64::to_string).collect(),
         })?);
         if let Some(last) = channel.last.filter(|_| channel.cached != Cached::Unopened) {
            let acked = if channel.unread { last - 1 } else { last };
            rows.push(Row::new(
               Table::ReadStates,
               cache::key(*id),
               &cache::ReadState {
                  ack_message_id:  Some(acked.to_string()),
                  last_message_id: Some(last.to_string()),
                  mention_count:   channel.mentions,
                  badge_count:     0,
                  flags:           0,
               },
            )?);
         }
      }
      rows.extend(self.state_rows()?);
      Ok(rows)
   }

   /// The rows of the account's mutes, friends and settings.
   fn state_rows(&self) -> serde_json::Result<Vec<Row>> {
      let mut rows = Vec::new();
      for (id, server) in &self.servers {
         let overrides = server
            .channels
            .iter()
            .filter(|id| self.channel(**id).is_some_and(|known| known.muted))
            .map(|channel| {
               cache::ChannelOverride {
                  channel_id:  channel.to_string(),
                  muted:       true,
                  mute_config: None,
               }
            })
            .collect::<Vec<_>>();
         if server.muted || !overrides.is_empty() {
            rows.push(Row::new(
               Table::GuildSettings,
               cache::key(*id),
               &cache::GuildSettings {
                  guild_id:          Some(id.to_string()),
                  muted:             server.muted,
                  mute_config:       None,
                  channel_overrides: overrides,
               },
            )?);
         }
      }
      for friend in &self.online {
         rows.push(Row::new(
            Table::Relationships,
            cache::key(*friend),
            &cache::Relationship {
               id:   friend.to_string(),
               kind: 1,
            },
         )?);
      }
      if !self.folders.is_empty() {
         #[derive(Serialize)]
         struct Folder {
            id: u64,
         }
         #[derive(Serialize)]
         struct Settings {
            guild_folders: Vec<Folder>,
         }
         rows.push(Row::new(
            Table::Settings,
            "settings.v2".to_owned(),
            &Settings {
               guild_folders: self.folders.iter().map(|&id| Folder { id }).collect(),
            },
         )?);
      }
      rows.push(Row(
         Table::Settings,
         cache::PRELOADED.to_owned(),
         self.preloaded(),
      ));
      Ok(rows)
   }

   /// The account's `PreloadedUserSettings`: `status.show_current_game` and
   /// `localization.locale`.
   fn preloaded(&self) -> Vec<u8> {
      let locale = if self.language.is_empty() {
         "en-US"
      } else {
         &self.language
      };
      let shown = field(3, &[1 << 3, u8::from(!self.hidden)]);
      let previews_off = field(10, &[1 << 3, u8::from(self.go_live.previews_off)]);
      [
         field(5, &previews_off),
         field(11, &shown),
         field(12, &field(1, &field(1, locale.as_bytes()))),
      ]
      .concat()
   }

   /// Writes what the account sees into the cache at `database`, for the
   /// plugins' SQL to read.
   pub fn save(&self, database: &Path) -> Result<(), StoreError> {
      let rows = self
         .rows()
         .map_err(|err| StoreError::Backend(Box::new(err)))?;
      cache::write(database, &rows).map_err(|err| StoreError::Backend(Box::new(err)))
   }

   /// A channel of `server`, or a DM without one.
   pub fn add_channel(&mut self, server: Option<u64>) -> u64 {
      let id = self.next();
      self.channels.push((id, Channel::default()));
      if let Some(server) = server.and_then(|server| self.server(server)) {
         server.channels.push(id);
      }
      id
   }

   /// A 1-on-1 DM with `user`.
   pub fn add_dm_with(&mut self, user: u64) -> u64 {
      let id = self.next();
      self.channels.push((id, Channel {
         kind: 1,
         recipients: vec![user],
         ..Channel::default()
      }));
      id
   }

   /// A group DM containing `users`.
   pub fn add_group_dm(&mut self, users: &[u64]) -> u64 {
      let id = self.next();
      self.channels.push((id, Channel {
         kind: 3,
         recipients: users.to_vec(),
         ..Channel::default()
      }));
      id
   }

   fn server(&mut self, id: u64) -> Option<&mut Server> {
      self
         .servers
         .iter_mut()
         .find(|(known, _)| *known == id)
         .map(|(_, server)| server)
   }

   fn channel(&self, id: u64) -> Option<&Channel> {
      self
         .channels
         .iter()
         .find(|(known, _)| *known == id)
         .map(|(_, channel)| channel)
   }

   fn channel_mut(&mut self, id: u64) -> Option<&mut Channel> {
      self
         .channels
         .iter_mut()
         .find(|(known, _)| *known == id)
         .map(|(_, channel)| channel)
   }

   pub fn mute_server(&mut self, id: u64) {
      if let Some(server) = self.server(id) {
         server.muted = true;
      }
   }

   pub fn mute_channel(&mut self, id: u64) {
      if let Some(channel) = self.channel_mut(id) {
         channel.muted = true;
      }
   }

   pub fn unopen_channel(&mut self, id: u64) {
      if let Some(channel) = self.channel_mut(id) {
         channel.cached = Cached::Unopened;
      }
   }

   pub fn stale_channel(&mut self, id: u64) {
      if let Some(channel) = self.channel_mut(id) {
         channel.cached = Cached::Stale;
      }
   }

   /// A new message in channel `id` that mentions the account `mentions`
   /// times.
   pub fn post(&mut self, id: u64, mentions: u32) {
      let message = self.last_said.max(FIRST_SAID - 1) + 1;
      self.last_said = message;
      if let Some(channel) = self.channel_mut(id) {
         channel.unread = true;
         channel.mentions += mentions;
         channel.last = Some(message);
      }
   }

   pub fn channel_unread(&self, id: u64) -> bool {
      self.channel(id).is_some_and(|channel| channel.unread)
   }

   fn of<'discord>(
      &'discord self,
      server: &'discord Server,
   ) -> impl Iterator<Item = &'discord Channel> {
      server.channels.iter().filter_map(|id| self.channel(*id))
   }

   /// Whether the server shows as unread, which no muted channel makes it.
   pub fn server_unread(&self, id: u64) -> bool {
      self.servers.iter().any(|(known, server)| {
         *known == id
            && !server.muted
            && self
               .of(server)
               .any(|channel| channel.unread && !channel.muted)
      })
   }

   /// The number on the server's badge.
   pub fn server_mentions(&self, id: u64) -> u32 {
      self
         .servers
         .iter()
         .filter(|(known, _)| *known == id)
         .flat_map(|(_, server)| self.of(server))
         .map(|channel| channel.mentions)
         .sum()
   }

   /// Marks `servers` read, as their menus' Mark As Read does.
   pub fn ack(&mut self, servers: &[u64]) {
      let channels = self
         .servers
         .iter()
         .filter(|(id, _)| servers.contains(id))
         .flat_map(|(_, server)| server.channels.clone())
         .collect::<Vec<u64>>();
      for id in channels {
         if let Some(channel) = self.channel_mut(id) {
            channel.unread = false;
            channel.mentions = 0;
            // Acking a channel gives it a read state.
            if channel.cached == Cached::Unopened {
               channel.cached = Cached::Current;
            }
         }
      }
   }
}

/// Message ids count up from here, clear of [`FIRST`]'s: the snowflake of 2026's first
/// millisecond, since the arm64 clients draw decorations only on ids past 32 bits.
const FIRST_SAID: u64 = 347_155_200_000 << 22;
