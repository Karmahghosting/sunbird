//! The bounded request used for personal notification preferences on a new guild.

use std::{
   num::NonZeroU64,
   time::{Duration, SystemTime},
};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

const RECENT_JOIN: Duration = Duration::from_secs(120);
const MAX_MEMBER_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum MessageNotifications {
   All,
   Mentions,
   None,
}

#[expect(
   clippy::ref_option,
   clippy::trivially_copy_pass_by_ref,
   reason = "Serde calls serialize_with using the field reference"
)]
fn message_level<S: Serializer>(
   level: &Option<MessageNotifications>, serializer: S,
) -> Result<S::Ok, S::Error> {
   match level {
      Some(MessageNotifications::All) => serializer.serialize_u8(0),
      Some(MessageNotifications::Mentions) => serializer.serialize_u8(1),
      Some(MessageNotifications::None) => serializer.serialize_u8(2),
      None => serializer.serialize_none(),
   }
}

#[expect(
   clippy::ref_option,
   clippy::trivially_copy_pass_by_ref,
   reason = "Serde calls serialize_with using the field reference"
)]
fn highlight_level<S: Serializer>(suppress: &Option<bool>, serializer: S) -> Result<S::Ok, S::Error> {
   match suppress {
      Some(suppress) => serializer.serialize_u8(u8::from(*suppress)),
      None => serializer.serialize_none(),
   }
}

#[expect(
   clippy::ref_option,
   clippy::trivially_copy_pass_by_ref,
   reason = "Serde calls serialize_with using the field reference"
)]
fn mobile_push<S: Serializer>(mute: &Option<bool>, serializer: S) -> Result<S::Ok, S::Error> {
   match mute {
      Some(mute) => serializer.serialize_bool(!*mute),
      None => serializer.serialize_none(),
   }
}

fn supplied<'de, D: Deserializer<'de>, T: Deserialize<'de>>(value: D) -> Result<Option<T>, D::Error> {
   T::deserialize(value).map(Some)
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all(deserialize = "camelCase"), deny_unknown_fields)]
struct Preferences {
   #[serde(default, deserialize_with = "supplied", skip_serializing_if = "Option::is_none")]
   muted: Option<bool>,
   #[serde(default, deserialize_with = "supplied", skip_serializing_if = "Option::is_none")]
   suppress_everyone: Option<bool>,
   #[serde(default, deserialize_with = "supplied", skip_serializing_if = "Option::is_none")]
   suppress_roles: Option<bool>,
   #[serde(default, deserialize_with = "supplied", skip_serializing_if = "Option::is_none")]
   mute_scheduled_events: Option<bool>,
   #[serde(
      rename(deserialize = "suppressHighlights", serialize = "notify_highlights"),
      default, deserialize_with = "supplied", skip_serializing_if = "Option::is_none",
      serialize_with = "highlight_level",
   )]
   suppress_highlights: Option<bool>,
   #[serde(
      default, deserialize_with = "supplied", skip_serializing_if = "Option::is_none",
      serialize_with = "message_level",
   )]
   message_notifications: Option<MessageNotifications>,
   #[serde(
      rename(deserialize = "muteMobilePush", serialize = "mobile_push"),
      default, deserialize_with = "supplied", skip_serializing_if = "Option::is_none",
      serialize_with = "mobile_push",
   )]
   mute_mobile_push: Option<bool>,
}

#[derive(Clone, Copy)]
pub enum UpdateResult {
   Applied,
   Refused,
   Unconfirmed,
}

impl UpdateResult {
   #[must_use]
   pub const fn name(self) -> &'static str {
      match self {
         Self::Applied => "applied",
         Self::Refused => "refused",
         Self::Unconfirmed => "unconfirmed",
      }
   }
}

pub struct NewGuildNotifications {
   guild:     NonZeroU64,
   joined_at: SystemTime,
   body:      Vec<u8>,
}

impl NewGuildNotifications {
   pub(crate) fn new(guild: NonZeroU64, joined_at: &str, preferences: &str) -> Option<Self> {
      if preferences.len() > 512 || !preferences.trim_start().starts_with('{') {
         return None;
      }
      let preferences: Preferences = serde_json::from_str(preferences).ok()?;
      let body = serde_json::to_vec(&preferences).ok()?;
      (body.as_slice() != b"{}").then_some(Self { guild, joined_at: timestamp(joined_at)?, body })
   }

