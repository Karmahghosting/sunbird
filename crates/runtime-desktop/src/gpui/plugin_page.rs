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
   time::Duration,
};

use phoenix_runtime::{
   Chosen,
   Control,
   PageEvent,
   PageNode,
};
#[cfg(all(windows, target_arch = "x86_64"))]
use phoenix_runtime::{PluginInfo, js::companion::{Link, MountedPage}};

use super::{
   Action,
   DesktopCompat,
   run,
   supports_accessories,
   themes,
};
use crate::modal::{
   ChoiceOption,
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
static PLUGIN_PAGE: Mutex<Option<PluginPage>> = Mutex::new(None);

#[derive(Clone)]
struct PluginPage {
   id:   u64,
   tree: u64,
   name: String,
}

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
   let tree = themes::next_tree();
   if let Some(spec) = page(name, tree) {
      crate::modal::prime_page(&spec, app, window);
      let free = Arc::new(move || crate::modal::recycle_page_later(None, &[tree]));
      let id = crate::modal::open_page_freeing(spec, free);
      *PLUGIN_PAGE.lock().unwrap_or_else(PoisonError::into_inner) = Some(PluginPage {
         id,
         tree,
         name: name.to_owned(),
      });
   }
}

fn reset_select() {
   let mut open = OPEN_SELECT.lock().unwrap_or_else(PoisonError::into_inner);
   open.opened += 1;
   open.select = None;
}

/// The open plugin page's id, if it is `name`'s. A press handled after
/// another plugin's page opened must leave that page alone.
fn page_id(name: &str) -> Option<(u64, u64)> {
   PLUGIN_PAGE
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .as_ref()
      .filter(|page| page.name == name)
      .map(|page| (page.id, page.tree))
}

#[cfg(windows)]
pub fn visible_page(name: &str) -> Option<u64> {
   page_id(name)
      .map(|(id, _)| id)
      .filter(|&id| crate::modal::page_open(id))
}

/// Shows `name`'s page again with what changed, and the cards under it.
pub(super) fn refresh(name: &str) {
   if let Some((id, tree)) = page_id(name)
      && let Some(spec) = page(name, tree)
   {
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
   danger: bool,
   on_press: impl Fn() + Send + Sync + 'static,
) -> ModalButton {
   ModalButton {
      label: label.to_owned(),
      icon: None,
      size: None,
      danger,
      primary: false,
      on_press: Arc::new(on_press),
   }
}

/// A plugin's modal: what it is and reaches, its actions, and its settings
/// while it is on.
fn page(name: &str, tree: u64) -> Option<PageModalSpec> {
   let plugin = phoenix_runtime::plugins()
      .into_iter()
      .find(|p| p.name == name)?;
   Some(page_spec(&plugin, page_actions(&plugin), |setting, node| {
      setting_section(name, setting, tree, node)
   }))
}

fn page_spec(
   plugin: &phoenix_runtime::PluginInfo,
   actions: Vec<ModalButton>,
   section: impl Fn(&phoenix_runtime::Setting, u32) -> ModalSection,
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
         sections.push(ModalSection::Settings);
         for (index, setting) in (1..).zip(&plugin.settings) {
            sections.push(section(setting, index * themes::KEYS));
         }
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
      let tree = themes::next_tree();
      let page = Arc::new(CompanionPage { id, fields, tree, link: Arc::clone(&link), mounted });
      let cleanup = CompanionFields { owner: fields, tree, queued: std::sync::atomic::AtomicBool::new(false) };
      let spec = page.spec(&plugin);
      page.mounted.active() && link.foreground_is_current()
         && crate::modal::open_scoped_page_after(from, id, spec, Arc::new(move || cleanup.recycle()))
   });
}

#[cfg(all(windows, target_arch = "x86_64"))]
struct CompanionFields {
   owner:  u64,
   tree:   u64,
   queued: std::sync::atomic::AtomicBool,
}

