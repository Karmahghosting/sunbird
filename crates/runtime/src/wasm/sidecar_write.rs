//! Compare and set one jointly declared WASM setting after native consent.

use std::{
   fs::File,
   io::{ErrorKind, Read as _},
   path::Path,
   sync::{mpsc, Arc},
   time::{Duration, Instant},
};

use serde_json::{Map, Value};

use super::{Chosen, Lifecycle, ReadSidecar, lock, setting_change, sidecar_value};
use crate::{
   atomic_file::Replacement,
   sidecar_read::{Field, Kind, SettingValue, clock_text},
};

const CALLBACK_WAIT: Duration = Duration::from_secs(8);
const ENGINE_WAIT: Duration = Duration::from_millis(200);
const MAX_CHOICES_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WriteStatus {
   Applied,
   AppliedStale,
   CallbackFailed,
   SaveFailed,
   Busy,
   Conflict,
   Unchanged,
   Unavailable,
   Denied,
}

impl WriteStatus {
   pub(crate) fn as_str(self) -> &'static str {
      match self {
         Self::Applied => "applied",
         Self::AppliedStale => "applied-stale",
         Self::CallbackFailed => "callback-failed",
         Self::SaveFailed => "save-failed",
         Self::Busy => "busy",
         Self::Conflict => "conflict",
         Self::Unchanged => "unchanged",
         Self::Unavailable => "unavailable",
         Self::Denied => "denied",
      }
   }
}

pub(crate) struct WriteSidecar {
   provider: ReadSidecar,
   field: Field,
   expected: SettingValue,
   next: SettingValue,
   value: Chosen,
}

impl ReadSidecar {
   pub(crate) fn prepare_write(
      &self, key: &str, expected: SettingValue, next: SettingValue,
   ) -> Result<WriteSidecar, WriteStatus> {
      let field = self.keys.iter().find(|field| self.writable && field.write && field.key == key)
         .ok_or(WriteStatus::Unavailable)?;
      let value = chosen_value(field, &next).ok_or(WriteStatus::Unavailable)?;
      if !field.accepts(&expected) { return Err(WriteStatus::Unavailable); }
      let plan = WriteSidecar { provider: self.clone(), field: field.clone(), expected, next, value };
      let actual = plan.current_value().ok_or(WriteStatus::Unavailable)?;
      if actual != plan.expected { return Err(WriteStatus::Conflict); }
      if plan.expected == plan.next { return Err(WriteStatus::Unchanged); }
      Ok(plan)
   }
}

fn chosen_value(field: &Field, value: &SettingValue) -> Option<Chosen> {
   if !field.accepts(value) { return None; }
   match (&field.kind, value) {
      (Kind::LocalTime, SettingValue::Number(minutes)) => clock_text(*minutes).map(Chosen::Text),
      (_, SettingValue::Number(value)) => Some(Chosen::Number(*value)),
      (_, SettingValue::Switch(value)) => Some(Chosen::Switch(*value)),
      (Kind::Choice { .. }, SettingValue::Choice(value)) => Some(Chosen::Text(value.clone())),
      _ => None,
   }
}

impl WriteSidecar {
   pub(crate) fn preview(&self) -> (String, String) {
      let display = |value| match chosen_value(&self.field, value) {
         Some(Chosen::Number(value)) => value.to_string(),
         Some(Chosen::Switch(true)) => "On".to_owned(),
         Some(Chosen::Switch(false)) => "Off".to_owned(),
         Some(Chosen::Text(value)) => value,
         _ => String::new(),
      };
      (display(&self.expected), display(&self.next))
   }

   fn current_value(&self) -> Option<SettingValue> {
      let instance = self.provider.live()?;
      let value = {
         let chosen = lock(&instance.shared.chosen);
         let specs = lock(&instance.shared.specs);
         sidecar_value(&self.field, &specs, chosen.get(&self.field.key))?
      };
      self.provider.is_current().then_some(value)
   }

