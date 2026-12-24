//! Expose only Spotify's show_activity flag. Connection IDs never leave the host.
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use phoenix_runtime::{discord::ForegroundSession, fetch::Response};
use serde::Deserialize;

const LIST: &str = "/users/@me/connections";

#[derive(Deserialize)]
struct Connection {
   #[serde(rename = "type")]
   service: String,
   id: String,
   show_activity: Option<bool>,
}

fn read(response: Response) -> Option<(String, bool)> {
   if response.status != 200 || response.body.len() > 256 * 1024 {
      return None;
   }
   let rows = serde_json::from_slice::<Vec<Connection>>(&response.body).ok()?;
   let mut matches = rows.into_iter().filter(|row| row.service == "spotify");
   let row = matches.next()?;
   if matches.next().is_some() || !(1..=128).contains(&row.id.len())
      || !row.id.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
      || matches!(row.id.as_str(), "." | "..")
   {
      return None;
   }
   Some((row.id, row.show_activity?))
}

fn apply(
   change: Option<(bool, bool)>,
   mut get: impl FnMut() -> Option<Response>,
   patch: impl FnOnce(&str, &[u8]) -> Option<Response>,
) -> Option<bool> {
   let (id, current) = read(get()?)?;
   let Some((expected, desired)) = change else { return Some(current) };
   // A concurrent edit from another device must be seen before trying again.
   if current != expected || current == desired {
      return None;
   }
   let path = format!("{LIST}/spotify/{id}");
   let body: &[u8] = if desired { br#"{"show_activity":true}"# } else { br#"{"show_activity":false}"# };
   if !matches!(patch(&path, body)?.status, 200 | 204) {
      return None;
   }
   let (actual, visible) = read(get()?)?;
   (actual == id && visible == desired).then_some(visible)
}

pub(crate) fn for_session(
   scope: &ForegroundSession, change: Option<(bool, bool)>, live: Arc<AtomicBool>,
) -> Option<bool> {
   let active = || live.load(Ordering::Acquire)
      && super::foreground_session(scope.selection.account).as_ref() == Some(scope);
   let result = apply(change,
      || {
         if !active() { return None; }
         super::read_for_session(scope, LIST).ok()
      },
      |path, body| {
         if !active() { return None; }
         super::patch_scoped_json(scope, path, body, Arc::clone(&live), None, false).ok()
      },
   )?;
   active().then_some(result)
}

#[cfg(test)]
mod tests {
   use super::*;
   use std::cell::Cell;

   fn data(json: &str) -> Response {
      Response { status: 200, headers: vec![], body: json.as_bytes().to_vec() }
   }

   const ON: &str = r#"[{"type":"spotify","id":"abc_12","show_activity":true}]"#;
   const OFF: &str = r#"[{"type":"spotify","id":"abc_12","show_activity":false}]"#;

   #[test]
   fn ambiguous_ids_and_missing_visibility_never_trigger_a_write() {
      for body in ["[]", ON, "{}", r#"[{"type":"spotify","id":"x"}]"#,
         r#"[{"type":"spotify","id":"../x","show_activity":false}]"#,
         r#"[{"type":"spotify","id":"abc","show_activity":false},{"type":"spotify","id":"def","show_activity":true}]"#,
         r#"[{"type":"other","id":"abc","show_activity":false}]"#] {
         assert_eq!(apply(Some((false, true)), || Some(data(body)), |_, _| panic!()), None);
      }
      assert_eq!(apply(None, || Some(data(OFF)), |_, _| panic!()), Some(false));
   }

   #[test]
   fn changes_only_one_preference_and_requires_a_matching_second_read() {
      for (after, expected) in [(OFF, Some(false)), (ON, None), ("[]", None)] {
         let count = Cell::new(0);
         let mut reads = [ON, after].into_iter();
         assert_eq!(apply(Some((true, false)), || Some(data(reads.next()?)), |path, body| {
            assert_eq!(path, "/users/@me/connections/spotify/abc_12");
            assert_eq!(body, br#"{"show_activity":false}"#);
            count.set(count.get() + 1);
            Some(data("{}"))
         }), expected);
         assert_eq!(count.get(), 1);
      }
      let replaced = ON.replace("abc_12", "other");
      let mut reads = [OFF, &replaced].into_iter();
      assert_eq!(apply(Some((false, true)), || Some(data(reads.next()?)), |_, body| {
         assert_eq!(body, br#"{"show_activity":true}"#);
         Some(data("{}"))
      }), None);
   }
}
