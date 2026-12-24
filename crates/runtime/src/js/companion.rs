//! Status of the exact WASM packages declared by a loaded coordinator.

use std::{
   collections::BTreeMap,
   sync::{Arc, Mutex, PoisonError, Weak, atomic::{AtomicBool, AtomicU64, Ordering}},
};

use rquickjs::{Ctx, Function, Object, Value, object::Property};
use serde::Deserialize;

use super::{Registry, background::LocalFileScope, granted};
use crate::{DiscordBuild, permissions::Permissions, sidecar_read::{identifier, suite_id}, wasm};

const MAX_COMPANIONS: usize = 128;
const MAX_OFFER_BYTES: usize = 512;
static ACCOUNT_GENERATION: AtomicU64 = AtomicU64::new(0);
static MOUNTED: Mounts = Mounts(Mutex::new(Weak::new()));

#[derive(Clone, Debug)]
pub(crate) struct Peer {
   pub(crate) suite:  String,
   pub(crate) sha256: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Offer {
   suite:       String,
   coordinator: String,
}

impl Offer {
   pub(crate) fn parse(text: &str) -> Option<Self> {
      if text.len() > MAX_OFFER_BYTES {
         return None;
      }
      let offer: Self = serde_json::from_str(text).ok()?;
      (suite_id(&offer.suite) && identifier(&offer.coordinator)).then_some(offer)
   }

   pub(crate) fn matches(&self, coordinator: &str, digest: &str, peer: &Peer) -> bool {
      self.coordinator == coordinator && self.suite == peer.suite && digest == peer.sha256
   }
}

pub(super) type Catalogue = BTreeMap<String, Peer>;

fn catalogue(source: &str) -> Option<Catalogue> {
   let mut companions = BTreeMap::new();
   for (tag, value) in crate::banner(source) {
      if tag != "companion-settings" {
         continue;
      }
      let mut parts = value.split_ascii_whitespace();
      let (suite, id, hash) = (parts.next()?, parts.next()?, parts.next()?);
      if parts.next().is_some() || !suite_id(suite) || !identifier(id)
         || hash.len() != 64 || !hash.bytes().all(|ch| matches!(ch, b'0'..=b'9' | b'a'..=b'f'))
         || companions.len() == MAX_COMPANIONS || companions.contains_key(id)
      {
         return None;
      }
      companions.insert(id.to_owned(), Peer { suite: suite.to_owned(), sha256: hash.to_owned() });
   }
   (!companions.is_empty()).then_some(companions)
}

pub(crate) fn supported(build: Option<DiscordBuild>) -> bool {
   build.is_some_and(|build| {
      build.distro == "windows-x86_64" && matches!(build.build.as_str(), "2.0.101321" | "2.0.102170")
   })
}

pub(super) fn bind<'js>(
   ctx: &Ctx<'js>,
   api: &Object<'js>,
   owner: &str,
   grant: &Arc<Permissions>,
   source: &str,
) -> rquickjs::Result<()> {
   if !supported(crate::platform().and_then(crate::platform::Platform::discord_build)) || !identifier(owner) {
      return Ok(());
   }
   let (Some(catalogue), Some(ui)) = (catalogue(source), api.get::<_, Option<Object<'js>>>("ui")?) else {
      return Ok(());
   };
   let catalogue = Arc::new(catalogue);
   let shared = Arc::clone(&catalogue);
   let (owner, grant) = (owner.to_owned(), Arc::clone(grant));
   let name = owner.clone();
   let state = Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      let scope = LocalFileScope::capture(&ctx, &owner, &grant);
      let current = || scope.as_ref().is_some_and(|scope| scope.is_current(&ctx));
      project(&ctx, current, || {
         wasm::host().map_or_else(Vec::new, |host| host.companion_states(&owner, &shared))
      })
   })?;
   ui.prop("companionPluginStates", Property::from(state).enumerable())?;
   if let Some(registry) = ctx.userdata::<Registry<'js>>() {
      registry.companion_catalogues.borrow_mut().insert(name, catalogue);
   }
   Ok(())
}

/// A native button's exact companion package and the coordinator's current foreground scope.
pub struct Link {
   coordinator: String,
   account_generation: u64,
   scope: LocalFileScope,
   target: wasm::CompanionBinding,
}

/// Liveness of one native companion modal, kept by that modal's controls.
pub struct MountedPage {
   coordinator: String,
   active: AtomicBool,
   close: Box<dyn Fn() + Send + Sync>,
}

impl MountedPage {
   #[must_use]
   pub fn active(&self) -> bool {
      self.active.load(Ordering::Acquire)
   }

   fn dismiss(&self) {
      self.active.store(false, Ordering::Release);
      (self.close)();
   }

   fn attach(&self, current: impl Fn() -> bool, show: impl FnOnce() -> bool) {
      if self.active() && current() && show() && (!self.active() || !current()) {
         // Revocation may have arrived just before the modal got its ID. Close
         // it again now that the native renderer actually installed the page.
         self.dismiss();
      }
   }
}

