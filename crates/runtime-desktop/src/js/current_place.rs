//! Context from the foreground account's own desktop cache.

use std::path::Path;

use phoenix_runtime::{
   Here,
   store::{
      self,
      Cell,
      Rows,
      SessionSelection,
   },
};
use rquickjs::{
   Ctx,
   Object,
   Value,
};
use serde::Deserialize;

const PLACE_SQL: &str = r#"
WITH place AS MATERIALIZED (
   SELECT
      (SELECT CAST(v AS TEXT) FROM meta WHERE k = 'me') AS owner,
      (SELECT CASE WHEN json_valid(CAST(v AS TEXT))
         THEN json_extract(CAST(v AS TEXT), '$.channel_id') END
         FROM meta WHERE k = 'selected') AS channel
)
SELECT owner, channel, channels.k AS key, channels.v AS doc
FROM place JOIN channels ON channels.k LIKE '%:' || substr('00000000000000000000' || channel, -20)
WHERE typeof(channel) = 'text' AND length(channel) BETWEEN 1 AND 20
   AND channel NOT GLOB '*[^0-9]*'
LIMIT 2
"#;

#[derive(Deserialize)]
#[serde(untagged)]
enum Id {
   Text(String),
   Number(u64),
}

impl Id {
   fn value(&self) -> Option<u64> {
      match self {
         Self::Text(text) => canonical(text),
         Self::Number(value) => (*value != 0).then_some(*value),
      }
   }
}

pub(super) fn canonical(text: &str) -> Option<u64> {
   let value: u64 = text.parse().ok()?;
   (value != 0 && value.to_string() == text).then_some(value)
}

fn place_from_rows(rows: &Rows, account: u64, guild_voice_only: bool) -> Option<(String, Option<String>)> {
   #[derive(Deserialize)]
   struct Owner {
      id: Id,
   }

   #[derive(Deserialize)]
   struct Channel {
      id:       Id,
      guild_id: Option<Id>,
      #[serde(rename = "type")]
      kind:     u16,
      #[serde(default)]
      deleted:  bool,
   }

   if rows.rows.len() != 1 {
      return None;
   }
   let text = |name| rows.first(name).and_then(Cell::text);
   let owner: Owner = serde_json::from_str(text("owner")?).ok()?;
   let selected = text("channel")?;
   let id = canonical(selected)?;
   let (guild_key, _) = text("key")?.split_once(':')?;
   let guild: u64 = guild_key.parse().ok()?;
   let channel: Channel = serde_json::from_str(text("doc")?).ok()?;
   if owner.id.value() != Some(account)
      || text("key")? != format!("{guild:020}:{id:020}")
      || channel.id.value() != Some(id)
      || channel.deleted
      || (guild == 0) != matches!(channel.kind, 1 | 3)
      || (guild_voice_only && (guild == 0 || !matches!(channel.kind, 2 | 13)))
      || channel
         .guild_id
         .is_some_and(|declared| guild == 0 || declared.value() != Some(guild))
   {
      return None;
   }
   Some((selected.to_owned(), (guild != 0).then(|| guild.to_string())))
}

pub(super) fn verified_place(files: &Path) -> Option<(SessionSelection, Here)> {
   verified_place_with_kind(files, false)
}

#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) fn matches_guild_place(
   files: &Path,
   session: &SessionSelection,
   expected: phoenix_runtime::profile_images::GuildPlace,
) -> bool {
   verified_place(files).is_some_and(|(current, place)| {
      current == *session && place.channel.as_deref().and_then(canonical) == Some(expected.channel.get())
         && place.guild.as_deref().and_then(canonical) == Some(expected.guild.get())
   })
}

/// Verifies a selected server voice or stage channel. Selection does not prove a joined call.
#[cfg(all(windows, target_arch = "x86_64"))]
pub(super) fn verified_guild_voice_place(files: &Path) -> Option<(SessionSelection, Here)> {
   let (selection, place) = verified_place_with_kind(files, true)?;
   place.guild.as_ref()?;
   Some((selection, place))
}

fn verified_place_with_kind(files: &Path, guild_voice_only: bool) -> Option<(SessionSelection, Here)> {
   let selection = store::session_selection(files)?;
   let account = selection.account;
   let me = account.to_string();
   let database = files.join("store").join(&me).join("cache.sqlite");
   let place = store::sqlite_without_wait(&database, PLACE_SQL, &[])
      .ok()
      .and_then(|rows| place_from_rows(&rows, account, guild_voice_only));
   // Opening settings can race an account switch, even when both accounts have
   // the same selected channel. Check the selection record, not just its id.
   if store::session_selection(files).as_ref() != Some(&selection) {
      return None;
   }
   let (channel, guild) = place.map_or((None, None), |(channel, guild)| (Some(channel), guild));
   Some((selection, Here { channel, guild, me: Some(me) }))
}

