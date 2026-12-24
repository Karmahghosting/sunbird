//! Reaction and poll rows both ask for an avatar before laying out the name.
//! Keep only the resolved color between those two calls. Newer builds no
//! longer keep a reference to the person by the time they lay out the name.

use std::{
   cell::Cell,
   ffi::c_void,
   sync::OnceLock,
};

use phoenix_hook::image::Image;
use phoenix_runtime::RoleColorPlace;
use phoenix_sigs::{
   Found,
   locate::role_colors::{
      self,
      DialogName,
   },
};

type Avatar = unsafe extern "C" fn(*mut c_void, *const u8, u64, u64, *mut c_void) -> *mut c_void;
type Line = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type TextColor = unsafe extern "C" fn(*mut c_void, u32) -> *mut c_void;

pub struct Dialog {
   place:  RoleColorPlace,
   avatar: OnceLock<(Avatar, isize)>,
   line:   OnceLock<(Line, TextColor)>,
}
pub static REACTORS: Dialog = Dialog::new(RoleColorPlace::Reactors);
pub static VOTERS: Dialog = Dialog::new(RoleColorPlace::PollVoters);

thread_local! {
   static REACTOR: Cell<Option<u32>> = const { Cell::new(None) };
   static VOTER: Cell<Option<u32>> = const { Cell::new(None) };
}

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let Ok(text) = crate::located::HEADER_TEXT.get(ix) else {
      return;
   };
   let reactor = crate::located::get("role_colors::reactor_name", || {
      role_colors::reactor_name(ix)
   });
   let voter = crate::located::get("role_colors::voter_name", || role_colors::voter_name(ix));
   REACTORS.install(image, reactor, text.color, avatar::<false>, name::<false>);
   VOTERS.install(image, voter, text.color, avatar::<true>, name::<true>);
}

impl Dialog {
   const fn new(place: RoleColorPlace) -> Self {
      Self {
         place,
         avatar: OnceLock::new(),
         line: OnceLock::new(),
      }
   }

   pub fn ready(&self) -> bool {
      self.line.get().is_some()
   }

   fn install(
      &self,
      image: &Image<'static>,
      found: Found<DialogName>,
      color: usize,
      avatar: Avatar,
      line: Line,
   ) {
      let found = match found {
         Ok(found) => found,
         Err(err) => {
            log::warn!("role colors: {err}");
            return;
         },
      };
      // SAFETY: both are calls in this row, located before any view renders.
      // The avatar receives the person and the optional guild. The single-line
      // setter and the header color setter take the same text node.
      unsafe {
         let Some(orig) =
            crate::hook_call::<Avatar>(image, found.avatar, avatar as usize, "dialog avatar")
         else {
            return;
         };
         let _ = self.avatar.set((orig, found.user));
         if let Some(orig) =
            crate::hook_call::<Line>(image, found.site, line as usize, "dialog name")
         {
            let _ = self
               .line
               .set((orig, std::mem::transmute::<usize, TextColor>(color)));
         }
      }
   }
}

fn dialog<const POLL: bool>() -> (
   &'static Dialog,
   &'static std::thread::LocalKey<Cell<Option<u32>>>,
) {
   if POLL {
      (&VOTERS, &VOTER)
   } else {
      (&REACTORS, &REACTOR)
   }
}

unsafe extern "C" fn avatar<const POLL: bool>(
   out: *mut c_void,
   person: *const u8,
   some: u64,
   guild: u64,
   cx: *mut c_void,
) -> *mut c_void {
   let (row, pending) = dialog::<POLL>();
   let (original, user) = row.avatar.wait();
   let color = if some == 1 && super::shows(row.place) && !person.is_null() {
      // SAFETY: the same user field the avatar call reads from its second argument.
      super::member_color(guild, unsafe {
         person.offset(*user).cast::<u64>().read_unaligned()
      })
   } else {
      None
   };
   // SAFETY: forwarded unchanged.
   let result = unsafe { original(out, person, some, guild, cx) };
   pending.set(color);
   result
}

unsafe extern "C" fn name<const POLL: bool>(node: *mut c_void) -> *mut c_void {
   let (row, pending) = dialog::<POLL>();
   let (original, set) = row.line.wait();
   let color = pending.take();
   // SAFETY: the node belongs to this call and both setters return it.
   unsafe {
      let node = original(node);
      if let Some(rgb) = color
         && super::shows(row.place)
      {
         return set(node, rgb);
      }
      node
   }
}
