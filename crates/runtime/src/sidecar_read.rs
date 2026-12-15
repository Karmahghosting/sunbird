//! Mutual, opt-in declarations for read-only native setting providers.

use std::{collections::{BTreeMap, BTreeSet}, sync::Arc, time::Duration};

use serde::Deserialize;

const MAX_PEERS: usize = 32;
const MAX_FIELDS: usize = 32;
const MAX_SHARE_BYTES: usize = 8192;

#[derive(Clone, Debug)]
pub(crate) struct Peer {
   pub suite:  String,
   pub sha256: String,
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

fn declarations(source: &str) -> Option<BTreeMap<String, Peer>> {
   let mut peers = BTreeMap::new();
   for (tag, value) in crate::banner(source) {
      if tag != "sidecar-read" { continue; }
      let mut parts = value.split_ascii_whitespace();
      let (suite, id, hash) = (parts.next()?, parts.next()?, parts.next()?);
      if parts.next().is_some() || !suite_id(suite) || !identifier(id)
         || hash.len() != 64 || !hash.bytes().all(|ch| matches!(ch, b'0'..=b'9' | b'a'..=b'f'))
         || peers.len() == MAX_PEERS || peers.contains_key(id)
      {
         return None;
      }
      peers.insert(id.to_owned(), Peer { suite: suite.to_owned(), sha256: hash.to_owned() });
   }
   (!peers.is_empty()).then_some(peers)
}

fn identifier(value: &str) -> bool {
   (1..=96).contains(&value.len())
      && value.as_bytes()[0].is_ascii_alphabetic()
      && value.bytes().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_'))
}

fn suite_id(value: &str) -> bool {
   value.len() <= 96 && value.contains('.') && value.split('.').all(identifier)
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
   _write:   bool,
   #[serde(default, rename = "sync")]
   _sync:    bool,
}

#[derive(Clone, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum Kind {
   Switch,
   Number { min: f64, max: f64 },
   LocalTime,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum SettingValue {
   Switch(bool),
   Number(f64),
}

impl Offer {
   pub(crate) fn parse(text: &str) -> Option<Self> {
      if text.len() > MAX_SHARE_BYTES { return None; }
      let offer: Self = serde_json::from_str(text).ok()?;
      let mut seen = BTreeSet::new();
      (suite_id(&offer.suite) && identifier(&offer.coordinator)
         && (1..=MAX_FIELDS).contains(&offer.keys.len())
         && offer.keys.iter().all(|field| {
            identifier(&field.key) && seen.insert(&field.key) && match field.kind {
               Kind::Number { min, max } => min.is_finite() && max.is_finite() && min <= max,
               _ => true,
            }
         })).then_some(offer)
   }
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
   fn local_time_returns_only_whole_minutes_and_never_exposes_strings() {
      for (text, minutes) in [("00:00", 0.0), ("22:40", 1360.0), ("23:59", 1439.0)] {
         assert_eq!(local_time(text), Some(SettingValue::Number(minutes)));
      }
      for text in ["24:00", "12:60", "1:03", " 12:45", "12:45\n", "１２:４５", "secret"] {
         assert_eq!(local_time(text), None);
      }
   }
}