   #[must_use]
   pub fn membership_path(&self) -> String {
      format!("/users/@me/guilds/{}/member", self.guild)
   }

   #[must_use]
   pub fn notification_path(&self) -> String {
      format!("/users/@me/guilds/{}/settings", self.guild)
   }

   #[must_use]
   pub fn body(&self) -> &[u8] {
      &self.body
   }

   #[must_use]
   pub fn is_recent(&self, now: SystemTime) -> bool {
      now.duration_since(self.joined_at).is_ok_and(|age| age <= RECENT_JOIN)
   }

   #[must_use]
   pub fn verifies_membership(&self, account: u64, status: i32, body: &[u8], now: SystemTime) -> bool {
      #[derive(Deserialize)]
      struct User {
         id: String,
      }
      #[derive(Deserialize)]
      struct Member {
         user:      User,
         joined_at: String,
         #[serde(default, deserialize_with = "supplied")]
         guild_id:  Option<String>,
         #[serde(default)]
         pending:   bool,
      }
      if status != 200 || body.len() > MAX_MEMBER_BYTES || !self.is_recent(now) {
         return false;
      }
      let Ok(member) = serde_json::from_slice::<Member>(body) else { return false };
      !member.pending && member.user.id == account.to_string()
         && member.guild_id.is_none_or(|guild| guild == self.guild.to_string())
         && timestamp(&member.joined_at) == Some(self.joined_at)
   }
}

fn digits(bytes: &[u8]) -> Option<u32> {
   (!bytes.is_empty()).then_some(())?;
   bytes.iter().try_fold(0_u32, |value, &byte| {
      let digit = byte.checked_sub(b'0').filter(|&digit| digit <= 9)?;
      value.checked_mul(10)?.checked_add(u32::from(digit))
   })
}

const fn leap(year: u32) -> bool {
   year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
}

