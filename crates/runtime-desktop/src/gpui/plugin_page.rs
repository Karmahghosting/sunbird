//! A plugin's modal page: what it is and reaches, its actions, and its
//! settings while it is on.

use std::{
   ffi::c_void,
   ptr,
   sync::{
      Arc,
      Mutex,
      PoisonError,
   },
};

use phoenix_runtime::{
   Chosen,
   Control,
};
#[cfg(all(windows, target_arch = "x86_64"))]
use phoenix_runtime::{PluginInfo, js::companion::{Link, MountedPage}};

use super::{
   Action,
   DesktopCompat,
   run,
   supports_accessories,
};
use crate::modal::{
   ModalButton,
   ModalSection,
   OnPress,
   PageModalSpec,
   SettingField,
};

/// The plugin and shortcut key waiting for keys on a plugin's page.
static RECORDING: Mutex<Option<(String, String)>> = Mutex::new(None);

/// The page the last gear or info icon opened and its plugin, rebuilt after
/// each change on it.
static PLUGIN_PAGE: Mutex<Option<(u64, String)>> = Mutex::new(None);
/// The plugin and setting key whose dropdown is open on a plugin's page.
static OPEN_SELECT: Mutex<OpenSelect> = Mutex::new(OpenSelect {
   opened: 0,
   select: None,
});

struct OpenSelect {
   /// Counts plugin pages opened, so a toggle queued on a closed page does
   /// not open a dropdown on the next one.
   opened: u64,
   select: Option<(String, String)>,
}

/// Opens `name`'s settings page, or its details when it has no settings.
pub(super) fn open(name: &str, window: *mut c_void, app: *mut c_void) {
   // Without text elements every label and option on the page would be blank.
   if !supports_accessories() {
      log::warn!("desktop plugin page: GPUI text elements unavailable, not opening {name}");
      return;
   }
   crate::modal::refill_page_fields(&format!("sunbird-set-{name}-"));
   stop_recording();
   reset_select();
   if let Some(spec) = page(name) {
      crate::modal::prime_page(&spec, app, window);
      *PLUGIN_PAGE.lock().unwrap_or_else(PoisonError::into_inner) =
         Some((crate::modal::open_page(spec), name.to_owned()));
   }
}

fn reset_select() {
   let mut open = OPEN_SELECT.lock().unwrap_or_else(PoisonError::into_inner);
   open.opened += 1;
   open.select = None;
}

/// The open plugin page's id, if it is `name`'s. A press handled after
/// another plugin's page opened must leave that page alone.
fn page_id(name: &str) -> Option<u64> {
   PLUGIN_PAGE
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .as_ref()
      .filter(|(_, owner)| owner == name)
      .map(|(id, _)| *id)
}

/// Shows `name`'s page again with what changed, and the cards under it.
pub(super) fn refresh(name: &str) {
   if let (Some(id), Some(spec)) = (page_id(name), page(name)) {
      crate::modal::replace_page(id, spec);
   }
   #[cfg(any(x86_desktop, target_os = "macos"))]
   crate::redraw::invalidate_or_fallback(&[
      crate::redraw::Target::Settings,
      crate::redraw::Target::Overlays,
   ]);
   #[cfg(not(any(x86_desktop, target_os = "macos")))]
   crate::modal::force_redraw();
}

fn page_button(
   label: &str,
   primary: bool,
   on_press: impl Fn() + Send + Sync + 'static,
) -> ModalButton {
   ModalButton {
      label: label.to_owned(),
      icon: None,
      size: None,
      danger: false,
      primary,
      on_press: Arc::new(on_press),
   }
}

/// A plugin's modal: what it is and reaches, its actions, and its settings
/// while it is on.
fn page(name: &str) -> Option<PageModalSpec> {
   let plugin = phoenix_runtime::plugins()
      .into_iter()
      .find(|p| p.name == name)?;
   Some(page_spec(&plugin, page_actions(&plugin), |setting| setting_section(name, setting)))
}

