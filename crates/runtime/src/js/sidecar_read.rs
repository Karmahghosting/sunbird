//! Consent for reading and changing jointly declared WASM settings.

use std::{
   sync::{
      Arc, Mutex, MutexGuard, PoisonError, Weak,
      atomic::{AtomicBool, AtomicU8, Ordering},
   },
   time::{Duration, Instant},
};

use rquickjs::{Ctx, Function, Object, Value, object::Property};

use super::background::{LocalFileScope, Settlement, in_background};
use crate::{
   DiscordBuild,
   permissions::Permissions,
   sidecar_read::{ConsentChoice, ConsentPrompt, Requester, SettingValue},
   wasm::{ReadSidecar, WriteSidecar, WriteStatus},
};

const PENDING: u8 = 0;
const APPROVED: u8 = 1;
const CLOSED: u8 = 2;
const MAX_LEASES: usize = 32;
const CONSENT_TIMEOUT: Duration = Duration::from_secs(60);
const LEASE_LIFETIME: Duration = Duration::from_secs(30 * 60);

static LEASES: Mutex<Vec<Weak<ReadLease>>> = Mutex::new(Vec::new());
static WRITE: Mutex<Weak<WriteRequest>> = Mutex::new(Weak::new());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
   mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct ConsentState {
   status: AtomicU8,
   choice: Mutex<Option<Arc<dyn ConsentChoice>>>,
}

impl ConsentState {
   fn new() -> Self {
      Self { status: AtomicU8::new(PENDING), choice: Mutex::new(None) }
   }

   fn pending(&self) -> bool { self.status.load(Ordering::Acquire) == PENDING }
   fn approved(&self) -> bool { self.status.load(Ordering::Acquire) == APPROVED }
   fn closed(&self) -> bool { self.status.load(Ordering::Acquire) == CLOSED }

   fn set_choice(&self, choice: Arc<dyn ConsentChoice>) -> bool {
      let mut current = lock(&self.choice);
      if !self.pending() { return false; }
      *current = Some(choice);
      true
   }

   fn close(&self) {
      self.status.store(CLOSED, Ordering::Release);
      let choice = lock(&self.choice).take();
      if let Some(choice) = choice { choice.dismiss(); }
   }

   fn approve(&self, accepted: bool) -> bool {
      lock(&self.choice).take();
      if accepted && self.status.compare_exchange(PENDING, APPROVED, Ordering::AcqRel, Ordering::Acquire).is_ok() {
         return true;
      }
      self.close();
      false
   }

   fn wait_for_choice(&self, open: impl FnOnce() -> Option<Arc<dyn ConsentChoice>>) -> bool {
      if !self.pending() { return false; }
      let Some(choice) = open() else { return false; };
      let answer = self.set_choice(Arc::clone(&choice)) && choice.wait(CONSENT_TIMEOUT);
      choice.dismiss();
      answer
   }
}

pub struct ReadLease {
   coordinator: String,
   name:        String,
   scope:       LocalFileScope,
   provider:    ReadSidecar,
   started:     Instant,
   consent:     ConsentState,
}

impl ReadLease {
   fn foreground_current(&self) -> bool {
      self.started.elapsed() < LEASE_LIFETIME && self.scope.foreground_is_current() && self.provider.is_current()
   }

   fn current(&self, ctx: &Ctx<'_>) -> bool {
      self.started.elapsed() < LEASE_LIFETIME && self.scope.is_current(ctx) && self.provider.is_current()
   }

   pub(super) fn settle(&self, ctx: &Ctx<'_>, accepted: bool) -> bool {
      self.consent.approve(accepted && self.current(ctx))
   }

   fn value<'js>(&self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
      projected(ctx, &self.consent, || self.current(ctx), || self.provider.snapshot())
   }

   fn close(&self) {
      self.consent.close();
      let write = lock(&WRITE).upgrade().filter(|write| std::ptr::eq(self, &*write.lease));
      if let Some(write) = write { write.close(); }
   }
}

struct WriteRequest {
   lease: Arc<ReadLease>,
   consent: ConsentState,
   commit: Mutex<bool>,
   finished: AtomicBool,
}

impl WriteRequest {
   fn close(&self) {
      *lock(&self.commit) = false;
      self.consent.close();
   }

   fn foreground_approved(&self) -> bool {
      self.consent.approved() && self.lease.consent.approved()
         && self.lease.started.elapsed() < LEASE_LIFETIME && self.lease.scope.foreground_is_current()
   }

