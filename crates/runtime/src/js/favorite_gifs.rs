//! JavaScript's account-pinned view of the native GIF favorites reader.

use std::sync::Arc;

use rquickjs::{
   Array,
   Ctx,
   Exception,
   Function,
   Object,
   Promise,
   Value,
};

use crate::{
   discord::ForegroundSession,
   favorites::{
      FavoriteGif,
      FavoritesError,
      favorite_gifs_for_session,
   },
   js::{
      background::{
         Settlement,
         in_background,
      },
      granted,
   },
   permissions::{
      Permission,
      Permissions,
   },
};

const SESSION_CHANGED: &str = "The active account, session or plugin changed during the favorites read";

struct Scope {
   owner:   String,
   grant:   Arc<Permissions>,
   session: ForegroundSession,
}

impl Scope {
   fn is_current(&self, ctx: &Ctx<'_>) -> bool {
      owns(ctx, &self.owner, &self.grant)
         && crate::platform()
            .and_then(|platform| platform.discord_foreground_session(self.session.selection.account))
            .as_ref()
            == Some(&self.session)
   }
}

fn owns(ctx: &Ctx<'_>, owner: &str, grant: &Arc<Permissions>) -> bool {
   granted(ctx, owner).is_some_and(|current| Arc::ptr_eq(&current, grant))
}

fn account_id(input: &str) -> Option<u64> {
   let account = input.parse::<u64>().ok()?;
   (account != 0 && account.to_string() == input).then_some(account)
}

fn while_current<T>(live: impl Fn() -> bool, read: impl FnOnce() -> T) -> Option<T> {
   if !live() {
      return None;
   }
   let result = read();
   live().then_some(result)
}

pub struct FavoriteGifsRead {
   scope:  Scope,
   result: Option<Result<Vec<FavoriteGif>, FavoritesError>>,
}

impl FavoriteGifsRead {
   pub(super) fn project<'js>(self, ctx: &Ctx<'js>) -> rquickjs::Result<Result<Value<'js>, String>> {
      let live = || self.scope.is_current(ctx);
      if !live() {
         return Ok(Err(SESSION_CHANGED.to_owned()));
      }
      match self.result {
         Some(Ok(gifs)) => while_current(live, || favorite_array(ctx, gifs))
            .map_or_else(|| Ok(Err(SESSION_CHANGED.to_owned())), |result| result.map(Ok)),
         Some(Err(error)) => Ok(Err(error.to_string())),
         None => Ok(Err(SESSION_CHANGED.to_owned())),
      }
   }
}

fn favorite_array<'js>(ctx: &Ctx<'js>, gifs: Vec<FavoriteGif>) -> rquickjs::Result<Value<'js>> {
   let array = Array::new(ctx.clone())?;
   for (index, gif) in gifs.into_iter().enumerate() {
      let item = Object::new(ctx.clone())?;
      item.set("url", gif.url)?;
      item.set("src", gif.src)?;
      item.set("width", gif.width)?;
      item.set("height", gif.height)?;
      array.set(index, item)?;
   }
   Ok(array.into_value())
}

fn rejected<'js>(ctx: &Ctx<'js>, message: &str) -> rquickjs::Result<Promise<'js>> {
   let (promise, _, reject) = ctx.promise()?;
   reject.call::<_, ()>((Exception::from_message(ctx.clone(), message)?,))?;
   Ok(promise)
}

pub(super) fn add<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   api: &Object<'js>,
   permissions: &Arc<Permissions>,
) -> rquickjs::Result<()> {
   if !permissions.allows(Permission::DiscordRead) {
      return Ok(());
   }
   let owner = plugin.to_owned();
   let grant = Arc::clone(permissions);
   api.set(
      "favoriteGifsForAccount",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, expected: String| {
         if !owns(&ctx, &owner, &grant) {
            return rejected(&ctx, SESSION_CHANGED);
         }
         let Some(account) = account_id(&expected) else {
            return rejected(&ctx, "Expected a decimal Discord account ID");
         };
         let Some(session) = crate::platform()
            .and_then(|platform| platform.discord_foreground_session(account))
            .filter(|session| session.selection.account == account)
         else {
            return rejected(&ctx, "No verified session for this foreground account");
         };
         let scope = Scope {
            owner: owner.clone(),
            grant: Arc::clone(&grant),
            session,
         };
         in_background(&ctx, &owner, move || {
            let result = while_current(
               || crate::engine().is_some_and(|engine| engine.with(|ctx| scope.is_current(&ctx))),
               || favorite_gifs_for_session(&scope.session),
            );
            Settlement::FavoriteGifs(FavoriteGifsRead { scope, result })
         })
      })?,
   )
}

#[cfg(test)]
mod tests {
   use std::cell::Cell;

   use rquickjs::{
      Context,
      Runtime,
   };

   use super::*;

   #[test]
   fn expected_account_uses_exact_snowflake_strings() {
      assert_eq!(account_id("9007199254740997"), Some(9_007_199_254_740_997));
      for input in ["", "0", "042", "+42", "42 ", "18446744073709551616"] {
         assert_eq!(account_id(input), None);
      }
   }

   #[test]
   fn a_stale_stamp_never_dispatches_and_a_changed_stamp_discards_success() {
      assert_eq!(
         while_current(|| false, || panic!("stale request reached the provider")),
         None::<Vec<u64>>
      );
      let stamp = Cell::new(1);
      let result = while_current(
         || stamp.get() == 1,
         || {
            stamp.set(2);
            vec![42]
         },
      );
      assert_eq!(result, None);
      assert_eq!(while_current(|| true, Vec::<u32>::new), Some(Vec::new()));
   }

   #[test]
   fn the_managed_binding_is_read_only_and_refuses_a_detached_plugin() {
      let runtime = Runtime::new().unwrap();
      let context = Context::full(&runtime).unwrap();
      context.with(|ctx| {
         let api = Object::new(ctx.clone()).unwrap();
         let write_only = Arc::new("// @permissions discord-write\n".parse::<Permissions>().unwrap());
         add(&ctx, "fixture", &api, &write_only).unwrap();
         assert!(!api.contains_key("favoriteGifsForAccount").unwrap());

         let read = Arc::new("// @permissions discord-read\n".parse::<Permissions>().unwrap());
         add(&ctx, "fixture", &api, &read).unwrap();
         ctx.globals().set("fixture", api).unwrap();
         let promise: Promise<'_> = ctx.eval(r#"fixture.favoriteGifsForAccount("42")"#).unwrap();
         assert!(matches!(promise.result::<Value<'_>>(), Some(Err(rquickjs::Error::Exception))));
         let error = ctx.catch();
         let message: String = error.as_object().unwrap().get("message").unwrap();
         assert_eq!(message, SESSION_CHANGED);
      });
   }

   #[test]
   fn projection_keeps_provider_order_and_the_four_public_fields() {
      let runtime = Runtime::new().unwrap();
      let context = Context::full(&runtime).unwrap();
      context.with(|ctx| {
         let gifs = vec![FavoriteGif::fixture("zebra", 16), FavoriteGif::fixture("anchor", 32)];
         ctx.globals().set("fixture", favorite_array(&ctx, gifs).unwrap()).unwrap();
         let encoded: String = ctx.eval("JSON.stringify(fixture)").unwrap();
         assert_eq!(
            encoded,
            concat!(
               r#"[{"url":"https://example.invalid/zebra","src":"https://example.invalid/zebra.gif","width":16,"height":24},"#,
               r#"{"url":"https://example.invalid/anchor","src":"https://example.invalid/anchor.gif","width":32,"height":24}]"#
            )
         );
      });
   }
}