fn page_spec(
   plugin: &phoenix_runtime::PluginInfo,
   actions: Vec<ModalButton>,
   section: impl Fn(&phoenix_runtime::Setting) -> ModalSection,
) -> PageModalSpec {
   let mut sections = Vec::new();
   if let Some(desc) = &plugin.header.description {
      sections.push(ModalSection::Text {
         title: None,
         text:  desc.clone(),
      });
   }
   sections.push(ModalSection::Text {
      title: Some("About".to_owned()),
      text:  about(plugin),
   });
   sections.push(ModalSection::Footer(actions));
   if !plugin.settings.is_empty() {
      if plugin.state.is_on() {
         sections.extend(plugin.settings.iter().map(section));
      } else {
         sections.push(ModalSection::Text {
            title: Some("Settings".to_owned()),
            text:  "Turn the plugin on to change them.".to_owned(),
         });
      }
   }
   PageModalSpec {
      title: plugin.name.clone(),
      sections,
      frames: Vec::new(),
   }
}

#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) fn open_companion(from: u64, fields: u64, link: Arc<Link>) {
   if !supports_accessories() || !crate::modal::scoped_page_active(from) {
      return;
   }
   let id = crate::modal::next_page_id();
   link.mount(move || crate::modal::revoke_scoped_page(id), |plugin, mounted| {
      if !crate::modal::scoped_page_active(from) {
         return false;
      }
      stop_recording();
      reset_select();
      let page = Arc::new(CompanionPage { id, fields, link: Arc::clone(&link), mounted });
      let cleanup = CompanionFields { owner: fields, queued: std::sync::atomic::AtomicBool::new(false) };
      let spec = page.spec(&plugin);
      page.mounted.active() && link.foreground_is_current()
         && crate::modal::open_scoped_page_after(from, id, spec, Arc::new(move || cleanup.recycle()))
   });
}

#[cfg(all(windows, target_arch = "x86_64"))]
struct CompanionFields {
   owner:  u64,
   queued: std::sync::atomic::AtomicBool,
}

#[cfg(all(windows, target_arch = "x86_64"))]
impl CompanionFields {
   fn recycle(&self) {
      if !self.queued.swap(true, std::sync::atomic::Ordering::AcqRel) {
         let owner = self.owner;
         crate::modal::page_work(move || crate::modal::recycle_page_later(Some(owner), &[]));
      }
   }
}

#[cfg(all(windows, target_arch = "x86_64"))]
impl Drop for CompanionFields {
   fn drop(&mut self) {
      self.recycle();
   }
}

#[cfg(all(windows, target_arch = "x86_64"))]
struct CompanionPage {
   id:   u64,
   fields: u64,
   link: Arc<Link>,
   mounted: Arc<MountedPage>,
}

#[cfg(all(windows, target_arch = "x86_64"))]
impl CompanionPage {
   fn active(&self) -> bool {
      self.mounted.active() && crate::modal::scoped_page_active(self.id)
   }

   fn perform(self: &Arc<Self>, rebuild: bool, action: impl FnOnce(&PluginInfo)) {
      if !self.active() {
         return;
      }
      let ran = self.link.with_plugin(|plugin| self.active().then(|| action(&plugin))).flatten().is_some();
      if !self.active() {
         return;
      }
      if ran {
         if !rebuild || self.link.with_plugin(|plugin| {
            let spec = self.spec(&plugin);
            let kept = crate::modal::kept_fields(&spec.sections);
            if crate::modal::replace_page(self.id, spec) {
               crate::modal::keep_page_fields(self.fields, &kept);
            }
         }).is_some() {
            return;
         }
      }
      crate::modal::revoke_scoped_page(self.id);
   }

   fn spec(self: &Arc<Self>, plugin: &PluginInfo) -> PageModalSpec {
      let mut spec = page_spec(plugin, Vec::new(), |setting| self.setting(setting));
      let checked = plugin.state.is_on();
      let page = Arc::clone(self);
      spec.sections.insert(0, ModalSection::Switch {
         id: format!("sunbird-companion-{}-enabled", self.id),
         label: "Enabled".to_owned(),
         description: None,
         checked,
         on_toggle: Arc::new(move |on| {
            if on != checked {
               page.perform(true, |current| {
                  if current.state.supported() && current.state.is_on() == checked {
                     phoenix_runtime::set_enabled(page.link.name(), on);
                  }
               });
            }
         }),
      });
      crate::modal::name_sections(self.fields, &mut spec.sections);
      spec
   }

   fn on_press(self: &Arc<Self>, action: OnPress) -> OnPress {
      let page = Arc::clone(self);
      Arc::new(move || page.setting_action(true, || action()))
   }

   fn setting_action(self: &Arc<Self>, rebuild: bool, action: impl FnOnce()) {
      self.perform(rebuild, |current| {
         if current.state.is_on() {
            action();
         }
      });
   }

