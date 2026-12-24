//! Tweaks several plugins may hold at once.

use std::sync::{
   Mutex,
   MutexGuard,
   PoisonError,
   atomic::Ordering,
};

use crate::{
   bridge,
   patches::ACTIVE,
};

pub struct Holds(Mutex<Vec<u64>>);

impl Holds {
   pub const fn new() -> Self {
      Self(Mutex::new(Vec::new()))
   }

   fn handles(&self) -> MutexGuard<'_, Vec<u64>> {
      self.0.lock().unwrap_or_else(PoisonError::into_inner)
   }

   pub fn take(&self) -> u64 {
      let handle = bridge::next_handle();
      self.handles().push(handle);
      ACTIVE.store(true, Ordering::Release);
      handle
   }

   pub fn release(&self, handle: u64) -> bool {
      let mut handles = self.handles();
      let Some(at) = handles.iter().position(|&held| held == handle) else {
         return false;
      };
      handles.swap_remove(at);
      true
   }

   pub fn any(&self) -> bool {
      !self.handles().is_empty()
   }
}
