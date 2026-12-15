//! Windows settings pages whose actions belong to their original plugin and session.

use std::{
   collections::HashMap,
   sync::{
      Arc,
      atomic::{AtomicBool, Ordering},
   },
};

use phoenix_runtime::{
   account::ForegroundSelection,
   js::granted,
   permissions::Permissions,
};
use rquickjs::{CatchResultExt, Ctx, Exception, Function, Object, Value};

use super::{
   Desktop,
   ui::{NEXT_BTN, PageCallbacks, parse_page},
};
use crate::modal::{self, MAX_PAGE_INPUT, ModalButton, ModalSection, ScopedInput};

pub(super) struct ScopedPage<'js> {
   plugin:    String,
   grant:     Arc<Permissions>,
   session:   ForegroundSelection,
   actions:   HashMap<u64, Function<'js>>,
   on_close:  Option<Function<'js>>,
}

impl ScopedPage<'_> {
   fn is_current(&self, ctx: &Ctx<'_>) -> bool {
      granted(ctx, &self.plugin).is_some_and(|grant| Arc::ptr_eq(&self.grant, &grant))
         && self.session.is_current()
   }
}

fn remove_page<'js>(ctx: &Ctx<'js>, page: u64) -> Option<ScopedPage<'js>> {
   let desktop = ctx.userdata::<Desktop<'js>>()?;
   desktop.scoped_pages.borrow_mut().remove(&page)
}

pub(super) fn unload(desktop: &Desktop<'_>, plugin: &str) {
   let mut removed = Vec::new();
   desktop.scoped_pages.borrow_mut().retain(|id, page| {
      if page.plugin == plugin {
         removed.push(*id);
         false
      } else {
         true
      }
   });
   for id in removed {
      modal::revoke_scoped_page(id);
   }
}

struct Registration {
   page:      u64,
   dismissed: AtomicBool,
}

impl Registration {
   fn dismiss(&self) {
      if self.dismissed.swap(true, Ordering::AcqRel) {
         return;
      }
      if let Some(engine) = phoenix_runtime::engine() {
         engine.with(|ctx| {
            let Some(page) = remove_page(&ctx, self.page) else { return };
            if page.is_current(&ctx)
               && let Some(callback) = page.on_close
               && callback.call::<_, Value<'_>>(()).catch(&ctx).is_err()
            {
               log::error!("[{}] openRevocablePage onClose callback failed", page.plugin);
            }
         });
      }
   }
}

impl Drop for Registration {
   fn drop(&mut self) {
      if !self.dismissed.load(Ordering::Acquire) {
         let page = self.page;
         modal::page_work(move || {
            if let Some(engine) = phoenix_runtime::engine() {
               engine.with(|ctx| drop(remove_page(&ctx, page)));
            }
         });
      }
   }
}

fn open<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   options: &Object<'js>,
) -> rquickjs::Result<Object<'js>> {
   let grant = granted(ctx, plugin)
      .ok_or_else(|| Exception::throw_message(ctx, "Native page has no active plugin"))?;
   let session = ForegroundSelection::capture()
      .ok_or_else(|| Exception::throw_message(ctx, "Native page requires a foreground account"))?;
   let id = modal::next_page_id();
   let (spec, actions) = parse_page(ctx, options, Some(id))?;
   let on_close = options.get::<_, Option<Function<'js>>>("onClose")?;
   let page = ScopedPage {
      plugin: plugin.to_owned(),
      grant,
      session,
      actions: actions.into_iter().collect(),
      on_close,
   };
   if !page.is_current(ctx) {
      return Err(Exception::throw_message(ctx, "Native page session changed"));
   }

   let handle = Object::new(ctx.clone())?;
   let revoke = Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      drop(remove_page(&ctx, id));
      modal::revoke_scoped_page(id);
   })?;
   handle.set("close", revoke.clone())?;
   handle.set("revoke", revoke)?;
   let desktop = ctx.userdata::<Desktop<'js>>()
      .ok_or_else(|| Exception::throw_internal(ctx, "no desktop page registry"))?;
   desktop.scoped_pages.borrow_mut().insert(id, page);
   let registration = Registration { page: id, dismissed: AtomicBool::new(false) };
   modal::open_scoped_page(id, spec, Arc::new(move || registration.dismiss()));
   Ok(handle)
}

pub(super) fn bind<'js>(ctx: &Ctx<'js>, ui: &Object<'js>, plugin: &str) -> rquickjs::Result<()> {
   if modal::hooked() {
      let plugin = plugin.to_owned();
      ui.set("openRevocablePage", Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         open(&ctx, &plugin, &options)
      })?)?;
      ui.set("supportsRevocablePageOnClose", true)?;
      if modal::has_entities() {
         ui.set("supportsRevocablePageInput", true)?;
      }
   }
   Ok(())
}