   fn setting(self: &Arc<Self>, setting: &phoenix_runtime::Setting) -> ModalSection {
      // These controls open a separate editor or start capturing keys. Keep those
      // lifetimes exclusively on the direct Sunbird Plugins tab.
      if matches!(&setting.control, Control::Secret(_) | Control::Shortcut { .. }) {
         return ModalSection::Text {
            title: Some(setting.title.clone()),
            text:  "Edit this setting in Sunbird’s Plugins tab.".to_owned(),
         };
      }
      let mut section = setting_section(self.link.name(), setting);
      match &mut section {
         ModalSection::Switch { on_toggle, .. } => {
            let (page, run) = (Arc::clone(self), Arc::clone(on_toggle));
            *on_toggle = Arc::new(move |value| page.setting_action(true, || run(value)));
         },
         ModalSection::Field { on_change, .. } => {
            let (page, run) = (Arc::clone(self), Arc::clone(on_change));
            *on_change = Arc::new(move |value| page.setting_action(false, || run(value)));
         },
         ModalSection::Select { toggle, options, .. } => {
            *toggle = self.on_press(Arc::clone(toggle));
            for (_, _, press) in options {
               *press = self.on_press(Arc::clone(press));
            }
         },
         ModalSection::Buttons { buttons, .. } => {
            for button in buttons {
               button.on_press = self.on_press(Arc::clone(&button.on_press));
            }
         },
         _ => {},
      }
      section
   }
}

/// What the plugin is, reaches, supports on desktop, and last failed with.
fn about(plugin: &phoenix_runtime::PluginInfo) -> String {
   let mut about = Vec::new();
   match (&plugin.header.version, &plugin.header.author) {
      (Some(version), Some(author)) => about.push(format!("v{version} by {author}")),
      (Some(version), None) => about.push(format!("v{version}")),
      (None, Some(author)) => about.push(format!("By {author}")),
      (None, None) => {},
   }
   if plugin.permissions.is_empty() {
      about.push("No permissions".to_owned());
   } else {
      let labels = plugin
         .permissions
         .iter()
         .map(|permission| permission.label());
      about.push(format!("Reaches {}", labels.collect::<Vec<_>>().join(", ")));
   }
   match DesktopCompat::of(&plugin.name, &plugin.header.platform) {
      DesktopCompat::Full => {},
      DesktopCompat::Partial => about.push("Partial desktop support".to_owned()),
      DesktopCompat::Unsupported => about.push("Unsupported on this platform".to_owned()),
   }
   let broken = crate::holds::missing(&plugin.name);
   if plugin.state.is_on() && !broken.is_empty() {
      about.push(format!("Not working on this Discord build: {}", broken.join(", ")));
   }
   if let Some(err) = plugin.state.error() {
      about.push(format!("Error: {err}"));
   }
   about.join("\n")
}

/// Edit Code, then Reload while the plugin runs, or Remove while it is off.
fn page_actions(plugin: &phoenix_runtime::PluginInfo) -> Vec<ModalButton> {
   let mut actions = Vec::new();
   // A wasm plugin has no JS source to edit.
   if !phoenix_runtime::runs_wasm(&plugin.name) {
      let owned = plugin.name.clone();
      actions.push(page_button("Edit Code", false, move || {
         // Edit Code does not touch the GPUI window or app context.
         run(
            Action::EditPluginCode(owned.clone()),
            ptr::null_mut(),
            ptr::null_mut(),
         );
      }));
   }
   if plugin.state.is_on() && plugin.installed {
      let owned = plugin.name.clone();
      actions.push(page_button("Reload", false, move || {
         phoenix_runtime::reload(&owned);
         refresh(&owned);
      }));
   }
   if !plugin.state.is_on() && plugin.installed {
      let owned = plugin.name.clone();
      actions.push(ModalButton {
         label:    "Remove".to_owned(),
         icon:     None,
         size:     None,
         danger:   true,
         primary:  false,
         on_press: Arc::new(move || {
            // Removing a plugin does not touch the GPUI window or app context.
            run(
               Action::UninstallPlugin(owned.clone()),
               ptr::null_mut(),
               ptr::null_mut(),
            );
            if let Some(id) = page_id(&owned) {
               crate::modal::close_page(id);
            }
         }),
      });
   }
   actions
}

