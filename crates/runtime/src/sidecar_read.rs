//! Mutual, opt-in declarations for sharing native plugin settings.

use std::{collections::{BTreeMap, BTreeSet}, sync::Arc, time::Duration};

use serde::Deserialize;

const MAX_PEERS: usize = 32;
const MAX_FIELDS: usize = 32;
const MAX_SHARE_BYTES: usize = 8192;
const MAX_CHOICES: usize = 32;
const MAX_CHOICE_BYTES: usize = 64;

#[derive(Clone, Debug)]
pub(crate) struct Peer {
   pub suite:  String,
   pub sha256: String,
   pub write:  bool,
   pub sync:   bool,
}

#[derive(Clone)]
pub(crate) struct Requester {
   pub sha256: String,
   pub source: String,
   pub peers:  BTreeMap<String, Peer>,
}

impl Requester {
   pub(crate) fn from_source(name: &str, source: &str, installed: bool) -> Option<Arc<Self>> {
      if !identifier(name) { return None; }
      let peers = declarations(source)?;
      let sha256 = crate::repos::sha256(source.as_bytes());
      let origin = if installed {
         let sources = crate::repos::sources();
         let repo = sources.get(name);
         let verified = repo.filter(|repo| {
            crate::repos::find(repo, name)
               .filter(|listed| listed.format == crate::update::Format::Js)
               .and_then(|listed| listed.download)
               .and_then(|download| download.sha256)
               .is_some_and(|expected| expected == sha256)
         });
         match verified {
            Some(repo) => {
               let location = repo.split(['?', '#']).next().unwrap_or_default();
               let location = location.rsplit('@').next().unwrap_or_default();
               format!("Repository index with matching SHA-256: {}", label(location))
            },
            None => {
               let path = crate::state()?.plugins_dir().join(format!("{name}.js"));
               format!("Local file: {}", label(&path.to_string_lossy()))
            },
         }
      } else {
         "Bundled with this installation".to_owned()
      };
      Some(Arc::new(Self { sha256, source: origin, peers }))
   }
}

/// The text the platform must present in its native sidecar consent dialog.
pub struct ConsentPrompt {
   pub coordinator:        String,
   pub source:             String,
   pub coordinator_sha256: String,
   pub provider:           String,
   pub provider_sha256:    String,
   pub keys:               Vec<String>,
}

/// A native choice owned by this one request.
pub trait ConsentChoice: Send + Sync {
   fn wait(&self, timeout: Duration) -> bool;
   fn dismiss(&self);
}