   /// Run on the worker, after the prompt. The returned guard prevents a
   /// concurrent dismissal until the commit has either published or failed.
   pub(crate) fn commit<G>(self, authorize: impl FnOnce() -> Option<G>, still_current: impl Fn() -> bool) -> WriteStatus {
      if crate::safe_mode() { return WriteStatus::Unavailable; }
      let Some(state) = crate::state() else { return WriteStatus::Unavailable; };
      let started = Instant::now();
      let result = loop {
         // The installation paths also lock files before obtaining the JS engine.
         // No ordinary settings flush can replace the JSON while its engine is held.
         {
            let _files = crate::initial_plugins::file_lock();
            if let Some(_engine) = crate::try_engine() {
               break self.commit_value(&state.choices_path(), authorize);
            }
         }
         if started.elapsed() >= ENGINE_WAIT { return WriteStatus::Busy; }
         // An automatic worker can start before its initiating JS callback
         // returns. Let that callback release the engine without holding the
         // installation lock while waiting.
         std::thread::sleep(Duration::from_millis(5));
      };
      let callback = match result {
         Ok(callback) => callback,
         Err(status) => return status,
      };
      let current = || still_current() && self.current_value().as_ref() == Some(&self.next);
      crate::needs_restart(&self.provider.name);
      crate::refresh_settings();
      if !current() { return WriteStatus::AppliedStale; }
      let handled = callback.recv_timeout(CALLBACK_WAIT) == Ok(true);
      if !current() { return WriteStatus::AppliedStale; }
      if handled { WriteStatus::Applied } else { WriteStatus::CallbackFailed }
   }

   fn commit_value<G>(&self, path: &Path, authorize: impl FnOnce() -> Option<G>) -> Result<mpsc::Receiver<bool>, WriteStatus> {
      let provider = &self.provider;
      let plugin = provider.live().ok_or(WriteStatus::Unavailable)?;
      let baseline = {
         let chosen = lock(&plugin.shared.chosen);
         let specs = lock(&plugin.shared.specs);
         let raw = chosen.get(&self.field.key);
         if sidecar_value(&self.field, &specs, raw).as_ref() != Some(&self.expected) { return Err(WriteStatus::Conflict); }
         raw.cloned()
      };
      let stage = StagedChoice::prepare(path, &provider.name, &self.field.key, baseline.as_ref(), &self.value)?;

      // Re-pin the exact provider and running session. Native setting edits,
      // reloads and definition changes can run while the temporary file syncs.
      let plugins = lock(&provider.host.plugins);
      if !plugins.get(&provider.name).is_some_and(|p| Arc::ptr_eq(p, &plugin)) { return Err(WriteStatus::Unavailable); }
      let lifecycle = lock(&plugin.state);
      let Lifecycle::Running { session, .. } = &*lifecycle else { return Err(WriteStatus::Unavailable); };
      let Some(expected_session) = provider.session.upgrade() else { return Err(WriteStatus::Unavailable); };
      if !Arc::ptr_eq(session, &expected_session) { return Err(WriteStatus::Unavailable); }
      let mut chosen = lock(&plugin.shared.chosen);
      let specs = lock(&plugin.shared.specs);
      let raw = chosen.get(&self.field.key);
      if raw != baseline.as_ref() || sidecar_value(&self.field, &specs, raw).as_ref() != Some(&self.expected) {
         return Err(WriteStatus::Conflict);
      }
      stage.check_current(path)?;
      let _approval = authorize().ok_or(WriteStatus::Denied)?;
      stage.file.publish().map_err(|_| WriteStatus::SaveFailed)?;
      chosen.insert(self.field.key.clone(), self.value.clone());

      // Queue while the settings mutex is still held so a later edit cannot
      // overtake this notification. The guest runs after it can read Chosen.
      let (send, receive) = mpsc::channel();
      session.run(setting_change(self.field.key.clone(), self.value.clone(), move |handled| { let _ = send.send(handled); }));
      Ok(receive)
   }
}

struct StagedChoice {
   original: Option<Vec<u8>>,
   file: Replacement,
}

impl StagedChoice {
   fn prepare(path: &Path, provider: &str, key: &str, baseline: Option<&Chosen>, value: &Chosen) -> Result<Self, WriteStatus> {
      let original = read_choices(path)?;
      let mut root = match original.as_deref() {
         Some(bytes) => serde_json::from_slice::<Map<String, Value>>(bytes).map_err(|_| WriteStatus::SaveFailed)?,
         None => Map::new(),
      };
      let selected = object(&mut root, "settings")?;
      let settings = object(selected, provider)?;
      let persisted = settings.get(key).map(|value| serde_json::from_value::<Chosen>(value.clone())).transpose()
         .map_err(|_| WriteStatus::SaveFailed)?;
      if persisted.as_ref() != baseline { return Err(WriteStatus::Conflict); }
      settings.insert(key.to_owned(), serde_json::to_value(value).map_err(|_| WriteStatus::SaveFailed)?);
      let bytes = serde_json::to_vec(&root).map_err(|_| WriteStatus::SaveFailed)?;
      if bytes.len() as u64 > MAX_CHOICES_BYTES { return Err(WriteStatus::SaveFailed); }
      let file = Replacement::prepare(path, &bytes).map_err(|_| WriteStatus::SaveFailed)?;
      Ok(Self { original, file })
   }