/// One setting on a plugin's modal. Each change shows the page again.
fn setting_section(plugin: &str, setting: &phoenix_runtime::Setting) -> ModalSection {
   let title = |shown: Option<&str>| {
      let mut line = setting.title.clone();
      for part in [setting.description.as_deref(), shown]
         .into_iter()
         .flatten()
      {
         if !part.is_empty() {
            line.push_str(" · ");
            line.push_str(part);
         }
      }
      Some(line)
   };
   let (plugin, key) = (plugin.to_owned(), setting.key.clone());
   match &setting.control {
      Control::Switch(checked) => {
         ModalSection::Switch {
            id:          format!("sunbird-set-{plugin}-{key}"),
            label:       setting.title.clone(),
            description: setting.description.clone(),
            checked:     *checked,
            on_toggle:   Arc::new(move |on| {
               phoenix_runtime::set_setting(&plugin, &key, Chosen::Switch(on));
               refresh(&plugin);
            }),
         }
      },
      Control::Select { options, chosen } => {
         select_section(&plugin, &key, setting, options, Picked::One(chosen))
      },
      Control::Multi { options, chosen } => {
         select_section(&plugin, &key, setting, options, Picked::Many(chosen))
      },
      Control::Button => {
         ModalSection::Buttons {
            title:   setting.description.clone(),
            buttons: vec![page_button(&setting.title, false, move || {
               phoenix_runtime::press(&plugin, &key);
            })],
         }
      },
      Control::Shortcut { keys, default } => shortcut_section(plugin, key, setting, keys, default),
      Control::Notice { danger } => {
         ModalSection::Notice {
            title:  setting.title.clone(),
            text:   setting.description.clone().unwrap_or_default(),
            danger: *danger,
         }
      },
      Control::Text(value) => {
         ModalSection::Field {
            id:          format!("sunbird-set-{plugin}-{key}"),
            label:       setting.title.clone(),
            description: setting.description.clone(),
            initial:     value.clone(),
            keep_text:   false,
            multiline:   setting.multiline,
            on_change:   Arc::new(move |text| {
               phoenix_runtime::set_setting(&plugin, &key, Chosen::Text(text));
            }),
         }
      },
      Control::Number(value) => {
         ModalSection::Field {
            id:          format!("sunbird-set-{plugin}-{key}"),
            label:       setting.title.clone(),
            description: setting.description.clone(),
            initial:     value.to_string(),
            keep_text:   false,
            multiline:   false,
            // Text that is not a number yet waits for the next change.
            on_change:   Arc::new(move |text| {
               if let Ok(number) = text.trim().parse::<f64>()
                  && number.is_finite()
               {
                  phoenix_runtime::set_setting(&plugin, &key, Chosen::Number(number));
               }
            }),
         }
      },
      // A secret is never drawn, so it is typed into the editor, which starts
      // empty.
      Control::Secret(value) => {
         let shown = if value.is_empty() { "not set" } else { "set" };
         let reopen = plugin.clone();
         let field = SettingField {
            plugin,
            key,
            title: setting.title.clone(),
            // Closing the editor brings the page back, still showing the old
            // value.
            then: Some(Arc::new(move || refresh(&reopen))),
         };
         ModalSection::Buttons {
            title:   title(Some(shown)),
            buttons: vec![page_button("Edit", false, move || {
               crate::modal::open_setting_editor(field.clone());
            })],
         }
      },
   }
}

/// A shortcut as Discord's keybind field: Edit Keybind records the next keys
/// pressed with Ctrl or Alt, Stop Recording gives up, and Reset goes back to
/// the default.
fn shortcut_section(
   plugin: String,
   key: String,
   setting: &phoenix_runtime::Setting,
   keys: &str,
   default: &str,
) -> ModalSection {
   let recording = RECORDING
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .as_ref()
      .is_some_and(|(owner, held)| *owner == plugin && *held == key);
   let on_edit: crate::modal::OnPress = if recording {
      let owner = plugin.clone();
      Arc::new(move || {
         stop_recording();
         refresh(&owner);
      })
   } else {
      let (owner, held) = (plugin.clone(), key.clone());
      Arc::new(move || {
         *RECORDING.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((owner.clone(), held.clone()));
         let (recorder, held) = (owner.clone(), held.clone());
         crate::shortcuts::record(move |pressed| {
            let owner = recorder;
            // A recording left behind by a page that closed takes nothing.
            let shown = crate::modal::is_open() && page_id(&owner).is_some();
            RECORDING.lock().unwrap_or_else(PoisonError::into_inner).take();
            if shown {
               phoenix_runtime::set_setting(&owner, &held, Chosen::Text(pressed.label()));
               refresh(&owner);
            }
            shown
         });
         refresh(&owner);
      })
   };
   let on_reset: Option<crate::modal::OnPress> = (keys != default && !recording).then(|| {
      let default = default.to_owned();
      Arc::new(move || {
         phoenix_runtime::set_setting(&plugin, &key, Chosen::Text(default.clone()));
         refresh(&plugin);
      }) as crate::modal::OnPress
   });
   ModalSection::Keybind {
      label: setting.title.clone(),
      description: setting.description.clone(),
      keys: keys.to_owned(),
      recording,
      on_edit,
      on_reset,
   }
}