   fn authorize_commit(&self) -> Option<MutexGuard<'_, bool>> {
      let ready = lock(&self.commit);
      (*ready && self.foreground_approved()).then_some(ready)
   }

   fn apply(&self, change: WriteSidecar, open: impl FnOnce() -> Option<Arc<dyn ConsentChoice>>) -> WriteStatus {
      let ready = || self.lease.consent.approved() && self.lease.foreground_current();
      let accepted = ready() && self.consent.wait_for_choice(open);
      if !self.consent.approve(accepted && ready()) { return WriteStatus::Denied; }
      change.commit(|| self.authorize_commit(), || self.foreground_approved() && self.lease.provider.is_current())
   }

}

pub struct WriteResult {
   write: Arc<WriteRequest>,
   status: WriteStatus,
}

impl WriteResult {
   pub(super) fn project(&self, ctx: &Ctx<'_>) -> &'static str {
      use WriteStatus::{Applied, AppliedStale, CallbackFailed, Denied, Unavailable};
      let write = &self.write;
      if write.consent.approved() && write.lease.consent.approved() && write.lease.current(ctx) {
         return self.status.as_str();
      }
      match self.status {
         Applied | CallbackFailed | AppliedStale => AppliedStale,
         Denied => Denied,
         _ => Unavailable,
      }.as_str()
   }
}

fn projected<'js>(
   ctx: &Ctx<'js>,
   consent: &ConsentState,
   current: impl Fn() -> bool,
   snapshot: impl FnOnce() -> Option<Vec<(String, SettingValue)>>,
) -> rquickjs::Result<Value<'js>> {
   if !consent.approved() { return Ok(Value::new_null(ctx.clone())); }
   if !current() { consent.close(); return Ok(Value::new_null(ctx.clone())); }
   let Some(snapshot) = snapshot() else {
      consent.close();
      return Ok(Value::new_null(ctx.clone()));
   };
   let values = Object::new(ctx.clone())?;
   values.set_prototype(None)?;
   for (key, value) in snapshot {
      match value {
         SettingValue::Switch(value) => values.set(key, value)?,
         SettingValue::Number(value) => values.set(key, value)?,
      }
   }
   if !consent.approved() || !current() {
      consent.close();
      return Ok(Value::new_null(ctx.clone()));
   }
   Ok(values.into_value())
}

fn reserve(lease: &Arc<ReadLease>) -> bool {
   let write = lock(&WRITE);
   if write.upgrade().is_some_and(|write| !write.finished.load(Ordering::Acquire)) { return false; }
   let mut leases = lock(&LEASES);
   leases.retain(|candidate| candidate.upgrade().is_some_and(|candidate| {
      !candidate.consent.closed() && candidate.started.elapsed() < LEASE_LIFETIME
   }));
   if leases.len() >= MAX_LEASES || leases.iter().filter_map(Weak::upgrade).any(|other| {
      other.consent.pending() || (lease.coordinator == other.coordinator && lease.name == other.name && other.provider.is_current())
   }) { return false; }
   leases.push(Arc::downgrade(lease));
   true
}

fn reserve_write(write: &Arc<WriteRequest>) -> bool {
   let mut slot = lock(&WRITE);
   if slot.upgrade().is_some_and(|active| !active.finished.load(Ordering::Acquire)) { return false; }
   let leases = lock(&LEASES);
   if !write.lease.consent.approved() || leases.iter().filter_map(Weak::upgrade)
      .any(|lease| lease.consent.pending()) { return false; }
   *slot = Arc::downgrade(write);
   true
}

fn setting(value: &Value<'_>) -> Option<SettingValue> {
   if let Some(value) = value.as_bool() { return Some(SettingValue::Switch(value)); }
   let number = value.as_number().filter(|number| number.is_finite())?;
   Some(SettingValue::Number(number))
}

pub(super) fn revoke(owner: Option<&str>) {
   let mut leases = lock(&LEASES);
   let mut close = Vec::new();
   leases.retain(|candidate| {
      let Some(lease) = candidate.upgrade() else { return false; };
      if owner.is_none_or(|owner| owner == lease.coordinator) {
         close.push(lease);
         return false;
      }
      true
   });
   drop(leases);
   for lease in close { lease.close(); }
}

fn supported(build: Option<DiscordBuild>) -> bool {
   build.is_some_and(|build| build.distro == "windows-x86_64" && build.build == "2.0.101321")
}