fn callback<'js>(ctx: &Ctx<'js>, page: u64, action: u64) -> Option<(String, Function<'js>)> {
   let desktop = ctx.userdata::<Desktop<'js>>()?;
   let pages = desktop.scoped_pages.borrow();
   let page = pages.get(&page).filter(|page| page.is_current(ctx))?;
   Some((page.plugin.clone(), page.actions.get(&action)?.clone()))
}

pub(super) fn invoke(page: u64, action: u64, text: Option<String>) {
   let Some(engine) = phoenix_runtime::engine() else { return };
   engine.with(|ctx| {
      let Some((plugin, callback)) = callback(&ctx, page, action) else { return };
      if modal::scoped_page_active(page) && callback.call::<_, Value<'_>>((text,)).catch(&ctx).is_err() {
         log::error!("[{plugin}] openRevocablePage callback failed");
      }
   });
}

#[expect(
   clippy::cast_possible_truncation,
   clippy::cast_sign_loss,
   clippy::cast_precision_loss,
   reason = "only positive integers up to the exact 2,048-unit limit are accepted"
)]
fn max_length(value: f64) -> Option<usize> {
   (value.fract() == 0.0 && (1.0..=MAX_PAGE_INPUT as f64).contains(&value))
      .then_some(value as usize)
}

fn input_options<'js>(ctx: &Ctx<'js>, section: &Object<'js>) -> rquickjs::Result<(String, String, usize)> {
   let label = section.get::<_, String>("label")?;
   if label.is_empty() || !modal::valid_page_input(&label, 120) {
      return Err(Exception::throw_type(ctx, "Native page input requires a one-line label"));
   }
   let limit = match section.get::<_, Option<Value<'js>>>("maxLength")? {
      Some(value) => value.as_number().and_then(max_length)
         .ok_or_else(|| Exception::throw_type(ctx, "Native page input maxLength must be an integer from 1 to 2048"))?,
      None => 256,
   };
   let initial = section.get::<_, Option<String>>("initial")?.unwrap_or_default();
   if !modal::valid_page_input(&initial, limit) {
      return Err(Exception::throw_type(ctx, "Native page input initial text exceeds its single-line bounds"));
   }
   Ok((label, initial, limit))
}

pub(super) fn parse_input<'js>(
   ctx: &Ctx<'js>,
   section: &Object<'js>,
   title: Option<String>,
   page: u64,
   actions: &mut PageCallbacks<'js>,
) -> rquickjs::Result<ModalSection> {
   if !modal::has_entities() {
      return Err(Exception::throw_message(ctx, "Native page input is unavailable"));
   }
   let (label, initial, max_length) = input_options(ctx, section)?;
   let action = NEXT_BTN.fetch_add(1, Ordering::Relaxed);
   actions.push((action, section.get::<_, Function<'js>>("onSubmit")?));
   let input_title = label.clone();
   Ok(ModalSection::Buttons {
      title,
      buttons: vec![ModalButton {
         label,
         danger: false,
         primary: false,
         on_press: Arc::new(move || {
            let Some(engine) = phoenix_runtime::engine() else { return };
            if engine.with(|ctx| callback(&ctx, page, action).is_some()) {
               modal::open_scoped_input(page, initial.clone(), Arc::new(ScopedInput::new(
                  input_title.clone(),
                  max_length,
                  move |text| invoke(page, action, Some(text)),
               )));
            }
         }),
      }],
   })
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn limits_the_input_and_initial_value_to_2048_utf16_units() {
      assert_eq!(max_length(2048.0), Some(2048));
      for bad in [0.0, 2049.0, 1.5, f64::NAN, f64::INFINITY] {
         assert_eq!(max_length(bad), None);
      }
      let runtime = rquickjs::Runtime::new().unwrap();
      let context = rquickjs::Context::full(&runtime).unwrap();
      context.with(|ctx| {
         let section = Object::new(ctx.clone()).unwrap();
         section.set("label", "Edit line").unwrap();
         section.set("maxLength", 2048).unwrap();
         section.set("initial", "🌙".repeat(1024)).unwrap();
         assert_eq!(input_options(&ctx, &section).unwrap().2, 2048);
         section.set("initial", format!("{}x", "🌙".repeat(1024))).unwrap();
         assert!(input_options(&ctx, &section).is_err());
      });
   }
}