fn stop_recording() {
   RECORDING.lock().unwrap_or_else(PoisonError::into_inner).take();
   crate::shortcuts::stop_recording();
}

/// What a select (one value) or multiselect (any number) setting holds.
#[derive(Clone, Copy)]
enum Picked<'a> {
   One(&'a str),
   Many(&'a [String]),
}

impl Picked<'_> {
   fn has(self, value: &str) -> bool {
      match self {
         Self::One(chosen) => chosen == value,
         Self::Many(chosen) => chosen.iter().any(|picked| picked == value),
      }
   }
}

/// A select or multiselect setting as a dropdown, open while [`OPEN_SELECT`]
/// names it. A multiselect's menu stays open while options are ticked.
fn select_section(
   plugin: &str,
   key: &str,
   setting: &phoenix_runtime::Setting,
   options: &[phoenix_runtime::Choice],
   picked: Picked<'_>,
) -> ModalSection {
   let this = (plugin.to_owned(), key.to_owned());
   let (opened, open) = {
      let open = OPEN_SELECT.lock().unwrap_or_else(PoisonError::into_inner);
      (open.opened, open.select.as_ref() == Some(&this))
   };
   let labels: Vec<&str> = options
      .iter()
      .filter(|option| picked.has(&option.value))
      .map(|option| option.label.as_str())
      .collect();
   let shown = match (picked, labels.as_slice()) {
      (Picked::One(chosen), []) => chosen.to_owned(),
      (Picked::Many(_), []) => "None".to_owned(),
      (_, [one]) => (*one).to_owned(),
      (_, [first, second]) => format!("{first}, {second}"),
      (_, [first, rest @ ..]) => format!("{first} and {} more", rest.len()),
   };
   let many = matches!(picked, Picked::Many(_));
   let options = options
      .iter()
      .map(|option| {
         let (plugin, key, value) = (plugin.to_owned(), key.to_owned(), option.value.clone());
         // A second tick can land before the page rebuilds, so the press reads
         // what the setting holds then, and finds its option by value.
         let pick: OnPress = Arc::new(move || {
            if !many {
               let mut open = OPEN_SELECT.lock().unwrap_or_else(PoisonError::into_inner);
               if open
                  .select
                  .as_ref()
                  .is_some_and(|(owner, open_key)| *owner == plugin && *open_key == key)
               {
                  open.select = None;
               }
               drop(open);
            }
            if let Some(next) = phoenix_runtime::plugins()
               .into_iter()
               .find(|info| info.name == plugin)
               .and_then(|info| info.settings.into_iter().find(|setting| setting.key == key))
               .and_then(|setting| {
                  let (Control::Select { options, .. } | Control::Multi { options, .. }) =
                     &setting.control
                  else {
                     return None;
                  };
                  let at = options.iter().position(|choice| choice.value == value)?;
                  setting.control.pick(at)
               })
            {
               phoenix_runtime::set_setting(&plugin, &key, next);
            }
            refresh(&plugin);
         });
         (option.label.clone(), picked.has(&option.value), pick)
      })
      .collect();
   ModalSection::Select {
      id: format!("sunbird-set-{plugin}-{key}"),
      label: setting.title.clone(),
      description: setting.description.clone(),
      chosen: shown,
      open,
      menu: None,
      checks: many,
      toggle: Arc::new(move || {
         let mut open = OPEN_SELECT.lock().unwrap_or_else(PoisonError::into_inner);
         if open.opened != opened {
            return;
         }
         open.select = if open.select.as_ref() == Some(&this) {
            None
         } else {
            Some(this.clone())
         };
         drop(open);
         refresh(&this.0);
      }),
      options,
   }
}