pub(super) fn bind<'js>(
   ctx: &Ctx<'js>,
   settings: &Object<'js>,
   owner: &str,
   grant: &Arc<Permissions>,
   requester: Option<Arc<Requester>>,
) -> rquickjs::Result<()> {
   let Some(platform) = crate::platform().filter(|platform| supported(platform.discord_build())) else { return Ok(()); };
   let Some(requester) = requester else { return Ok(()); };
   bind_write(ctx, settings, owner, Arc::clone(&requester), platform)?;
   let (owner, grant) = (owner.to_owned(), Arc::clone(grant));
   let request = Function::new(ctx.clone(), move |ctx: Ctx<'js>, id: String| -> rquickjs::Result<Option<Object<'js>>> {
      let Some(peer) = requester.peers.get(&id) else { return Ok(None); };
      let Some(scope) = LocalFileScope::capture(&ctx, &owner, &grant) else { return Ok(None); };
      let Some(provider) = ReadSidecar::bind(&id, &owner, peer) else { return Ok(None); };

      let prompt = ConsentPrompt {
         coordinator: owner.clone(),
         source: requester.source.clone(),
         coordinator_sha256: requester.sha256.clone(),
         provider: id.clone(),
         provider_sha256: peer.sha256.clone(),
         keys: provider.keys(),
      };
      let lease = Arc::new(ReadLease {
         coordinator: owner.clone(), name: id, scope, provider, started: Instant::now(), consent: ConsentState::new(),
      });
      if !reserve(&lease) { return Ok(None); }
      let pending = Arc::clone(&lease);
      let approval = in_background(&ctx, &owner, move || {
         let accepted = pending.foreground_current()
            && pending.consent.wait_for_choice(|| platform.open_sidecar_read_consent(prompt));
         Settlement::SidecarRead { lease: pending, accepted }
      })?;
      let object = Object::new(ctx.clone())?;
      object.set_prototype(None)?;
      object.set("approved", approval)?;
      let reader = Arc::clone(&lease);
      object.set("read", Function::new(ctx.clone(), move |ctx: Ctx<'js>| reader.value(&ctx))?)?;
      object.set("close", Function::new(ctx.clone(), move || lease.close())?)?;
      Ok(Some(object))
   })?;
   settings.prop("requestSidecarRead", Property::from(request).enumerable())
}

fn bind_write<'js>(
   ctx: &Ctx<'js>,
   settings: &Object<'js>,
   owner: &str,
   requester: Arc<Requester>,
   platform: &'static dyn crate::platform::Platform,
) -> rquickjs::Result<()> {
   if !requester.peers.values().any(|peer| peer.write) { return Ok(()); }
   let owner = owner.to_owned();
   let request = Function::new(ctx.clone(), move |ctx: Ctx<'js>, id: String, key: String, expected: Value<'js>, next: Value<'js>|
      -> rquickjs::Result<Option<Object<'js>>> {
      let Some(peer) = requester.peers.get(&id).filter(|peer| peer.write) else { return Ok(None); };
      let (Some(expected), Some(next)) = (setting(&expected), setting(&next)) else { return Ok(None); };
      let lease = lock(&LEASES).iter().filter_map(Weak::upgrade)
         .find(|lease| lease.coordinator == owner && lease.name == id && lease.consent.approved());
      let Some(lease) = lease.filter(|lease| lease.current(&ctx)) else { return Ok(None); };
      let change = lease.provider.prepare_write(&key, expected, next);
      let object = Object::new(ctx.clone())?;
      object.set_prototype(None)?;
      let change = match change {
         Ok(change) => change,
         Err(status) => {
            let (result, resolve, _) = ctx.promise()?;
            resolve.call::<_, ()>((status.as_str(),))?;
            object.set("result", result)?;
            object.set("close", Function::new(ctx.clone(), || ())?)?;
            return Ok(Some(object));
         },
      };
      let (previous, next) = change.preview();
      let identity = ConsentPrompt {
         coordinator: owner.clone(),
         source: requester.source.clone(),
         coordinator_sha256: requester.sha256.clone(),
         provider: id,
         provider_sha256: peer.sha256.clone(),
         keys: vec![key.clone()],
      };
      let write = Arc::new(WriteRequest {
         lease, consent: ConsentState::new(), commit: Mutex::new(true), finished: AtomicBool::new(false),
      });
      if !reserve_write(&write) { return Ok(None); }
      let pending = Arc::clone(&write);
      object.set("close", Function::new(ctx.clone(), move || write.close())?)?;
      let result = in_background(&ctx, &owner, move || {
         let status = pending.apply(change, || platform.open_sidecar_write_consent(identity, &key, &previous, &next));
         pending.finished.store(true, Ordering::Release);
         Settlement::SidecarWrite(WriteResult { write: pending, status })
      })?;
      object.set("result", result)?;
      Ok(Some(object))
   })?;
   settings.prop("requestSidecarWrite", Property::from(request).enumerable())
}