   fn check_current(&self, path: &Path) -> Result<(), WriteStatus> {
      if read_choices(path)? != self.original { return Err(WriteStatus::Conflict); }
      Ok(())
   }
}

fn object<'a>(parent: &'a mut Map<String, Value>, key: &str) -> Result<&'a mut Map<String, Value>, WriteStatus> {
   parent.entry(key.to_owned()).or_insert_with(|| Value::Object(Map::new())).as_object_mut().ok_or(WriteStatus::SaveFailed)
}

fn read_choices(path: &Path) -> Result<Option<Vec<u8>>, WriteStatus> {
   let file = match File::open(path) {
      Ok(file) => file,
      Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
      Err(_) => return Err(WriteStatus::SaveFailed),
   };
   let info = file.metadata().map_err(|_| WriteStatus::SaveFailed)?;
   if !info.is_file() || info.len() > MAX_CHOICES_BYTES { return Err(WriteStatus::SaveFailed); }
   let mut bytes = Vec::with_capacity(info.len() as usize);
   file.take(MAX_CHOICES_BYTES + 1).read_to_end(&mut bytes).map_err(|_| WriteStatus::SaveFailed)?;
   if bytes.len() as u64 > MAX_CHOICES_BYTES { return Err(WriteStatus::SaveFailed); }
   Ok(Some(bytes))
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::{
      Header,
      permissions::Permissions,
      sidecar_read::{Offer, Peer},
      wasm::{Host, Plugin, Shared, Source, bindings::sunbird::plugin::settings::{Choice, Kind, Select, Spec}, imports, session::Session, start, token},
   };
   use std::{fs, path::PathBuf, sync::Mutex};

   const ORIGINAL: &[u8] = br#"{"enabled":["Manual"],"settings":{"Other":{"volume":22},"Settings":{"unrelated":"preserved"}},"extra":{"arbitrary":true}}"#;
   const NUMBER: SettingValue = SettingValue::Number(5.0);
   const NEXT: SettingValue = SettingValue::Number(10.0);

   struct Fixture {
      host: &'static Host,
      path: PathBuf,
      name: String,
      provider: ReadSidecar,
      plugin: Arc<Plugin>,
   }

   impl Fixture {
      fn new() -> Self {
         let id = token();
         let home = std::env::temp_dir().join(format!("sunbird-sidecar-write-{}-{id}", std::process::id()));
         fs::create_dir(&home).unwrap();
         let host = start(&std::env::temp_dir().join("sunbird-sidecar-write-runtime")).unwrap();
         let name = format!("SidecarSettings{id}");
         let path = home.join("plugins.json");
         let specs = [
            ("count", Kind::Number(5.0)),
            ("clock", Kind::Text("07:40".to_owned())),
            ("secret", Kind::Secret("10:00".to_owned())),
            ("gesture", Kind::Select(Select {
               default: "EDIT".to_owned(),
               options: ["EDIT", "REPLY"].into_iter().map(|value| Choice {
                  value: value.to_owned(), label: value.to_owned(),
               }).collect(),
            })),
         ].into_iter().map(|(key, kind)| Spec { key: key.to_owned(), description: None, title: key.to_owned(), kind }).collect();
         let offer = Offer::parse(r#"{"suite":"x.y","coordinator":"Coordinator","keys":[
            {"key":"count","kind":{"type":"number","min":1,"max":20},"integer-only":true,"write":true,"sync":true},
            {"key":"clock","kind":{"type":"local-time"},"write":true},
            {"key":"secret","kind":{"type":"local-time"},"sync":true},
            {"key":"gesture","kind":{"type":"choice","values":["EDIT","REPLY"]},"write":true}
         ]}"#).unwrap();
         let sha256 = "a".repeat(64);
         let plugin = Arc::new_cyclic(|weak| {
            let storage = home.join("storage.json");
            let shared = Arc::new(Shared {
               name: name.clone(),
               permissions: Arc::new(Permissions::Declared(Default::default())),
               specs: Mutex::new(specs),
               shortcuts: Mutex::default(),
               chosen: Mutex::default(),
               stored: imports::stored(&storage),
               storage,
               io: Mutex::default(),
            });
            let session = Arc::new(Session::new(shared.clone(), weak.clone()));
            Plugin {
               shared, source: Source::Bytes(Arc::from([])), crc: 0, sha256: sha256.clone(),
               header: Header::default(),
               state: Mutex::new(Lifecycle::Running { session, traps: 0 }),
               settings_share: Some(offer),
               companion_settings: None,
            }
         });
         lock(&host.plugins).insert(name.clone(), plugin.clone());
         let provider = ReadSidecar::bind(&name, "Coordinator", &Peer { suite: "x.y".to_owned(), sha256, write: true, sync: false }).unwrap();
         fs::write(&path, ORIGINAL).unwrap();
         Self { host, path, name, provider, plugin }
      }

      fn plan(&self) -> WriteSidecar { self.provider.prepare_write("count", NUMBER, NEXT).unwrap() }

      fn file(&self) -> Value { serde_json::from_slice(&fs::read(&self.path).unwrap()).unwrap() }

      fn staged_files_cleaned(&self) {
         assert_eq!(fs::read_dir(self.path.parent().unwrap()).unwrap().count(), 1);
      }
   }

   impl Drop for Fixture {
      fn drop(&mut self) {
         // The fixture only installs an in-memory instance and its own JSON.
         lock(&self.host.plugins).remove(&self.name);
         let _ = fs::remove_file(&self.path);
         let _ = fs::remove_dir(self.path.parent().unwrap());
      }
   }

   #[test]
   fn publishes_one_setting_to_disk_and_live_choices_only_after_approval() {
      let fixture = Fixture::new();
      let plan = fixture.plan();
      assert_eq!(plan.preview(), ("5".to_owned(), "10".to_owned()));
      assert_eq!(plan.commit_value(&fixture.path, || {
         assert_eq!(fs::read(&fixture.path).unwrap(), ORIGINAL);
         None::<()>
      }).unwrap_err(), WriteStatus::Denied);
      assert_eq!(fs::read(&fixture.path).unwrap(), ORIGINAL);
      fixture.staged_files_cleaned();
      assert!(lock(&fixture.plugin.shared.chosen).is_empty());

      let _receipt = fixture.plan().commit_value(&fixture.path, || {
         assert_eq!(fs::read(&fixture.path).unwrap(), ORIGINAL);
         Some(())
      }).unwrap();
      let mut expected: Value = serde_json::from_slice(ORIGINAL).unwrap();
      expected["settings"][&fixture.name] = serde_json::json!({"count":10.0});
      assert_eq!(fixture.file(), expected);
      assert_eq!(lock(&fixture.plugin.shared.chosen).get("count"), Some(&Chosen::Number(10.0)));
      assert_eq!(fixture.provider.prepare_write("count", NEXT, NEXT).err(), Some(WriteStatus::Unchanged));
      fixture.staged_files_cleaned();
   }

   #[test]
   fn rejects_stale_live_values_reloaded_sessions_and_conflicting_disk_values() {
      let fixture = Fixture::new();
      let no_prompt = || -> Option<()> { panic!("must not get to the commit boundary") };
      let plan = fixture.plan();
      lock(&fixture.plugin.shared.chosen).insert("count".to_owned(), Chosen::Number(8.0));
      assert_eq!(plan.commit_value(&fixture.path, no_prompt).unwrap_err(), WriteStatus::Conflict);
      assert_eq!(fs::read(&fixture.path).unwrap(), ORIGINAL);

      lock(&fixture.plugin.shared.chosen).clear();
      let plan = fixture.plan();
      let mut disk = fixture.file();
      disk["settings"][&fixture.name] = serde_json::json!({"count":7.0});
      fs::write(&fixture.path, serde_json::to_vec(&disk).unwrap()).unwrap();
      assert_eq!(plan.commit_value(&fixture.path, no_prompt).unwrap_err(), WriteStatus::Conflict);
      assert_eq!(fixture.file(), disk);

      fs::write(&fixture.path, ORIGINAL).unwrap();
      let plan = fixture.plan();
      let replacement = Arc::new(Session::new(fixture.plugin.shared.clone(), Arc::downgrade(&fixture.plugin)));
      *lock(&fixture.plugin.state) = Lifecycle::Running { session: replacement, traps: 0 };
      assert_eq!(plan.commit_value(&fixture.path, no_prompt).unwrap_err(), WriteStatus::Unavailable);
      assert_eq!(fs::read(&fixture.path).unwrap(), ORIGINAL);
      fixture.staged_files_cleaned();
      assert!(lock(&fixture.plugin.shared.chosen).is_empty());
   }

   #[test]
   fn enforces_provider_write_metadata_and_typed_clock_and_integer_domains() {
      let fixture = Fixture::new();
      let mut read_only = fixture.provider.clone();
      read_only.writable = false;
      assert_eq!(read_only.prepare_write("count", NUMBER, NEXT).err(), Some(WriteStatus::Unavailable));
      for invalid in [SettingValue::Switch(true), SettingValue::Number(2.5), SettingValue::Number(0.0), SettingValue::Number(f64::NAN)] {
         assert_eq!(fixture.provider.prepare_write("count", NUMBER, invalid).err(), Some(WriteStatus::Unavailable));
      }
      let plan = fixture.provider.prepare_write("clock", SettingValue::Number(460.0), SettingValue::Number(1439.0)).unwrap();
      assert_eq!(plan.preview(), ("07:40".to_owned(), "23:59".to_owned()));
      assert_eq!(fixture.provider.prepare_write("secret", SettingValue::Number(600.0), SettingValue::Number(500.0)).err(), Some(WriteStatus::Unavailable));
      let _receipt = plan.commit_value(&fixture.path, || Some(())).unwrap();
      assert_eq!(fixture.file()["settings"][&fixture.name]["clock"], "23:59");
   }

   #[test]
   fn a_manual_choice_reports_the_exact_values_and_requires_a_current_approved_native_select() {
      let fixture = Fixture::new();
      let choice = |text: &str| SettingValue::Choice(text.to_owned());
      let prepare = |next| fixture.provider.prepare_write("gesture", choice("EDIT"), next);
      assert_eq!(prepare(choice("DELETE")).err(), Some(WriteStatus::Unavailable));
      assert_eq!(prepare(NUMBER).err(), Some(WriteStatus::Unavailable));
      assert_eq!(prepare(choice("EDIT")).err(), Some(WriteStatus::Unchanged));
      let plan = prepare(choice("REPLY")).unwrap();
      assert_eq!(plan.preview(), ("EDIT".to_owned(), "REPLY".to_owned()));
      assert_eq!(plan.commit_value(&fixture.path, || None::<()>).unwrap_err(), WriteStatus::Denied);
      assert_eq!(fs::read(&fixture.path).unwrap(), ORIGINAL);
      assert!(lock(&fixture.plugin.shared.chosen).is_empty());

      let stale = prepare(choice("REPLY")).unwrap();
      {
         let mut specs = lock(&fixture.plugin.shared.specs);
         let spec = specs.iter_mut().find(|spec| spec.key == "gesture").unwrap();
         let Kind::Select(select) = &mut spec.kind else { panic!("native select missing") };
         select.options[1].value = "DELETE".to_owned();
      }
      let no_approval = || -> Option<()> { panic!("changed domain reached commit") };
      assert_eq!(stale.commit_value(&fixture.path, no_approval).unwrap_err(), WriteStatus::Conflict);
      assert_eq!(prepare(choice("REPLY")).err(), Some(WriteStatus::Unavailable));
      assert_eq!(fs::read(&fixture.path).unwrap(), ORIGINAL);
      {
         let mut specs = lock(&fixture.plugin.shared.specs);
         let spec = specs.iter_mut().find(|spec| spec.key == "gesture").unwrap();
         let Kind::Select(select) = &mut spec.kind else { panic!("native select missing") };
         select.options[1].value = "REPLY".to_owned();
      }
      let _receipt = prepare(choice("REPLY")).unwrap().commit_value(&fixture.path, || Some(())).unwrap();
      let mut expected: Value = serde_json::from_slice(ORIGINAL).unwrap();
      expected["settings"][&fixture.name] = serde_json::json!({"gesture":"REPLY"});
      assert_eq!(fixture.file(), expected);
      assert_eq!(lock(&fixture.plugin.shared.chosen).get("gesture"), Some(&Chosen::Text("REPLY".to_owned())));
      assert_eq!(prepare(choice("REPLY")).err(), Some(WriteStatus::Conflict));
      fixture.staged_files_cleaned();
   }

   #[test]
   fn fails_closed_for_malformed_choices_or_a_file_replaced_after_staging() {
      let fixture = Fixture::new();
      let plan = fixture.plan();
      fs::write(&fixture.path, b"not json").unwrap();
      assert_eq!(plan.commit_value(&fixture.path, || -> Option<()> { panic!("malformed choices") }).unwrap_err(), WriteStatus::SaveFailed);
      assert_eq!(fs::read(&fixture.path).unwrap(), b"not json");
      assert!(lock(&fixture.plugin.shared.chosen).is_empty());

      let long = File::options().write(true).open(&fixture.path).unwrap();
      long.set_len(MAX_CHOICES_BYTES + 1).unwrap();
      drop(long);
      assert_eq!(fixture.plan().commit_value(&fixture.path, || -> Option<()> { panic!("oversized choices") }).unwrap_err(), WriteStatus::SaveFailed);
      assert_eq!(fs::metadata(&fixture.path).unwrap().len(), MAX_CHOICES_BYTES + 1);
      fixture.staged_files_cleaned();
      assert!(lock(&fixture.plugin.shared.chosen).is_empty());

      fs::write(&fixture.path, ORIGINAL).unwrap();
      let plan = StagedChoice::prepare(&fixture.path, &fixture.name, "count", None, &Chosen::Number(10.0)).unwrap();
      fs::write(&fixture.path, b"{}").unwrap();
      assert_eq!(plan.check_current(&fixture.path), Err(WriteStatus::Conflict));
      drop(plan);
      assert_eq!(fs::read(&fixture.path).unwrap(), b"{}");
      fixture.staged_files_cleaned();
   }

   #[test]
   fn replacement_failure_clears_the_temporary_and_leaves_live_choices_untouched() {
      use std::os::windows::fs::OpenOptionsExt as _;

      const FILE_SHARE_READ: u32 = 1;
      let fixture = Fixture::new();
      // Permit staging reads but deny FILE_SHARE_DELETE to exercise rename.
      let protected = File::options().read(true).share_mode(FILE_SHARE_READ).open(&fixture.path).unwrap();
      let result = fixture.plan().commit_value(&fixture.path, || Some(()));
      drop(protected);
      assert_eq!(result.unwrap_err(), WriteStatus::SaveFailed);
      assert_eq!(fs::read(&fixture.path).unwrap(), ORIGINAL);
      assert!(lock(&fixture.plugin.shared.chosen).is_empty());
      fixture.staged_files_cleaned();
   }

   #[test]
   fn automatic_lease_projects_and_changes_only_fields_with_both_provider_grants() {
      let fixture = Fixture::new();
      let mut peer = Peer { suite: "x.y".to_owned(), sha256: fixture.plugin.sha256.clone(), write: true, sync: false };
      assert!(ReadSidecar::bind_sync(&fixture.name, "Coordinator", &peer).is_none());
      peer.sync = true;
      assert!(ReadSidecar::bind_sync(&fixture.name, "Other", &peer).is_none());
      let reader = ReadSidecar::bind_sync(&fixture.name, "Coordinator", &peer).unwrap();
      assert_eq!(reader.keys(), ["count"]);
      assert_eq!(reader.snapshot(), Some(vec![("count".to_owned(), NUMBER)]));
      for key in ["clock", "secret", "gesture"] {
         assert_eq!(reader.prepare_write(key, NUMBER, NEXT).err(), Some(WriteStatus::Unavailable));
      }
      let plan = reader.prepare_write("count", NUMBER, NEXT).unwrap();
      let earlier = plan.commit_value(&fixture.path, || None::<()>);
      assert_eq!(earlier.unwrap_err(), WriteStatus::Denied);
      assert_eq!(reader.snapshot(), Some(vec![("count".to_owned(), NUMBER)]));
      let committed = reader.prepare_write("count", NUMBER, NEXT).unwrap().commit_value(&fixture.path, || Some(()));
      assert!(committed.is_ok());
      assert_eq!(reader.snapshot(), Some(vec![("count".to_owned(), NEXT)]));
      assert_eq!(fixture.file()["settings"][&fixture.name]["count"], 10.0);
   }
}