pub(super) fn object(ctx: Ctx<'_>) -> rquickjs::Result<Object<'_>> {
   encode(
      &ctx,
      phoenix_runtime::state()
         .and_then(|state| verified_place(&state.files_dir()))
         .map_or_default(|(_, place)| place),
   )
}

fn encode<'js>(ctx: &Ctx<'js>, here: Here) -> rquickjs::Result<Object<'js>> {
   let result = Object::new(ctx.clone())?;
   for (name, value) in [
      ("channelId", here.channel),
      ("guildId", here.guild),
      ("currentUserId", here.me),
   ] {
      match value {
         Some(id) => result.set(name, id)?,
         None => result.set(name, Value::new_null(ctx.clone()))?,
      }
   }
   Ok(result)
}

#[cfg(test)]
mod tests {
   use super::*;

   const OWNER: u64 = 12345678901234567890;
   const CHANNEL: &str = "12345678901234567891";
   const GUILD: &str = "12345678901234567892";

   fn rows(guild: &str, body: &str) -> Rows {
      let key = format!("{guild:0>20}:{CHANNEL:0>20}");
      Rows {
         columns: ["owner", "channel", "key", "doc"].map(str::to_owned).into(),
         rows: vec![vec![
            Cell::Text(format!(r#"{{"id": "{OWNER}"}}"#)),
            Cell::Text(CHANNEL.to_owned()),
            Cell::Text(key),
            Cell::Blob(body.as_bytes().to_vec()),
         ]],
      }
   }

   #[test]
   fn returns_only_the_verified_channel_and_guild() {
      let input = rows(
         GUILD,
         &format!(r#"{{"id": "{CHANNEL}", "guild_id": "{GUILD}", "type": 0}}"#),
      );
      assert_eq!(
         place_from_rows(&input, OWNER, false),
         Some((CHANNEL.into(), Some(GUILD.into())))
      );
      assert_eq!(place_from_rows(&input, OWNER + 1, false), None);
      let direct = rows(
         "0",
         &format!(r#"{{"id": {CHANNEL}, "guild_id": null, "type": 3}}"#),
      );
      assert_eq!(place_from_rows(&direct, OWNER, false), Some((CHANNEL.into(), None)));
      assert_eq!(place_from_rows(&direct, OWNER, true), None);
   }

   #[test]
   fn the_voice_selection_refuses_text_and_foreign_rooms() {
      for kind in [0, 2, 13] {
         let input = rows(GUILD, &format!(r#"{{"id": "{CHANNEL}", "guild_id": "{GUILD}", "type": {kind}}}"#));
         assert_eq!(place_from_rows(&input, OWNER, true).is_some(), kind != 0);
         assert_eq!(place_from_rows(&input, OWNER + 1, true), None);
      }
   }

   #[test]
   fn refuses_inconsistent_or_ambiguous_channel_cache() {
      for (guild, body) in [
         ("0", format!(r#"{{"id": "{CHANNEL}", "type": 0}}"#)),
         (GUILD, format!(r#"{{"id": "{CHANNEL}", "type": 1}}"#)),
         (
            GUILD,
            format!(r#"{{"id": "{CHANNEL}", "type": 0, "guild_id": "10"}}"#),
         ),
         (
            GUILD,
            format!(r#"{{"id": "{CHANNEL}", "type": 0, "deleted": true}}"#),
         ),
         (GUILD, r#"{"id": "10", "type": 0}"#.to_owned()),
      ] {
         assert_eq!(place_from_rows(&rows(guild, &body), OWNER, false), None);
      }
      let mut duplicate = rows(GUILD, &format!(r#"{{"id":"{CHANNEL}","type":0}}"#));
      duplicate.rows.push(vec![]);
      assert_eq!(place_from_rows(&duplicate, OWNER, false), None);
   }

   #[test]
   fn projects_snowflakes_as_strings_and_missing_context_as_null() {
      let runtime = rquickjs::Runtime::new().unwrap();
      let context = rquickjs::Context::full(&runtime).unwrap();
      context.with(|ctx| {
         let value = encode(&ctx, Here {
            me: Some(OWNER.to_string()),
            ..Here::default()
         })
         .unwrap();
         assert_eq!(value.get::<_, String>("currentUserId").unwrap(), OWNER.to_string());
         assert!(value.get::<_, Value>("channelId").unwrap().is_null());
         assert!(value.get::<_, Value>("guildId").unwrap().is_null());
      });
   }

   #[test]
   fn desktop_js_exposes_the_context_even_before_startup() {
      use rquickjs::CatchResultExt;

      let runtime = rquickjs::Runtime::new().unwrap();
      let context = rquickjs::Context::full(&runtime).unwrap();
      context.with(|ctx| {
         ctx.store_userdata(crate::js::Desktop::default()).unwrap_or_else(|_| panic!("fixture registry"));
         let ui = crate::js::ui::desktop_ui_object(&ctx, "context-fixture").catch(&ctx).unwrap();
         let read: rquickjs::Function = ui.get("currentPlace").unwrap();
         let value: Object = read.call(()).unwrap();
         assert!(value.get::<_, Value>("currentUserId").unwrap().is_null());
         assert!(value.get::<_, Value>("channelId").unwrap().is_null());
         assert!(value.get::<_, Value>("guildId").unwrap().is_null());
      });
   }
}