struct Mounts(Mutex<Weak<MountedPage>>);

impl Mounts {
   fn register(&self, mounted: &Arc<MountedPage>) {
      *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(mounted);
   }

   fn revoke(&self, coordinator: Option<&str>) {
      let found = {
         let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
         let found = slot.upgrade().filter(|page| coordinator.is_none_or(|name| page.coordinator == name));
         if found.is_some() {
            *slot = Weak::new();
         }
         found
      };
      if let Some(page) = found {
         page.dismiss();
      }
   }
}

pub(super) fn account_switched() {
   ACCOUNT_GENERATION.fetch_add(1, Ordering::AcqRel);
   MOUNTED.revoke(None);
}

pub(super) fn unload(coordinator: &str) {
   MOUNTED.revoke(Some(coordinator));
}

impl Link {
   /// Validates a declarative callback without acquiring the outer QuickJS engine mutex.
   #[must_use]
   pub fn capture(ctx: &Ctx<'_>, coordinator: &str, name: &str) -> Option<Self> {
      let registry = ctx.userdata::<Registry<'_>>()?;
      let grant = granted(ctx, coordinator)?;
      let scope = LocalFileScope::capture(ctx, coordinator, &grant)?;
      let catalogues = registry.companion_catalogues.borrow();
      let peer = catalogues.get(coordinator)?.get(name)?;
      let target = wasm::CompanionBinding::capture(coordinator, name, peer)?;
      Some(Self {
         coordinator: coordinator.to_owned(),
         account_generation: ACCOUNT_GENERATION.load(Ordering::Acquire),
         scope,
         target,
      })
   }

   #[must_use]
   pub fn name(&self) -> &str {
      self.target.name()
   }

   fn same_account_generation(&self) -> bool {
      self.account_generation == ACCOUNT_GENERATION.load(Ordering::Acquire)
   }

   fn scope_is_current(&self, ctx: &Ctx<'_>) -> bool {
      self.same_account_generation() && self.scope.is_current(ctx)
   }

   #[must_use]
   pub fn foreground_is_current(&self) -> bool {
      self.same_account_generation() && self.scope.foreground_is_current()
   }

   /// Runs a native page operation only while its exact WASM package is installed.
   ///
   /// The caller must be on the native page worker, outside a JS engine borrow.
   /// The operation cannot install, remove or replace a plugin.
   pub fn with_plugin<T>(&self, work: impl FnOnce(crate::PluginInfo) -> T) -> Option<T> {
      let _files = crate::initial_plugins::file_lock();
      let current = {
         let engine = crate::engine()?;
         engine.with(|ctx| self.scope_is_current(&ctx))
      };
      if !current {
         return None;
      }
      let info = self.target.info()?;
      self.foreground_is_current().then(|| work(info))
   }

   /// Registers a close for this exact native modal before letting it attach.
   /// This runs on the native page worker, outside an existing engine borrow.
   pub fn mount(
      &self,
      close: impl Fn() + Send + Sync + 'static,
      show: impl FnOnce(crate::PluginInfo, Arc<MountedPage>) -> bool,
   ) {
      let _files = crate::initial_plugins::file_lock();
      let Some(info) = self.target.info() else { return };
      let mounted = Arc::new(MountedPage {
         coordinator: self.coordinator.clone(),
         active: AtomicBool::new(true),
         close: Box::new(close),
      });
      {
         let Some(engine) = crate::engine() else { return };
         if !engine.with(|ctx| self.scope_is_current(&ctx)) {
            return;
         }
         // Account notifications and plugin unload both hold this same engine
         // lock. Neither can miss a registration made against the live scope.
         MOUNTED.register(&mounted);
      }
      mounted.attach(|| self.foreground_is_current(), || show(info, Arc::clone(&mounted)));
   }
}

fn project<'js>(
   ctx: &Ctx<'js>,
   current: impl Fn() -> bool,
   read: impl FnOnce() -> Vec<(String, &'static str)>,
) -> rquickjs::Result<Value<'js>> {
   let output = Object::new(ctx.clone())?;
   output.set_prototype(None)?;
   if current() {
      for (id, status) in read() {
         output.set(id, status)?;
      }
      if !current() {
         let empty = Object::new(ctx.clone())?;
         empty.set_prototype(None)?;
         return Ok(empty.into_value());
      }
   }
   Ok(output.into_value())
}

#[cfg(test)]
mod tests {
   use std::cell::Cell;

   use super::*;