fn timestamp(text: &str) -> Option<SystemTime> {
   if !(20..=35).contains(&text.len()) {
      return None;
   }
   let bytes = text.as_bytes();
   let [_, _, _, _, b'-', _, _, b'-', _, _, b'T' | b't', _, _, b':', _, _, b':', _, _, rest @ ..] = bytes
   else { return None };
   let year = digits(&bytes[..4]).filter(|&year| year >= 1970)?;
   let month = usize::try_from(digits(&bytes[5..7])?.checked_sub(1)?).ok()?;
   let days = [31, 28 + u32::from(leap(year)), 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
   let day = digits(&bytes[8..10])?.checked_sub(1)?;
   let hours = digits(&bytes[11..13])?;
   let minutes = digits(&bytes[14..16])?;
   let seconds = digits(&bytes[17..19])?;
   if day >= *days.get(month)? || hours >= 24 || minutes >= 60 || seconds >= 60 {
      return None;
   }
   let leap_years = |year: u32| year / 4 - year / 100 + year / 400;
   let days = 365 * (year - 1970) + leap_years(year - 1) - leap_years(1969)
      + days[..month].iter().sum::<u32>() + day;
   let (subsecond, zone) = if let Some(fraction) = rest.strip_prefix(b".") {
      let len = fraction.iter().take_while(|digit| digit.is_ascii_digit()).count();
      if !(1..=9).contains(&len) {
         return None;
      }
      (digits(&fraction[..len])? * 10_u32.pow(u32::try_from(9 - len).ok()?), &fraction[len..])
   } else {
      (0, rest)
   };
   let offset = match zone {
      [b'Z' | b'z'] => 0,
      [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] => {
         let hours = digits(&[*h1, *h2])?;
         let minutes = digits(&[*m1, *m2])?;
         if hours >= 24 || minutes >= 60 {
            return None;
         }
         i64::from(hours * 3600 + minutes * 60) * if *sign == b'+' { 1 } else { -1 }
      }
      _ => return None,
   };
   let total = i64::from(days) * 86_400 + i64::from(hours * 3600 + minutes * 60 + seconds) - offset;
   SystemTime::UNIX_EPOCH.checked_add(Duration::new(u64::try_from(total).ok()?, subsecond))
}

#[cfg(test)]
mod tests {
   use super::*;
   use serde_json::json;

   const JOINED: &str = "2026-12-15T20:50:12.123456Z";

   fn request(preferences: &str) -> Option<NewGuildNotifications> {
      NewGuildNotifications::new(NonZeroU64::new(73).unwrap(), JOINED, preferences)
   }

   #[test]
   fn serializes_only_personal_preferences_to_the_fixed_guild_routes() {
      let update = request(r#"{"muted":false,"suppressEveryone":true,"suppressRoles":false,
         "muteScheduledEvents":true,"suppressHighlights":true,"messageNotifications":"mentions"}"#).unwrap();
      assert_eq!(update.notification_path(), "/users/@me/guilds/73/settings");
      assert_eq!(update.membership_path(), "/users/@me/guilds/73/member");
      assert_eq!(serde_json::from_slice::<serde_json::Value>(update.body()).unwrap(), json!({
         "muted": false, "suppress_everyone": true, "suppress_roles": false,
         "mute_scheduled_events": true, "notify_highlights": 1, "message_notifications": 1,
      }));
      let default = request(r#"{"suppressHighlights":false}"#).unwrap();
      assert_eq!(default.body(), br#"{"notify_highlights":0}"#);
      assert_eq!(request(r#"{"muteMobilePush":true}"#).unwrap().body(), br#"{"mobile_push":false}"#);
      assert_eq!(request(r#"{"muteMobilePush":false}"#).unwrap().body(), br#"{"mobile_push":true}"#);
   }

   #[test]
   fn rejects_unknown_fields_and_values_without_constructing_a_request() {
      for json in [
         "{}", "[]", "true",
         r#"{"muted":null}"#, r#"{"muted":"true"}"#, r#"{"muted":true,"muted":false}"#,
         r#"{"muted":true,"mobilePush":false}"#, r#"{"suppressHighlights":0}"#,
         r#"{"messageNotifications":1}"#, r#"{"messageNotifications":"serverDefault"}"#,
         r#"{"path":"/guilds/73","muted":true}"#,
      ] {
         assert!(request(json).is_none(), "{json}");
      }
      assert!(request(&" ".repeat(513)).is_none());
   }

   #[test]
   fn requires_this_account_guild_and_exact_join_to_be_fresh() {
      let update = request(r#"{"muted":true}"#).unwrap();
      let joined = timestamp(JOINED).unwrap();
      let now = joined + Duration::from_secs(30);
      let member = json!({"user":{"id":"99"},"guild_id":"73","joined_at":JOINED,"pending":false});
      let get = |body: &serde_json::Value, status, now| {
         update.verifies_membership(99, status, body.to_string().as_bytes(), now)
      };
      assert!(get(&member, 200, now));
      assert!(!get(&member, 404, now));
      assert!(!get(&member, 200, joined - Duration::from_secs(1)));
      assert!(!get(&member, 200, joined + Duration::from_secs(121)));
      for (key, bad) in [
         ("user", json!({"id":"98"})),
         ("guild_id", json!("74")),
         ("guild_id", serde_json::Value::Null),
         ("joined_at", json!("2026-12-15T20:50:12.123457Z")),
         ("pending", json!(true)),
      ] {
         let mut changed = member.clone();
         changed[key] = bad;
         assert!(!get(&changed, 200, now), "{key}");
      }
      let body = &br#"{"user":{"id":"99"},"joined_at":"2026-12-15T21:50:12.123456+01:00"}"#[..];
      assert!(update.verifies_membership(99, 200, body, now));
   }

   #[test]
   fn refuses_malformed_rfc3339_timestamps_and_normalizes_offsets() {
      assert_eq!(timestamp("1970-01-01T00:00:00Z"), Some(SystemTime::UNIX_EPOCH));
      assert_eq!(timestamp("2024-02-29T23:15:00Z"), timestamp("2024-03-01T00:15:00+01:00"));
      for invalid in [
         "2025-02-29T00:00:00Z", "2026-04-31T00:00:00Z", "2026-12-15 20:50:12Z",
         "2026-12-15T24:00:00Z", "2026-12-15T20:50:12.1234567890Z",
         "2026-12-15T20:50:12.+00:00", "2026-12-15T20:50:12+00:60",
      ] {
         assert_eq!(timestamp(invalid), None, "{invalid}");
      }
   }
}
