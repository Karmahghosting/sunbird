//! JavaScript rows in the same native GIF picker that WIT plugins use.

use std::sync::Arc;

use phoenix_runtime::{
   ChoiceSpec,
   PickedGif,
   js::granted,
   permissions::Permissions,
   wasm::actions::GifAction,
};
use rquickjs::{
   CatchResultExt,
   Ctx,
   Exception,
   Function,
   Object,
   Value,
};

use super::Desktop;

pub struct DesktopGifAction<'js> {
   registration: GifAction,
   pub plugin:   String,
   grant:        Arc<Permissions>,
   on_press:     Function<'js>,
}

fn owns(ctx: &Ctx<'_>, owner: &str, grant: &Arc<Permissions>) -> bool {
   granted(ctx, owner).is_some_and(|current| Arc::ptr_eq(&current, grant))
}

fn gif_value<'js>(ctx: &Ctx<'js>, gif: PickedGif) -> rquickjs::Result<Object<'js>> {
   let item = Object::new(ctx.clone())?;
   item.set("url", gif.url)?;
   if let Some(src) = gif.src {
      item.set("src", src)?;
   }
   item.set("width", gif.width)?;
   item.set("height", gif.height)?;
   Ok(item)
}

fn dispatch(id: u64, gif: PickedGif) {
   // The native row can report inline. Run guest code off Discord's UI thread.
   let worker = std::thread::Builder::new()
      .name("sunbird-js-gif-action".to_owned())
      .spawn(move || {
         let Some(engine) = phoenix_runtime::engine() else { return };
         engine.with(|ctx| {
            let Some((plugin, grant, on_press)) = ctx.userdata::<Desktop<'_>>().and_then(|registry| {
               let actions = registry.gif_actions.borrow();
               let entry = actions.iter().find(|entry| entry.registration.id() == id)?;
               Some((entry.plugin.clone(), Arc::clone(&entry.grant), entry.on_press.clone()))
            }) else {
               return;
            };
            if !owns(&ctx, &plugin, &grant) {
               return;
            }
            let result = gif_value(&ctx, gif).and_then(|item| on_press.call::<_, Value<'_>>((item,)));
            if result.catch(&ctx).is_err() {
               log::error!("[{plugin}] addGifAction onPress failed");
            }
         });
      });
   if let Err(error) = worker {
      log::warn!("gif menu: starting the JS press thread: {error}");
   }
}

fn valid_label(label: &str) -> bool {
   !label.is_empty()
      && !label.chars().any(|ch| ch.is_control())
      && label.encode_utf16().take(129).count() <= 128
}

fn add<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   grant: &Arc<Permissions>,
   options: &Object<'js>,
) -> rquickjs::Result<Function<'js>> {
   let title = options.get::<_, String>("label")?;
   let label = title.trim();
   if !valid_label(label) {
      return Err(Exception::throw_type(ctx, "GIF actions need a single-line menu label of up to 128 UTF-16 units"));
   }
   let on_press = options.get::<_, Function<'js>>("onPress")?;
   // Option getters can run guest code, so check the same grant after reading them.
   if !owns(ctx, plugin, grant) {
      return Err(Exception::throw_message(ctx, "addGifAction requires a loaded plugin"));
   }
   let registry = ctx.userdata::<Desktop<'js>>()
      .ok_or_else(|| Exception::throw_internal(ctx, "no desktop registry"))?;
   let row = ChoiceSpec { label: label.to_owned(), icon: None, danger: false };
   let registration = GifAction::register_js(plugin, row, dispatch)
      .map_err(|error| Exception::throw_message(ctx, &format!("addGifAction: {error:?}")))?;
   let id = registration.id();
   let remove = Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      if let Some(registry) = ctx.userdata::<Desktop<'_>>() {
         registry.gif_actions.borrow_mut().retain(|entry| entry.registration.id() != id);
      }
   })?;
   registry.gif_actions.borrow_mut().push(DesktopGifAction {
      registration,
      plugin: plugin.to_owned(),
      grant: Arc::clone(grant),
      on_press,
   });
   Ok(remove)
}

pub(super) fn bind<'js>(ctx: &Ctx<'js>, ui: &Object<'js>, plugin: &str) -> rquickjs::Result<()> {
   if !crate::gif_menu::supported() {
      return Ok(());
   }
   let Some(grant) = granted(ctx, plugin) else {
      return Ok(());
   };
   let owner = plugin.to_owned();
   ui.set(
      "addGifAction",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         add(&ctx, &owner, &grant, &options)
      })?,
   )
}

#[cfg(test)]
mod tests {
   use rquickjs::{Context, Runtime};

   use super::*;

   #[test]
   fn the_public_gif_object_contains_only_the_selected_item_and_optional_preview() {
      let runtime = Runtime::new().unwrap();
      Context::full(&runtime).unwrap().with(|ctx| {
         let mut gif = PickedGif {
            url: "https://tenor.com/view/fixture".to_owned(), src: None, width: 0, height: 0,
         };
         let item = gif_value(&ctx, gif.clone()).unwrap();
         assert!(!item.contains_key("src").unwrap());
         assert_eq!(item.get::<_, String>("url").unwrap(), gif.url);
         gif.src = Some("https://media.tenor.com/fixture.gif".to_owned());
         gif.width = 120;
         gif.height = 96;
         let item = gif_value(&ctx, gif).unwrap();
         assert_eq!(item.get::<_, String>("src").unwrap(), "https://media.tenor.com/fixture.gif");
         assert_eq!(item.get::<_, u32>("width").unwrap(), 120);
         assert_eq!(item.get::<_, u32>("height").unwrap(), 96);
      });
   }

   #[test]
   fn checks_the_native_label_in_utf16_units() {
      assert!(valid_label("Ranger dans un dossier GIF"));
      assert!(valid_label(&"🎞".repeat(64)));
      assert!(!valid_label(&"🎞".repeat(65)));
      assert!(!valid_label("Première ligne\nDeuxième ligne"));
      assert!(!valid_label(""));
   }

   #[test]
   fn does_not_publish_the_api_without_the_native_picker() {
      let runtime = Runtime::new().unwrap();
      Context::full(&runtime).unwrap().with(|ctx| {
         let ui = Object::new(ctx.clone()).unwrap();
         bind(&ctx, &ui, "fixture").unwrap();
         assert!(!ui.contains_key("addGifAction").unwrap());
      });
   }
}