fn label(value: &str) -> String {
   value.chars().filter(|ch| !ch.is_control() && !matches!(*ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')).take(1_024).collect()
}

fn declaration(value: &str) -> Option<(String, Peer)> {
   let mut parts = value.split_ascii_whitespace();
   let (suite, id, hash) = (parts.next()?, parts.next()?, parts.next()?);
   if parts.next().is_some() || !suite_id(suite) || !identifier(id)
      || hash.len() != 64 || !hash.bytes().all(|ch| matches!(ch, b'0'..=b'9' | b'a'..=b'f'))
   {
      return None;
   }
   Some((id.to_owned(), Peer { suite: suite.to_owned(), sha256: hash.to_owned(), write: false, sync: false }))
}

fn record_optional(declarations: &mut Option<BTreeMap<String, Peer>>, value: &str) {
   let Some(current) = declarations.as_mut() else { return; };
   if let Some((id, peer)) = declaration(value)
      && current.len() < MAX_PEERS && !current.contains_key(&id)
   {
      current.insert(id, peer);
   } else {
      *declarations = None;
   }
}

fn declarations(source: &str) -> Option<BTreeMap<String, Peer>> {
   let mut reads = BTreeMap::new();
   let mut writes = Some(BTreeMap::new());
   let mut syncs = Some(BTreeMap::new());
   for (tag, value) in crate::banner(source) {
      match tag {
         "sidecar-read" => {
            let (id, peer) = declaration(value)?;
            if reads.len() == MAX_PEERS || reads.insert(id, peer).is_some() { return None; }
         },
         "sidecar-write" => record_optional(&mut writes, value),
         "sidecar-sync" => record_optional(&mut syncs, value),
         _ => {},
      }
   }
   for (id, peer) in &mut reads {
      let matches = |grants: &Option<BTreeMap<String, Peer>>| {
         grants.as_ref().and_then(|grants| grants.get(id))
            .is_some_and(|grant| grant.suite == peer.suite && grant.sha256 == peer.sha256)
      };
      let write = matches(&writes);
      let sync = write && matches(&syncs);
      peer.write = write;
      peer.sync = sync;
   }
   (!reads.is_empty()).then_some(reads)
}

pub(crate) fn identifier(value: &str) -> bool {
   (1..=96).contains(&value.len())
      && value.as_bytes()[0].is_ascii_alphabetic()
      && value.bytes().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_'))
}

pub(crate) fn suite_id(value: &str) -> bool {
   value.len() <= 96 && value.contains('.') && value.split('.').all(identifier)
}

pub(crate) fn choice_token(value: &str) -> bool {
   value.len() <= MAX_CHOICE_BYTES && identifier(value)
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Offer {
   pub suite:       String,
   pub coordinator: String,
   pub keys:        Vec<Field>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Field {
   pub key:  String,
   pub kind: Kind,
   #[serde(default, rename = "write")]
   pub write: bool,
   #[serde(default, rename = "integer-only")]
   pub integer_only: bool,
   #[serde(default, rename = "sync")]
   pub sync: bool,
}

#[derive(Clone, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum Kind {
   Switch,
   Number { min: f64, max: f64 },
   LocalTime,
   Choice { values: Vec<String> },
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SettingValue {
   Switch(bool),
   Number(f64),
   Choice(String),
}

impl Offer {
   pub(crate) fn parse(text: &str) -> Option<Self> {
      if text.len() > MAX_SHARE_BYTES { return None; }
      let offer: Self = serde_json::from_str(text).ok()?;
      let mut seen = BTreeSet::new();
      (suite_id(&offer.suite) && identifier(&offer.coordinator)
         && (1..=MAX_FIELDS).contains(&offer.keys.len())
         && offer.keys.iter().all(|field| {
            identifier(&field.key) && seen.insert(&field.key) && match &field.kind {
               Kind::Number { min, max } => min.is_finite() && max.is_finite() && min <= max,
               Kind::Choice { values } => {
                  let mut seen = BTreeSet::new();
                  !field.integer_only && !field.sync && (1..=MAX_CHOICES).contains(&values.len())
                     && values.iter().all(|value| choice_token(value) && seen.insert(value))
               },
               _ => !field.integer_only,
            }
         })).then_some(offer)
   }
}

impl Field {
   pub(crate) fn accepts(&self, value: &SettingValue) -> bool {
      match (&self.kind, value) {
         (Kind::Switch, SettingValue::Switch(_)) => true,
         (Kind::Number { min, max }, SettingValue::Number(value)) =>
            value.is_finite() && value >= min && value <= max && (!self.integer_only || value.fract() == 0.0),
         (Kind::LocalTime, SettingValue::Number(value)) => valid_minutes(*value),
         (Kind::Choice { values }, SettingValue::Choice(value)) => values.contains(value),
         _ => false,
      }
   }
}

fn valid_minutes(value: f64) -> bool { (0.0..=1439.0).contains(&value) && value.fract() == 0.0 }

pub(crate) fn clock_text(value: f64) -> Option<String> {
   if !valid_minutes(value) { return None; }
   let minutes = value as u16;
   Some(format!("{:02}:{:02}", minutes / 60, minutes % 60))
}

pub(crate) fn local_time(value: &str) -> Option<SettingValue> {
   let [h1 @ b'0'..=b'9', h2 @ b'0'..=b'9', b':', m1 @ b'0'..=b'9', m2 @ b'0'..=b'9'] = value.as_bytes() else { return None; };
   let hour = (*h1 - b'0') * 10 + (*h2 - b'0');
   let minute = (*m1 - b'0') * 10 + (*m2 - b'0');
   (hour < 24 && minute < 60).then_some(SettingValue::Number(f64::from(hour) * 60.0 + f64::from(minute)))
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn only_accepts_unique_exact_read_declarations_at_load_time() {
      let hash = "1".repeat(64);
      let declaration = format!("// @sidecar-read org.midnightcord.display NativeSettings {hash}");
      let parsed = declarations(&format!("{declaration}\nconst settings = 42;")).unwrap();
      assert_eq!(parsed["NativeSettings"].sha256, hash);
      assert!(declarations(&format!("{declaration}\n{declaration}")).is_none());
      assert!(declarations(&format!("const settings = 42;\n{declaration}")).is_none());
      assert!(declarations(&format!("{declaration} extra")).is_none());
      assert!(declarations(&declaration.replace("NativeSettings", "../NativeSettings")).is_none());
      assert!(declarations(&declaration.replace(&hash, &"A".repeat(64))).is_none());
   }

   #[test]
   fn write_requires_the_same_declared_peer_and_never_grants_reads() {
      let hash = "1".repeat(64);
      let read = format!("// @sidecar-read org.midnightcord.display NativeSettings {hash}");
      let write = read.replace("@sidecar-read", "@sidecar-write");
      assert!(declarations(&write).is_none());
      let parsed = declarations(&format!("{read}\n{write}")).unwrap();
      assert!(parsed["NativeSettings"].write);
      let wrong = write.replace(&hash, &"2".repeat(64));
      assert!(!declarations(&format!("{read}\n{wrong}")).unwrap()["NativeSettings"].write);
      assert!(!declarations(&format!("{read}\n{write}\n{write}")).unwrap()["NativeSettings"].write);
   }

   #[test]
   fn sync_requires_three_matching_declarations_and_preserves_manual_rights_on_bad_sync() {
      let hash = "1".repeat(64);
      let read = format!("// @sidecar-read org.midnightcord.display NativeSettings {hash}");
      let write = read.replace("@sidecar-read", "@sidecar-write");
      let sync = read.replace("@sidecar-read", "@sidecar-sync");
      let matching = declarations(&format!("{read}\n{write}\n{sync}")).unwrap();
      assert!(matching["NativeSettings"].sync);
      assert!(!declarations(&format!("{read}\n{sync}")).unwrap()["NativeSettings"].sync);
      assert!(declarations(&format!("{write}\n{sync}")).is_none());
      let wrong = sync.replace(&hash, &"2".repeat(64));
      for invalid in [wrong, sync.replace("midnightcord.display", "another.suite"), sync.replace("NativeSettings", "Other"), format!("{sync}\n{sync}"), format!("{sync} unexpected")] {
         let peers = declarations(&format!("{read}\n{write}\n{invalid}")).unwrap();
         assert!(peers["NativeSettings"].write);
         assert!(!peers["NativeSettings"].sync);
      }
      let duplicate_write = declarations(&format!("{read}\n{write}\n{write}\n{sync}")).unwrap();
      assert!(!duplicate_write["NativeSettings"].sync);
   }

   #[test]
   fn provider_fields_are_finite_typed_and_unique() {
      let offer = r#"{"suite":"org.midnightcord.display","coordinator":"DesktopSuite","keys":[
         {"key":"enabled","kind":{"type":"switch"},"write":true,"sync":true},
         {"key":"volume","kind":{"type":"number","min":0,"max":100}},
         {"key":"start","kind":{"type":"local-time"}}
      ]}"#;
      assert_eq!(Offer::parse(offer).unwrap().keys.len(), 3);
      assert!(Offer::parse(&offer.replace("\"start\"", "\"enabled\"")).is_none());
      assert!(Offer::parse(&offer.replace("\"max\":100", "\"max\":-1")).is_none());
      assert!(Offer::parse(&offer.replace("\"max\":100", "\"max\":1e999")).is_none());
      assert!(Offer::parse(&offer.replace("\"local-time\"", "\"secret\"")).is_none());
      assert!(Offer::parse(&offer.replace("\"max\":100", "\"max\":100,\"max\":110")).is_none());
   }

   #[test]
   fn choice_offers_are_unique_bounded_and_manual_only() {
      fn parse(values: serde_json::Value, flags: &[(&str, bool)]) -> Option<Offer> {
         let mut key = serde_json::json!({"key":"gesture","kind":{"type":"choice","values":values},"write":true});
         for (flag, value) in flags { key[*flag] = serde_json::Value::Bool(*value); }
         Offer::parse(&serde_json::json!({"suite":"x.y","coordinator":"Coordinator","keys":[key]}).to_string())
      }

      let values = serde_json::json!(["EDIT", "COPY_LINK"]);
      let offer = parse(values.clone(), &[]).unwrap();
      assert!(offer.keys[0].accepts(&SettingValue::Choice("COPY_LINK".to_owned())));
      assert!(!offer.keys[0].accepts(&SettingValue::Choice("REPLY".to_owned())));
      assert!(!offer.keys[0].accepts(&SettingValue::Number(0.0)));
      assert!(parse(values.clone(), &[("integer-only", true)]).is_none());
      assert!(parse(values, &[("sync", true)]).is_none());
      for invalid in [
         serde_json::json!([]),
         serde_json::json!(["EDIT", "EDIT"]),
         serde_json::json!(["EDIT", 4]),
         serde_json::json!(["EDIT", ""]),
         serde_json::json!(["EDIT", "123"]),
         serde_json::json!(["EDIT", "COPY LINK"]),
         serde_json::json!(["EDIT", "COPY\nLINK"]),
         serde_json::json!(["EDIT", "ÉDIT"]),
         serde_json::json!(["A".repeat(MAX_CHOICE_BYTES + 1)]),
         serde_json::json!((0..=MAX_CHOICES).map(|index| format!("Value{index}")).collect::<Vec<_>>()),
      ] {
         assert!(parse(invalid, &[]).is_none());
      }
      assert!(parse(serde_json::json!(["A".repeat(MAX_CHOICE_BYTES)]), &[]).is_some());
   }

   #[test]
   fn local_time_returns_only_whole_minutes_and_never_exposes_strings() {
      for (text, minutes) in [("00:00", 0.0), ("22:40", 1360.0), ("23:59", 1439.0)] {
         assert_eq!(local_time(text), Some(SettingValue::Number(minutes)));
      }
      assert_eq!(clock_text(1360.0).as_deref(), Some("22:40"));
      for value in [-1.0, 1440.0, 123.5, f64::NAN] {
         assert_eq!(clock_text(value), None);
      }
      for text in ["24:00", "12:60", "1:03", " 12:45", "12:45\n", "１２:４５", "secret"] {
         assert_eq!(local_time(text), None);
      }
   }
}
