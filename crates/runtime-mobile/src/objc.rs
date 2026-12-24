//! The Objective-C runtime, for Foundation and `UIKit` calls.

use std::ffi::{
   CStr,
   c_char,
   c_void,
};

pub type Id = *mut c_void;
pub type Sel = *mut c_void;

#[link(name = "objc")]
unsafe extern "C" {
   fn objc_getClass(name: *const c_char) -> Id;
   pub fn sel_registerName(name: *const c_char) -> Sel;
   pub fn objc_msgSend();
   pub fn objc_autoreleasePoolPush() -> *mut c_void;
   pub fn objc_autoreleasePoolPop(pool: *mut c_void);
}

pub fn class(name: &CStr) -> Id {
   // SAFETY: a lookup by NUL-terminated class name, nil when missing.
   unsafe { objc_getClass(name.as_ptr()) }
}

/// `objc_msgSend` cast to one method's signature, which arm64 requires since
/// it passes no argument count.
macro_rules! send {
   ($receiver:expr, $selector:literal $(, $arg:expr => $kind:ty)* ; $ret:ty) => {{
      // SAFETY: the signature matches the selector's declaration.
      let send = unsafe {
         ::std::mem::transmute::<
            unsafe extern "C" fn(),
            unsafe extern "C" fn($crate::objc::Id, $crate::objc::Sel $(, $kind)*) -> $ret,
         >($crate::objc::objc_msgSend)
      };
      let name = concat!($selector, "\0");
      // SAFETY: a NUL-terminated selector name.
      let selector = unsafe { $crate::objc::sel_registerName(name.as_ptr().cast()) };
      // SAFETY: the receiver is nil or a live object of a class that has the
      // selector.
      unsafe { send($receiver, selector $(, $arg)*) }
   }};
}
pub(crate) use send;
