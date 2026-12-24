//! A message's pictures drawn in gray for a plugin's `message-media`
//! decoration, each in color while the pointer is on it. GPUI's `paint_image`
//! takes the flag itself, and the window's ID stack names the message being
//! painted.

use std::sync::OnceLock;

use phoenix_runtime::Decoration;
use phoenix_sigs::locate::paint::Picture;

use super::path::Stack;

static PICTURE: OnceLock<Picture> = OnceLock::new();

#[cfg(all(x86_desktop, any(windows, target_os = "linux")))]
pub fn install(ix: &crate::located::LazyIndex<'_>) {
   match crate::located::PICTURE.get(ix) {
      Ok(picture) => {
         let _ = PICTURE.set(picture);
      },
      Err(err) => log::warn!("gray pictures: {err}"),
   }
}

pub fn supported() -> bool {
   PICTURE.get().is_some()
}

/// Whether pictures may be gray now, which takes the image hook.
pub fn wanted() -> bool {
   supported() && phoenix_runtime::wasm_decorates(Decoration::MessageMedia)
}

/// Sets the flag among the arguments of `paint_image` when the picture is in
/// a message plugins gray and the pointer is not on it.
///
/// # Safety
/// `x` are the arguments of Discord's call of `paint_image`.
pub unsafe fn paint(stack: Stack<'_>, x: &mut [usize; 8]) {
   let Some(picture) = PICTURE.get() else {
      return;
   };
   // The author's avatar is in a message too, but straight in a container
   // Discord gives no name, `el`, where every picture of the content has one.
   // The message's ID is a number beside a name, so it is one of the words on
   // the stack. No other word is a snowflake some plugin gave.
   if stack.names(0).last() == Some(b"el") || !crate::accessories::gray_media(stack.words()) {
      return;
   }
   // SAFETY: the locator checked that these arguments are read as the four
   // floats of a `Bounds`.
   let bounds = picture
      .bounds
      .map(|index| unsafe { (x[index] as *const [f32; 4]).read_unaligned() });
   let over = phoenix_ui_desktop::pointer_in_window().is_some_and(|(px, py)| {
      bounds.iter().all(|&[left, top, width, height]| {
         (left..left + width).contains(&px) && (top..top + height).contains(&py)
      })
   });
   if !over {
      x[picture.gray] = usize::from(true);
   }
}