   #[test]
   fn declarations_are_bounded_unique_and_independent_of_backup_metadata() {
      let hash = "a".repeat(64);
      let record = |id: &str| format!("// @companion-settings org.sample {id} {hash}\n");
      let source = format!("// @sidecar-read malformed\n{}{}const ignored = 1;\n{}", record("Sound"), record("Timer"), record("Late"));
      let named = catalogue(&source).unwrap();
      assert_eq!(named.keys().map(String::as_str).collect::<Vec<_>>(), ["Sound", "Timer"]);
      assert!(catalogue(&format!("{}{}", record("Sound"), record("Sound"))).is_none());
      assert!(catalogue(&record("../Other")).is_none());
      assert!(catalogue(&record("Sound").replace(&hash, &hash.to_uppercase())).is_none());
      assert!(catalogue(&format!("{} extra", record("Sound").trim_end())).is_none());
      let many = (0..MAX_COMPANIONS).map(|id| record(&format!("Plug{id}"))).collect::<String>();
      assert_eq!(catalogue(&many).unwrap().len(), MAX_COMPANIONS);
      assert!(catalogue(&(many + &record("TooMany"))).is_none());
   }

   #[test]
   fn offer_requires_coordinator_suite_and_exact_installed_digest() {
      let offer = Offer::parse(r#"{"suite":"org.sample","coordinator":"Desk"}"#).unwrap();
      let peer = Peer { suite: "org.sample".to_owned(), sha256: "a".repeat(64) };
      assert!(offer.matches("Desk", &peer.sha256, &peer));
      assert!(!offer.matches("Other", &peer.sha256, &peer));
      assert!(!offer.matches("Desk", &"b".repeat(64), &peer));
      let other = Peer { suite: "org.other".to_owned(), ..peer };
      assert!(!offer.matches("Desk", &other.sha256, &other));
      assert!(Offer::parse(r#"{"suite":"org.sample","coordinator":"Desk","extra":"secret"}"#).is_none());
      assert!(Offer::parse(r#"{"suite":"org.sample","coordinator":"Desk","coordinator":"Other"}"#).is_none());
   }

   #[test]
   fn windows_scope_is_restricted_to_explicit_builds() {
      let build = |distro: &'static str, build: &str| Some(DiscordBuild { distro, build: build.to_owned() });
      assert!(supported(build("windows-x86_64", "2.0.101321")));
      assert!(supported(build("windows-x86_64", "2.0.102170")));
      assert!(!supported(build("windows-aarch64", "2.0.102170")));
      assert!(!supported(build("windows-x86_64", "2.0.102171")));
      assert!(!supported(build("windows-x86_64", "2.0.101652")));
      assert!(!supported(build("windows-aarch64", "2.0.101321")));
      assert!(!supported(None));
   }

   #[test]
   fn quickjs_discloses_only_status_in_the_same_scope_after_reading() {
      let runtime = rquickjs::Runtime::new().unwrap();
      rquickjs::Context::full(&runtime).unwrap().with(|ctx| {
         let active = Cell::new(true);
         let read = || vec![("Sound".to_owned(), "disabled"), ("Timer".to_owned(), "unsupported")];
         let value = project(&ctx, || active.get(), read).unwrap().into_object().unwrap();
         assert!(value.get_prototype().is_none());
         assert_eq!(value.get::<_, String>("Sound").unwrap(), "disabled");
         assert_eq!(value.get::<_, String>("Timer").unwrap(), "unsupported");
         assert!(!value.contains_key("settings").unwrap());
         let stale = project(&ctx, || active.get(), || {
            active.set(false);
            read()
         }).unwrap().into_object().unwrap();
         assert!(!stale.contains_key("Sound").unwrap());
         assert!(project(&ctx, || active.get(), || panic!("read denied")).is_ok());
      });
   }

   #[test]
   fn coordinator_unload_revokes_only_the_current_companion_modal() {
      let mounts = Mounts(Mutex::new(Weak::new()));
      let closed = Arc::new(Mutex::new(Vec::new()));
      let mount = |coordinator: &str, id| {
         let closed = Arc::clone(&closed);
         Arc::new(MountedPage {
            coordinator: coordinator.to_owned(),
            active: AtomicBool::new(true),
            close: Box::new(move || closed.lock().unwrap().push(id)),
         })
      };
      let first = mount("Desk", 1);
      mounts.register(&first);
      mounts.revoke(Some("Other"));
      assert!(first.active());
      let second = mount("Other", 2);
      mounts.register(&second);
      mounts.revoke(Some("Desk"));
      assert!(second.active());
      mounts.revoke(Some("Other"));
      assert!(!second.active());
      mounts.revoke(None);
      assert_eq!(*closed.lock().unwrap(), [2]);
   }

   #[test]
   fn revocation_racing_the_native_attach_closes_the_late_modal() {
      let mounts = Mounts(Mutex::new(Weak::new()));
      let visible = Arc::new(AtomicBool::new(false));
      let active = Arc::clone(&visible);
      let page = Arc::new(MountedPage {
         coordinator: "Desk".to_owned(),
         active: AtomicBool::new(true),
         close: Box::new(move || active.store(false, Ordering::Release)),
      });
      mounts.register(&page);
      page.attach(|| true, || {
         mounts.revoke(None);
         visible.store(true, Ordering::Release);
         true
      });
      assert!(!page.active());
      assert!(!visible.load(Ordering::Acquire));
      page.attach(|| true, || panic!("a revoked button cannot reopen"));
   }
}