#[cfg(all(windows, target_arch = "x86_64"))]
impl CompanionFields {
   fn recycle(&self) {
      if !self.queued.swap(true, std::sync::atomic::Ordering::AcqRel) {
         let (owner, tree) = (self.owner, self.tree);
         crate::modal::page_work(move || crate::modal::recycle_page_later(Some(owner), &[tree]));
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
   tree: u64,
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
      let mut spec = page_spec(plugin, Vec::new(), |setting, node| self.setting(setting, node));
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

   fn setting(self: &Arc<Self>, setting: &phoenix_runtime::Setting, node: u32) -> ModalSection {
      // These controls open a separate editor or start capturing keys. Keep those
      // lifetimes exclusively on the direct Sunbird Plugins tab.
      if matches!(&setting.control, Control::Secret(_) | Control::Shortcut { .. }) {
         return ModalSection::Text {
            title: Some(setting.title.clone()),
            text:  "Edit this setting in Sunbird’s Plugins tab.".to_owned(),
         };
      }
      let mut section = setting_control(self.link.name(), setting, self.tree, node);
      match &mut section {
         ModalSection::Tree { on_event, .. } => {
            let (page, run) = (Arc::clone(self), Arc::clone(on_event));
            *on_event = Arc::new(move |event| page.setting_action(true, || run(event)));
         },
         ModalSection::SettingAction { button, .. } => {
            button.on_press = self.on_press(Arc::clone(&button.on_press));
         },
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
   if !plugin.installed {
      return actions;
   }
   if plugin.state.is_on() {
      let owned = plugin.name.clone();
      actions.push(page_button("Reload", false, move || {
         phoenix_runtime::reload(&owned);
         refresh(&owned);
      }));
   }
   let name = plugin.name.clone();
   actions.push(page_button("Remove", true, move || {
      let Some((id, _)) = page_id(&name) else {
         return;
      };
      let name = name.clone();
      // The page worker also handles the confirmation buttons.
      std::thread::spawn(move || {
         let answer = crate::modal::ask(
            format!("Remove {name}?"),
            Some(ModalSection::Text {
               title: None,
               text:  "This uninstalls the plugin. If it replaced a bundled plugin, the bundled \
                       version will be restored."
                  .to_owned(),
            }),
            vec![
               ChoiceOption {
                  label:  "Remove".to_owned(),
                  danger: true,
               },
               ChoiceOption {
                  label:  "Cancel".to_owned(),
                  danger: false,
               },
            ],
            Duration::from_secs(120),
         );
         if answer != 0 {
            return;
         }
         if let Err(err) = phoenix_runtime::uninstall(&name) {
            log::warn!("sunbird settings: uninstall {name}: {err}");
            phoenix_ui_desktop::toast(&format!("Failed to remove {name}: {err}"));
            return;
         }
         crate::modal::close_page(id);
         crate::settings::refresh();
      });
   }));
   actions
}

/// One setting on a plugin's modal. Each change shows the page again.
fn setting_section(
   plugin: &str,
   setting: &phoenix_runtime::Setting,
   tree: u64,
   node: u32,
) -> ModalSection {
   let mut section = setting_control(plugin, setting, tree, node);
   if let ModalSection::Tree { on_event, .. } = &mut section {
      let (name, run) = (plugin.to_owned(), Arc::clone(on_event));
      *on_event = Arc::new(move |event| {
         if page_id(&name).is_some_and(|(_, current)| current == tree) {
            run(event);
         }
      });
   }
   section
}

/// The direct and companion pages guard tree events with their respective page lifetimes.
fn setting_control(
   plugin: &str,
   setting: &phoenix_runtime::Setting,
   tree: u64,
   node: u32,
) -> ModalSection {
   let (plugin, key) = (plugin.to_owned(), setting.key.clone());
   let labelled =
      |title, control| themes::labelled(node, title, setting.description.as_deref(), control);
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
         let (label, description, action) = button_labels(setting);
         ModalSection::SettingAction {
            label:       label.to_owned(),
            description: description.map(str::to_owned),
            button:      page_button(action, false, move || {
               #[cfg(windows)]
               if let Some(page) = visible_page(&plugin) {
                  crate::shortcuts::global::allow_recording(page);
               }
               phoenix_runtime::press(&plugin, &key);
            }),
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
      Control::Text(value) => field_section(plugin, setting, value.clone()),
      Control::Slider {
         value,
         min,
         max,
         step,
      } if themes::can_slide(*min, *max, *step) => {
         let (min, max, step) = (*min, *max, *step);
         let slider = themes::slider(node, *value, min, max, step);
         tree_section(
            &plugin,
            setting,
            tree,
            labelled(format!("{}   {value}", setting.title), slider),
            move |text| {
               let value = text.parse::<f64>().ok()?;
               value
                  .is_finite()
                  .then(|| Chosen::Number(themes::snap_step(value, min, max, step)))
            },
         )
      },
      Control::Color(value) => {
         let swatch = themes::color(node, value.clone(), [0; 3]);
         tree_section(
            &plugin,
            setting,
            tree,
            labelled(setting.title.clone(), swatch),
            |text| {
               let text = text.trim();
               let digits = text.strip_prefix('#').unwrap_or(text);
               // The host checks the digits. "#123" on the way to "#123456" must not apply.
               (digits.len() == 6).then(|| Chosen::Text(format!("#{digits}")))
            },
         )
      },
      Control::Number(value) | Control::Slider { value, .. } => {
         field_section(plugin, setting, value.to_string())
      },
      Control::Secret(value) => {
         let owner = plugin.clone();
         ModalSection::Secret {
            field:       SettingField {
               plugin,
               key,
               title: setting.title.clone(),
               then: Arc::new(move || refresh(&owner)),
            },
            description: setting.description.clone(),
            set:         !value.is_empty(),
            editor:      None,
         }
      },
   }
}

/// A text or number field, also for a slider this build cannot draw.
fn field_section(
   plugin: String,
   setting: &phoenix_runtime::Setting,
   initial: String,
) -> ModalSection {
   let key = setting.key.clone();
   let numeric = !matches!(setting.control, Control::Text(_));
   ModalSection::Field {
      id: format!("sunbird-set-{plugin}-{key}"),
      label: setting.title.clone(),
      description: setting.description.clone(),
      initial,
      keep_text: false,
      multiline: !numeric && setting.multiline,
      on_change: Arc::new(move |text| {
         let chosen = if numeric {
            let Ok(number) = text.trim().parse::<f64>() else {
               return;
            };
            if !number.is_finite() {
               return;
            }
            Chosen::Number(number)
         } else {
            Chosen::Text(text)
         };
         phoenix_runtime::set_setting(&plugin, &key, chosen);
      }),
   }
}

/// Slider and swatch events run on the page worker. A late drag must
/// leave a newly opened page alone, even if it belongs to the same plugin.
fn tree_section(
   plugin: &str,
   setting: &phoenix_runtime::Setting,
   tree: u64,
   root: PageNode,
   read: impl Fn(&str) -> Option<Chosen> + Send + Sync + 'static,
) -> ModalSection {
   let (plugin, key) = (plugin.to_owned(), setting.key.clone());
   ModalSection::Tree {
      page: tree,
      root,
      on_event: Arc::new(move |event| {
         if let PageEvent::Typed(_, text) = event
            && let Some(value) = read(&text)
         {
            phoenix_runtime::set_setting(&plugin, &key, value);
            refresh(&plugin);
         }
      }),
   }
}

/// The current spec has one title for the action. A two-line description
/// gives it a separate heading and explanation. Otherwise keep the original
/// title and description together (some plugins put an entire message here).
fn button_labels(setting: &phoenix_runtime::Setting) -> (&str, Option<&str>, &str) {
   let copy = setting.description.as_deref();
   if let Some((heading, body)) = copy.and_then(|text| text.split_once('\n')) {
      (heading, Some(body), &setting.title)
   } else {
      (&setting.title, copy, "Run")
   }
}

/// A definition can change after an async button press. Read it on the page
/// worker, outside the plugin's call into the host.
pub fn refresh_open() {
   if !crate::modal::is_open() {
      return;
   }
   let current = PLUGIN_PAGE
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .clone();
   if let Some(PluginPage { id, name, tree }) = current {
      crate::modal::page_work(move || {
         if let Some(spec) = page(&name, tree) {
            crate::modal::replace_page(id, spec);
         }
      });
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

#[cfg(test)]
mod tests {
   use phoenix_runtime::{
      Header,
      PluginInfo,
      PluginState,
   };

   use super::{
      button_labels,
      page_actions,
      setting_section,
   };

   #[test]
   fn a_button_can_supply_row_copy_without_changing_its_action() {
      let mut setting = phoenix_runtime::Setting {
         key:         "account".into(),
         title:       "Log in".into(),
         description: Some("Account\nNot logged in".into()),
         control:     phoenix_runtime::Control::Button,
         multiline:   false,
      };
      assert_eq!(
         button_labels(&setting),
         ("Account", Some("Not logged in"), "Log in")
      );
      setting.description = Some("Continue in Discord".into());
      assert_eq!(
         button_labels(&setting),
         ("Log in", Some("Continue in Discord"), "Run")
      );
      setting.description = None;
      assert_eq!(button_labels(&setting), ("Log in", None, "Run"));
   }

   #[test]
   fn color_uses_the_theme_swatch_and_field() {
      let setting = phoenix_runtime::Setting {
         key:         "accent".into(),
         title:       "Accent".into(),
         description: Some("Highlight".into()),
         control:     phoenix_runtime::Control::Color("#123abc".into()),
         multiline:   false,
      };
      let super::ModalSection::Tree { root, page, .. } = setting_section("test", &setting, 7, 8)
      else {
         panic!("color needs a tree");
      };
      assert_eq!(page, 7);
      assert_eq!(root.children.len(), 3);
      assert!(matches!(
         root.children[2].kind,
         phoenix_runtime::PageKind::Row { .. }
      ));
      assert_eq!(root.children[2].children.last().unwrap().key, 9);
   }

   #[test]
   fn secrets_start_collapsed_and_only_expose_presence() {
      for value in ["", "example"] {
         let setting = phoenix_runtime::Setting {
            key:         "secret".into(),
            title:       "API key".into(),
            description: None,
            control:     phoenix_runtime::Control::Secret(value.into()),
            multiline:   false,
         };
         assert!(matches!(setting_section("test", &setting, 0, 0),
            super::ModalSection::Secret { set, editor: None, .. } if set != value.is_empty()));
      }
   }

   #[test]
   fn removal_depends_on_installation_not_on_the_switch() {
      let mut plugin = PluginInfo {
         name:        "example".to_owned(),
         state:       PluginState::On,
         installed:   true,
         header:      Header::default(),
         settings:    Vec::new(),
         permissions: Vec::new(),
      };
      let has = |plugin: &PluginInfo, label: &str| {
         page_actions(plugin)
            .iter()
            .any(|button| button.label == label)
      };
      assert!(has(&plugin, "Remove"));
      assert!(has(&plugin, "Reload"));

      plugin.state = PluginState::Off;
      assert!(has(&plugin, "Remove"));
      assert!(!has(&plugin, "Reload"));

      plugin.installed = false;
      assert!(!has(&plugin, "Remove"));
   }
}
