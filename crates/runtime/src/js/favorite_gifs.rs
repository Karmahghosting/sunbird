//! JavaScript's account-pinned view of the native GIF favorites reader.

use std::sync::Arc;

use rquickjs::{
   Array,
   Ctx,
   Function,
   Object,
   Value,
};

use crate::{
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
      foreground_read::{Scope, rejected, while_current},
   },
   permissions::{
      Permission,
      Permissions,
   },
};

const SESSION_CHANGED: &str = "The active account, session or plugin changed during the favorites read";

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
         let scope = match Scope::capture(&ctx, &owner, &grant, &expected, SESSION_CHANGED) {
            Ok(scope) => scope,
            Err(error) => return rejected(&ctx, error),
         };
         in_background(&ctx, &owner, move || {
            let result = scope.run(favorite_gifs_for_session);
            Settlement::FavoriteGifs(FavoriteGifsRead { scope, result })
         })
      })?,
   )
}

#[cfg(test)]
mod tests {
   use rquickjs::{
      Context,
      Promise,
      Runtime,
   };

   use super::*;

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
