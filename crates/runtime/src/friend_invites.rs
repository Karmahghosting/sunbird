//! Only friend links owned by the selected Discord account. No caller-supplied route or payload.
use serde_json::Value;

pub const PATH: &str = "/users/@me/invites";

#[derive(Clone, Copy)]
pub enum Change {
   Create,
   RevokeAll,
}

impl Change {
   pub const fn request(self) -> (&'static str, &'static [u8]) {
      match self {
         Self::Create => ("POST", b"{}"),
         Self::RevokeAll => ("DELETE", b""),
      }
   }

   pub(crate) fn confirmed(self, owner: u64, status: i32, body: &[u8]) -> bool {
      if owner == 0 || !matches!(status, 200 | 201) || body.len() > 64 * 1024 {
         return false;
      }
      let Ok(json) = serde_json::from_slice::<Value>(body) else { return false };
      let expected = owner.to_string();
      let valid = |row: &Value| {
         row["type"].as_u64() == Some(2)
            && row["inviter"]["id"].as_str() == Some(expected.as_str())
            && row["code"].as_str().is_some_and(|code| {
               (2..=32).contains(&code.len())
                  && code.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
            })
      };
      match self {
         Self::Create => valid(&json),
         Self::RevokeAll => status == 200 && json.as_array().is_some_and(|rows| rows.len() <= 50 && rows.iter().all(valid)),
      }
   }
}

#[cfg(test)]
mod tests {
   use super::Change::*;

   #[test]
   fn fixed_routes_and_account_scoped_acknowledgements() {
      assert_eq!(super::PATH, "/users/@me/invites");
      assert_eq!(Create.request(), ("POST", &b"{}"[..]));
      assert_eq!(RevokeAll.request(), ("DELETE", &b""[..]));
      let invite = r#"{"type":2,"inviter":{"id":"42"},"code":"ab_C-def"}"#;
      let list = format!("[{invite}]");
      assert!(Create.confirmed(42, 201, invite.as_bytes()));
      assert!(RevokeAll.confirmed(42, 200, list.as_bytes()));
      assert!(RevokeAll.confirmed(42, 200, b"[]"));
      assert!(!Create.confirmed(42, 200, list.as_bytes()));
      assert!(!RevokeAll.confirmed(42, 200, invite.as_bytes()));
      assert!(!Create.confirmed(41, 200, invite.as_bytes()));
      assert!(!RevokeAll.confirmed(41, 200, list.as_bytes()));
      assert!(!Create.confirmed(42, 429, invite.as_bytes()));
      assert!(!Create.confirmed(42, 200, invite.replace("ab_C-def", "../").as_bytes()));
      assert!(!Create.confirmed(42, 200, invite.replace(":2,", ":0,").as_bytes()));
      assert!(!RevokeAll.confirmed(42, 200, b"invalid"));
      assert!(!RevokeAll.confirmed(42, 200, &vec![b' '; 65537]));
   }
}
