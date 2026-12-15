//! Windows pages whose native controls belong to the plugin and session that opened them.

use std::sync::{
   Arc,
   atomic::{AtomicBool, Ordering},
};

use phoenix_runtime::{
   account,
   js::granted,
   permissions::Permissions,
   store::{self, SessionSelection},
};
use rquickjs::{CatchResultExt, Ctx, Exception, Function, Object, Value};

use super::{
   Desktop,
   ui::{
      NEXT_BTN, NEXT_PAGE, PageOwner, drop_page_callbacks, invoke_page_button, page_sections,
      register_sections,
   },
};
use crate::modal::{self, MAX_PAGE_INPUT, ModalButton, ModalSection, PageModalSpec, ScopedInput};

pub(super) struct ScopedPage<'js> {
   plugin:   String,
   grant:    Arc<Permissions>,
   session:  SessionSelection,
   modal:    u64,
   on_close: Option<Function<'js>>,
}

fn session() -> Option<SessionSelection> {
   let selected = store::session_selection(&phoenix_runtime::state()?.files_dir())?;
   (account::foreground_user() == Some(selected.account)).then_some(selected)
}

impl ScopedPage<'_> {
   fn is_current(&self, ctx: &Ctx<'_>) -> bool {
      granted(ctx, &self.plugin).is_some_and(|grant| Arc::ptr_eq(&self.grant, &grant))
         && session().as_ref() == Some(&self.session)
   }
}

pub(super) fn allowed(ctx: &Ctx<'_>, owner: u64) -> Option<bool> {
   let desktop = ctx.userdata::<Desktop<'_>>()?;
   let pages = desktop.scoped_pages.borrow();
   let page = pages.get(&owner)?;
   Some(modal::scoped_page_active(page.modal) && page.is_current(ctx))
}

fn forget<'js>(ctx: &Ctx<'js>, owner: u64) -> Option<ScopedPage<'js>> {
   let desktop = ctx.userdata::<Desktop<'js>>()?;
   let page = desktop.scoped_pages.borrow_mut().remove(&owner)?;
   drop(desktop);
   drop_page_callbacks(ctx, owner);
   modal::recycle_page_later(Some(owner), &[]);
   Some(page)
}

pub(super) fn unload(ctx: &Ctx<'_>, desktop: &Desktop<'_>, plugin: &str) {
   let owned = desktop.scoped_pages.borrow().iter()
      .filter(|(_, page)| page.plugin == plugin)
      .map(|(&owner, page)| (owner, page.modal))
      .collect::<Vec<_>>();
   for (owner, modal) in owned {
      modal::revoke_scoped_page(modal);
      drop(forget(ctx, owner));
   }
}

struct Registration {
   owner:     u64,
   dismissed: AtomicBool,
}

impl Registration {
   fn dismiss(&self) {
      if self.dismissed.swap(true, Ordering::AcqRel) {
         return;
      }
      if let Some(engine) = phoenix_runtime::engine() {
         engine.with(|ctx| {
            let Some(page) = forget(&ctx, self.owner) else { return };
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
         let owner = self.owner;
         modal::page_work(move || {
            if let Some(engine) = phoenix_runtime::engine() {
               engine.with(|ctx| drop(forget(&ctx, owner)));
            }
         });
      }
   }
}

fn open<'js>(ctx: &Ctx<'js>, plugin: &str, options: &Object<'js>) -> rquickjs::Result<Object<'js>> {
   let grant = granted(ctx, plugin)
      .ok_or_else(|| Exception::throw_message(ctx, "Native page has no active plugin"))?;
   let session = session()
      .ok_or_else(|| Exception::throw_message(ctx, "Native page requires a foreground account"))?;
   let owner = NEXT_PAGE.fetch_add(1, Ordering::Relaxed);
   let modal = modal::next_page_id();
   let title = options.get::<_, Option<String>>("title")?.unwrap_or_else(|| "Sunbird".to_owned());
   let mut buttons = Vec::new();
   let mut controls = Vec::new();
   let mut frames = Vec::new();
   let mut sections = page_sections(
      ctx, plugin, options, PageOwner { page: owner, scoped_modal: Some(modal) },
      &mut buttons, &mut controls, &mut frames,
   )?;
   let page = ScopedPage {
      plugin: plugin.to_owned(),
      grant,
      session,
      modal,
      on_close: options.get::<_, Option<Function<'js>>>("onClose")?,
   };
   if !page.is_current(ctx) {
      return Err(Exception::throw_message(ctx, "Native page session changed"));
   }

   let handle = Object::new(ctx.clone())?;
   let revoke = Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      // Revoke the modal even if the dismissal worker already took its handlers.
      modal::revoke_scoped_page(modal);
      drop(forget(&ctx, owner));
   })?;
   handle.set("close", revoke.clone())?;
   handle.set("revoke", revoke)?;
   let desktop = ctx.userdata::<Desktop<'js>>()
      .ok_or_else(|| Exception::throw_internal(ctx, "No native page registry"))?;
   desktop.scoped_pages.borrow_mut().insert(owner, page);
   drop(desktop);
   register_sections(ctx, owner, plugin, buttons, controls);
   modal::name_sections(owner, &mut sections);

   let registration = Registration { owner, dismissed: AtomicBool::new(false) };
   modal::open_scoped_page(modal, PageModalSpec { title, sections, frames }, Arc::new(move || registration.dismiss()));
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

#[expect(
   clippy::cast_possible_truncation,
   clippy::cast_sign_loss,
   clippy::cast_precision_loss,
   reason = "only positive integers up to the exact 2,048-unit limit are accepted"
)]
fn max_length(value: f64) -> Option<usize> {
   (value.fract() == 0.0 && (1.0..=MAX_PAGE_INPUT as f64).contains(&value)).then_some(value as usize)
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
   owner: u64,
   modal: u64,
   actions: &mut Vec<(u64, Function<'js>)>,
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
         icon: None,
         size: None,
         danger: false,
         primary: false,
         on_press: Arc::new(move || {
            let Some(engine) = phoenix_runtime::engine() else { return };
            if engine.with(|ctx| allowed(&ctx, owner) == Some(true)) {
               modal::open_scoped_input(modal, initial.clone(), Arc::new(ScopedInput::new(
                  input_title.clone(),
                  max_length,
                  move |text| invoke_page_button(action, Some(text)),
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