#[cfg(test)]
mod tests {
   use super::*;
   use std::{cell::Cell, rc::Rc};

   #[test]
   fn quickjs_discloses_only_after_approval_in_the_exact_still_current_scope() {
      let runtime = rquickjs::Runtime::new().unwrap();
      rquickjs::Context::full(&runtime).unwrap().with(check_quickjs);
   }

   fn check_quickjs<'js>(ctx: Ctx<'js>) {
         let consent = Arc::new(ConsentState::new());
         let reads = Rc::new(Cell::new(0));
         let continuing = Rc::new(Cell::new(true));
         let switch_on_read = Rc::new(Cell::new(false));
         let read = {
            let (consent, reads, continuing, switch_on_read) = (consent.clone(), reads.clone(), continuing.clone(), switch_on_read.clone());
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
               projected(&ctx, &consent, || continuing.get(), || {
                  reads.set(reads.get() + 1);
                  if switch_on_read.get() { continuing.set(false); }
                  Some(vec![("enabled".to_owned(), SettingValue::Switch(true)), ("volume".to_owned(), SettingValue::Number(42.0))])
               })
            }).unwrap()
         };
         ctx.globals().set("readSidecar", read).unwrap();
         assert!(ctx.eval::<bool, _>("readSidecar() === null").unwrap());
         assert_eq!(reads.get(), 0);
         assert!(consent.approve(true));
         assert!(ctx.eval::<bool, _>(r#"
            let leaked = false;
            Object.defineProperty(Object.prototype, "volume", {set() { leaked = true; }});
            const data = readSidecar();
            data.enabled === true && data.volume === 42 && data.secret === undefined &&
               Object.getPrototypeOf(data) === null && !leaked
         "#).unwrap());
         switch_on_read.set(true);
         assert!(ctx.eval::<bool, _>("readSidecar() === null").unwrap());
         continuing.set(true);
         assert!(ctx.eval::<bool, _>("readSidecar() === null").unwrap());
         assert_eq!(reads.get(), 2);
   }

   // The fake is polled synchronously; AtomicBool allows testing the same native contract.
   struct NativeChoice(std::sync::atomic::AtomicBool);
   impl ConsentChoice for NativeChoice {
      fn wait(&self, _timeout: Duration) -> bool { true }
      fn dismiss(&self) { self.0.store(true, Ordering::Release); }
   }

   #[test]
   fn closing_pending_native_consent_dismisses_only_its_choice_and_late_approval_fails() {
      let consent = ConsentState::new();
      let choice = Arc::new(NativeChoice(std::sync::atomic::AtomicBool::new(false)));
      assert!(consent.set_choice(choice.clone()));
      consent.close();
      assert!(choice.0.load(Ordering::Acquire));
      assert!(!consent.approve(true));
      assert!(!consent.set_choice(choice));
   }

   #[test]
   fn platform_gate_requires_the_known_stable_windows_x64_pair() {
      assert!(supported(Some(DiscordBuild { build: "2.0.101321".to_owned(), distro: "windows-x86_64" })));
      assert!(!supported(Some(DiscordBuild { build: "2.0.101321".to_owned(), distro: "windows-aarch64" })));
      assert!(!supported(Some(DiscordBuild { build: "2.0.101322".to_owned(), distro: "windows-x86_64" })));
      assert!(!supported(None));
   }

   #[test]
   fn write_arguments_take_only_finite_js_numbers_and_boolean_primitives() {
      let runtime = rquickjs::Runtime::new().unwrap();
      rquickjs::Context::full(&runtime).unwrap().with(|ctx| {
         for (source, expected) in [
            ("true", Some(SettingValue::Switch(true))),
            ("false", Some(SettingValue::Switch(false))),
            ("12", Some(SettingValue::Number(12.0))),
            ("1.5", Some(SettingValue::Number(1.5))),
            ("NaN", None), ("Infinity", None), ("null", None), ("undefined", None),
            ("'12'", None), ("new Number(12)", None), ("({valueOf: () => 12})", None),
         ] {
            assert_eq!(setting(&ctx.eval::<Value<'_>, _>(source).unwrap()), expected, "{source}");
         }
      });
   }
}
