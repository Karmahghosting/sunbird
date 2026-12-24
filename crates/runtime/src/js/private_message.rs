//! Foreground private-channel metadata for synchronous notification filters.

use rquickjs::{Ctx, Object, Value};
use crate::store::{self, Cell, Rows};

// Read the cache before messageCreate is handled. Both range bounds use
// the same channel prefix. Missing read state must not mean "already read".
const SQL: &str = r"
WITH channel AS (
   SELECT CAST(v AS TEXT) AS doc FROM channels WHERE k = ?2
), seen AS (
   SELECT json_extract(CAST(v AS TEXT), '$.ack_message_id') AS ack
   FROM read_states WHERE k = ?3
), latest AS (
   SELECT ?3 || ':' || substr('00000000000000000000' || ack, -20) AS key FROM seen
   WHERE typeof(ack) = 'text' AND length(ack) BETWEEN 1 AND 20 AND ack NOT GLOB '*[^0-9]*'
)
SELECT json_extract(doc, '$.type') AS kind,
   (SELECT ?4 <= latest.key OR EXISTS (
      SELECT 1 FROM messages WHERE k > latest.key AND k < ?4
   ) FROM latest) AS unread
FROM channel WHERE json_extract(doc, '$.id') = ?5
   AND json_extract(doc, '$.guild_id') IS NULL
   AND json_extract(doc, '$.parent_id') IS NULL
   AND json_extract(doc, '$.deleted_at') IS NULL
   AND coalesce(json_extract(doc, '$.redacted'), 0) = 0
   AND json_type(doc, '$.type') = 'integer'
   AND json_extract(doc, '$.type') IN (1, 3)
   AND coalesce(json_extract(doc, '$.deleted'), 0) = 0
   AND coalesce(json_extract(doc, '$.unavailable'), 0) = 0
   AND EXISTS (SELECT 1 FROM meta WHERE k = 'me' AND json_extract(CAST(v AS TEXT), '$.id') = ?1)
";

fn id(text: &str) -> Option<u64> {
   let value: u64 = text.parse().ok()?;
   (value > 0 && value.to_string() == text).then_some(value)
}

fn read(files: &std::path::Path, channel: &str, message: &str) -> Option<(u64, Rows)> {
   let channel = id(channel)?;
   let message = id(message)?;
   let session = store::session_selection(files)?;
   let account = session.account;
   let db = files.join("store").join(account.to_string()).join("cache.sqlite");
   let args = [
      account.to_string(), format!("{:020}:{channel:020}", 0), format!("{channel:020}"),
      format!("{channel:020}:{message:020}"), channel.to_string(),
   ];
   let rows = store::sqlite_without_wait(&db, SQL, &args).ok()?;
   (store::session_selection(files)? == session).then_some((account, rows))
}

pub(super) fn lookup(ctx: Ctx<'_>, channel: String, message: String) -> rquickjs::Result<Value<'_>> {
   let Some((account, rows)) = read(&super::state().files_dir(), &channel, &message) else {
      return Ok(Value::new_null(ctx));
   };
   let Some(Cell::Integer(kind @ (1 | 3))) = rows.first("kind") else {
      return Ok(Value::new_null(ctx));
   };
   let result = Object::new(ctx.clone())?;
   result.set("accountId", account.to_string())?;
   result.set("kind", *kind)?;
   if let Some(Cell::Integer(unread)) = rows.first("unread") {
      result.set("hasUnread", *unread == 1)?;
   } else {
      result.set("hasUnread", Value::new_null(ctx))?;
   }
   Ok(result.into_value())
}

#[cfg(test)]
mod tests {
   use rusqlite::{Connection, OptionalExtension, params};

   #[test]
   fn private_message_scope_checks_owner_channel_and_ack_range() {
      let db = Connection::open_in_memory().unwrap();
      db.execute_batch(r#"
         CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT);
         CREATE TABLE channels (k TEXT PRIMARY KEY, v TEXT);
         CREATE TABLE read_states (k TEXT PRIMARY KEY, v TEXT);
         CREATE TABLE messages (k TEXT PRIMARY KEY, v TEXT);
         INSERT INTO meta VALUES ('me','{"id":"42"}');
         INSERT INTO channels VALUES ('0:1','{"id":"1","type":3}');
         INSERT INTO messages VALUES ('00000000000000000001:00000000000000000012','{}');
      "#).unwrap();
      let check = |owner: &str, msg: u64| {
         db.query_row(super::SQL, params![owner, "0:1", "00000000000000000001",
            format!("00000000000000000001:{msg:020}"), "1"],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<bool>>(1)?))).optional().unwrap()
      };
      assert_eq!(check("42", 13), Some((3, None)));
      db.execute_batch(r#"INSERT INTO read_states VALUES ('00000000000000000001','{"ack_message_id":"11"}')"#).unwrap();
      assert_eq!(check("42", 12), Some((3, Some(false))));
      assert_eq!(check("42", 13), Some((3, Some(true))));
      assert_eq!(check("42", 11), Some((3, Some(true))));
      assert_eq!(check("41", 13), None);
      for invalid in [r#""redacted":true"#, r#""parent_id":"12""#, r#""deleted_at":"2026-03-22""#] {
         let channel = format!(r#"{{"id":"1","type":3,{invalid}}}"#);
         db.execute("UPDATE channels SET v = ?1", params![channel]).unwrap();
         assert_eq!(check("42", 13), None);
      }
      db.execute_batch(r#"UPDATE channels SET v = '{"id":"1","type":0,"guild_id":"8"}'"#).unwrap();
      assert_eq!(check("42", 13), None);
      assert_eq!(super::id("00012"), None);
      assert_eq!(super::id("0"), None);
   }
}
