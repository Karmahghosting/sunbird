//! The page nodes with no component of Discord's: side by side panes, and a
//! right-click menu over a node.

use std::{
   cell::{
      Cell,
      RefCell,
   },
   ffi::c_void,
   sync::{
      Arc,
      Mutex,
      PoisonError,
   },
};

use phoenix_runtime::{
   ButtonStyle,
   PageEvent,
   PageKind,
   PageNode,
};

use super::{
   ALIGN_CENTER,
   ALIGN_START,
   Listing,
   MODAL_PRESS_VTBL,
   ModalAction,
   OVERFLOW_SCROLL,
   PHASE_BUBBLE,
   POSITION_ABSOLUTE,
   Tree,
   W_FULL,
   div_with_id,
   gpui_px,
   hovered,
   listen_mouse_down,
   lookup_modal_action,
   on_mouse_down,
   over_dialog,
   page_work,
   refresh_overlays,
   register_modal_action,
   stop_propagation,
   swallow_presses,
   theme_color,
};
use crate::{
   gpui::{
      self,
      RawDiv,
      RcFnVtbl,
   },
   scrolling,
};

/// What a short window has around the panes: 113px outside the dialog, its
/// title's 74 and the body's padding. Any less and the body scrolls too.
pub(super) const DIALOG_CHROME: f32 = 212.0;
/// How much of the window the panes take at most, as Vencord's `80vh`.
const WINDOW_SHARE: f32 = 0.8;
/// The line under each row of the second pane.
const RULE: f32 = 2.0;
/// Space a pane keeps at its right, as Vencord's 8px padding beside Discord's
/// thin scroller: an 8px track whose thumb shows 4px of it.
const GUTTER: f32 = 16.0;
const TRACK: f32 = 8.0;
const BAR: f32 = 4.0;
/// Between a details row's mark, name and info icon.
const ROW_GAP: f32 = 5.0;
/// The bottom of the panes that fades into the dialog.
const FADE: f32 = 40.0;

const MENU_WIDTH: f32 = 188.0;
const MENU_ROW: f32 = 32.0;
const MENU_PAD: f32 = 8.0;

const TOP: usize = 0;
const RIGHT: usize = 1;
const BOTTOM: usize = 2;
const LEFT: usize = 3;

/// The menu open over a page: its node, and where it was right-clicked.
#[derive(Clone, Copy)]
struct OpenMenu {
   page:    u64,
   node:    u32,
   at:      (f32, f32),
   /// Whether the page is drawn outside the modal.
   outside: bool,
}

static OPEN: Mutex<Option<OpenMenu>> = Mutex::new(None);

fn open_menu() -> Option<OpenMenu> {
   *OPEN.lock().unwrap_or_else(PoisonError::into_inner)
}

fn set_menu(menu: Option<OpenMenu>) -> bool {
   let had = std::mem::replace(
      &mut *OPEN.lock().unwrap_or_else(PoisonError::into_inner),
      menu,
   );
   if had.is_some() || menu.is_some() {
      refresh_overlays();
   }
   had.is_some()
}

/// Closes the open menu and returns whether there was one.
pub(super) fn close_menu() -> bool {
   set_menu(None)
}

thread_local! {
   /// The open menu as this frame's tree drew it, which goes over the dialog
   /// rather than inside the box it was opened in.
   static DRAWN: RefCell<Option<RawDiv>> = const { RefCell::new(None) };
}

/// Forgets a menu an earlier frame drew for nothing.
pub(super) fn start_frame() {
   DRAWN.set(None);
}

/// The menu open over the modal's page, or over one outside it, once the trees
/// that may hold its node were drawn.
pub(super) fn take_menu(outside: bool) -> Option<RawDiv> {
   let drawn = DRAWN.take();
   if drawn.is_none() {
      // Its node may be gone, and Escape would close the menu nobody sees.
      let _ = OPEN
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .take_if(|menu| menu.outside == outside);
   }
   drawn
}

thread_local! {
   /// The pointer position of the press opening the menu.
   static PRESS: Cell<Option<(f32, f32)>> = const { Cell::new(None) };
}

static MENU_OPEN_VTBL: RcFnVtbl = RcFnVtbl::zst(menu_open as *const c_void);
static MENU_PICK_VTBL: RcFnVtbl = RcFnVtbl::zst(menu_pick as *const c_void);
static MENU_AWAY_VTBL: RcFnVtbl = RcFnVtbl::zst(menu_away as *const c_void);

/// A right press on a node with a menu, with the Rust ABI of every press
/// listener here.
unsafe fn menu_open(
   data: *const u8,
   event: *const c_void,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   _app: *mut u8,
) {
   let _ = std::panic::catch_unwind(|| {
      if phase == PHASE_BUBBLE
         && crate::double_click::right_press(event)
         && hovered(hitbox, window)
         && let Some(ModalAction::PageButton(open)) =
            lookup_modal_action((data as u64).wrapping_sub(1))
      {
         // Not handed to a worker: the menu opens where this press was.
         PRESS.set(crate::double_click::press_position(event));
         open();
      }
   });
}

/// A press on a menu's row.
unsafe fn menu_pick(
   data: *const u8,
   event: *const c_void,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   app: *mut u8,
) {
   let _ = std::panic::catch_unwind(|| {
      if phase != PHASE_BUBBLE || !hovered(hitbox, window) {
         return;
      }
      if crate::double_click::primary_press(event)
         && let Some(ModalAction::PageButton(pick)) =
            lookup_modal_action((data as u64).wrapping_sub(1))
      {
         close_menu();
         page_work(move || pick());
      }
      // SAFETY: GPUI passes the live `&mut App`.
      unsafe { stop_propagation(app) };
   });
}

/// A press anywhere off an open menu, which only closes it.
unsafe fn menu_away(
   _data: *const u8,
   _event: *const c_void,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   app: *mut u8,
) {
   let _ = std::panic::catch_unwind(|| {
      if phase == PHASE_BUBBLE && hovered(hitbox, window) {
         close_menu();
         // SAFETY: GPUI passes the live `&mut App`.
         unsafe { stop_propagation(app) };
      }
   });
}

impl Tree<'_> {
   /// The first child in a column `width` wide, a line, and the others as
   /// rows with a line between them, each side scrolling on its own above a
   /// fade into the dialog.
   pub(super) fn panes(&self, node: &PageNode, width: u32, height: u32) -> Option<RawDiv> {
      let px = |size: u32| f32::from(u16::try_from(size).unwrap_or(u16::MAX));
      let room = crate::floating_panels::window_height().map_or(f32::MAX, |window| {
         (window - DIALOG_CHROME)
            .min(window * WINDOW_SHARE)
            .max(2.0 * FADE)
      });
      let height = px(height).min(room);
      let (list, rest) = node.children.split_at(node.children.len().min(1));
      let rule = theme_color("background-mod-normal", 0.1);
      let mut row = gpui::h_row(8.0, false)?;
      gpui::style_div(&mut row, |s| {
         s.length(s.at.size[0], W_FULL);
         s.length(s.at.size[1], gpui_px(height));
         s.set(s.at.align_items, ALIGN_START);
      });
      let list_tree = Tree {
         listing: Listing::List,
         ..*self
      };
      let mut left = list_tree.pane(&format!("{}-list", self.id(node)), list, height, rule)?;
      gpui::style_div(&mut left, |s| {
         s.length(s.at.size[0], gpui_px(px(width)));
         s.float(s.at.flex_shrink, 0.0);
      });
      let mut line = gpui::raw_div()?;
      gpui::style_div(&mut line, |s| {
         s.length(s.at.size[0], gpui_px(2.0));
         s.length(s.at.size[1], gpui_px(height));
         s.float(s.at.flex_shrink, 0.0);
         s.solid_background(rule);
      });
      let details = Tree {
         listing: Listing::Details,
         ..*self
      };
      let mut right = details.pane(&format!("{}-rest", self.id(node)), rest, height, rule)?;
      gpui::style_div(&mut right, |s| {
         s.length(s.at.size[0], W_FULL);
         s.length(s.at.min_size[0], gpui_px(0.0));
      });
      row = gpui::push_div(row, left);
      row = gpui::push_div(row, line);
      row = gpui::push_div(row, right);
      let mut fade = gpui::raw_div()?;
      let surface = crate::mana_theme::sunbird_palette().bg_surface;
      gpui::style_div(&mut fade, |s| {
         s.set(s.at.position, POSITION_ABSOLUTE);
         for side in [RIGHT, BOTTOM, LEFT] {
            s.length(s.at.inset[side], gpui_px(0.0));
         }
         s.length(s.at.size[1], gpui_px(FADE));
         s.fade_background(crate::mana_theme::color_to_hsla(surface, Some(1.0)));
      });
      Some(gpui::push_div(row, fade))
   }

   /// `nodes` in a box `height` tall that scrolls beside a bar, which builds
   /// without GPUI's scroll handle go without.
   fn pane(&self, id: &str, nodes: &[PageNode], height: f32, rule: [f32; 4]) -> Option<RawDiv> {
      let mut inner = gpui::v_stack(0.0)?;
      gpui::style_div(&mut inner, |s| {
         s.length(s.at.size[0], W_FULL);
         s.length(s.at.size[1], gpui_px(height));
         s.length(s.at.padding[RIGHT], gpui_px(GUTTER));
         s.length(s.at.padding[BOTTOM], gpui_px(FADE / 2.0));
         s.set(s.at.overflow_y, OVERFLOW_SCROLL);
      });
      let mut inner = div_with_id(self.msym, inner, id);
      for (at, child) in nodes.iter().enumerate() {
         let drawn = match child.kind {
            PageKind::Row { .. } if self.listing == Listing::Details => {
               let mut row = gpui::h_row(ROW_GAP, false)?;
               gpui::style_div(&mut row, |s| s.set(s.at.align_items, ALIGN_CENTER));
               Some(self.children(row, child))
            },
            _ => self.build(child),
         };
         let Some(mut drawn) = drawn else {
            continue;
         };
         if self.listing == Listing::Details {
            let last = at + 1 == nodes.len();
            let mut item = gpui::raw_div()?;
            gpui::style_div(&mut item, |s| {
               s.length(s.at.size[0], W_FULL);
               for (side, pad) in [(TOP, 10.0), (RIGHT, 2.0), (BOTTOM, 10.0), (LEFT, 10.0)] {
                  s.length(s.at.padding[side], gpui_px(pad));
               }
               if !last {
                  s.length(s.at.border_widths[BOTTOM], gpui_px(RULE));
                  s.hsla(s.at.border_color, rule);
               }
            });
            drawn = gpui::push_div(item, drawn);
         }
         inner = gpui::push_div(inner, drawn);
      }
      self.beside_bar(inner, id, nodes, height)
   }

   /// `inner`, the scrolling box `id` up to `height` tall holding `nodes`,
   /// with its bar over its right edge.
   pub(super) fn beside_bar(
      &self,
      mut inner: RawDiv,
      id: &str,
      nodes: &[PageNode],
      height: f32,
   ) -> Option<RawDiv> {
      let thumb = scrolling::attach(&mut inner, id, nodes, height, self.window, self.app);
      let outer = gpui::push_div(gpui::raw_div()?, inner);
      let Some(thumb) = thumb else {
         return Some(outer);
      };
      let mut bar = gpui::raw_div()?;
      gpui::style_div(&mut bar, |s| {
         s.set(s.at.position, POSITION_ABSOLUTE);
         s.length(s.at.inset[TOP], gpui_px(thumb.top));
         s.length(s.at.inset[RIGHT], gpui_px((TRACK - BAR) / 2.0));
         s.length(s.at.size[0], gpui_px(BAR));
         s.length(s.at.size[1], gpui_px(thumb.height));
         s.lengths(&s.at.corner_radii, gpui_px(BAR / 2.0));
         s.solid_background(theme_color("scrollbar-thin-thumb", 0.35));
      });
      let id = id.to_owned();
      let action = register_modal_action(ModalAction::PageButton(Arc::new(move || {
         scrolling::grab(&id);
      })));
      listen_mouse_down(&mut bar, (action + 1) as *mut u8, &MODAL_PRESS_VTBL);
      Some(gpui::push_div(outer, bar))
   }

   /// The first child with a right-click menu listing the others, drawn aside
   /// for [`take_menu`] while it is open.
   pub(super) fn with_menu(&self, node: &PageNode) -> Option<RawDiv> {
      let (content, rows) = node.children.split_first()?;
      let mut wrap = gpui::raw_div()?;
      gpui::style_div(&mut wrap, |s| s.length(s.at.size[0], W_FULL));
      let mut wrap = gpui::push_div(wrap, self.build(content)?);
      if rows.is_empty() {
         return Some(wrap);
      }
      let (page, key) = (self.page, node.key);
      let outside = super::draws_outside_modal();
      let action = register_modal_action(ModalAction::PageButton(Arc::new(move || {
         if let Some(at) = PRESS.take() {
            set_menu(Some(OpenMenu {
               page,
               node: key,
               at,
               outside,
            }));
         }
      })));
      listen_mouse_down(&mut wrap, (action + 1) as *mut u8, &MENU_OPEN_VTBL);
      if let Some(menu) = open_menu().filter(|menu| (menu.page, menu.node) == (page, key)) {
         DRAWN.set(self.menu(rows, menu.at));
      }
      Some(wrap)
   }

   fn menu(&self, rows: &[PageNode], at: (f32, f32)) -> Option<RawDiv> {
      #[expect(clippy::cast_precision_loss, reason = "a menu's few rows")]
      let height = 2.0f32.mul_add(MENU_PAD, rows.len() as f32 * MENU_ROW);
      let (right, bottom) = crate::floating_panels::window_size().unwrap_or((f32::MAX, f32::MAX));
      let mut layer = gpui::raw_div()?;
      gpui::style_div(&mut layer, |s| {
         s.set(s.at.position, POSITION_ABSOLUTE);
         s.lengths(&s.at.inset, gpui_px(0.0));
      });
      on_mouse_down(&mut layer, &MENU_AWAY_VTBL);
      let mut card = menu_card()?;
      gpui::style_div(&mut card, |s| {
         s.set(s.at.position, POSITION_ABSOLUTE);
         s.length(
            s.at.inset[LEFT],
            gpui_px(at.0.min(right - MENU_WIDTH - MENU_PAD).max(0.0)),
         );
         s.length(
            s.at.inset[TOP],
            gpui_px(at.1.min(bottom - height - MENU_PAD).max(0.0)),
         );
      });
      for row in rows {
         if let Some(row) = self.menu_row(row) {
            card = gpui::push_div(card, row);
         }
      }
      swallow_presses(&mut card);
      Some(gpui::push_div(layer, card))
   }

   fn menu_row(&self, node: &PageNode) -> Option<RawDiv> {
      let PageKind::Button {
         label,
         icon,
         style,
         disabled,
         ..
      } = &node.kind
      else {
         return None;
      };
      let pal = crate::mana_theme::sunbird_palette();
      let color = |color| crate::mana_theme::color_to_hsla(color, None);
      let (text, tint) = if *style == ButtonStyle::Danger {
         (color(pal.danger), color(pal.danger))
      } else {
         (color(pal.text), color(pal.text_muted))
      };
      let mut row = gpui::h_row(8.0, false)?;
      gpui::style_div(&mut row, |s| {
         s.length(s.at.size[1], gpui_px(MENU_ROW));
         s.pad_xy(8.0, 0.0);
         s.lengths(&s.at.corner_radii, gpui_px(4.0));
         if *disabled {
            s.float(s.at.opacity, 0.5);
         }
      });
      if let Some(path) = icon.as_ref().and_then(crate::icons::path)
         && let Some(mut glyph) = gpui::svg_any(path, gpui_px(18.0), tint)
      {
         gpui::push_any(&mut row, &mut glyph);
      }
      row = gpui::push_div(row, gpui::text_line(label, text, 14.0, Some(500.0))?);
      #[cfg(x86_desktop)]
      if !*disabled && gpui::supports_hover_style() {
         gpui::hover_style(&mut row, &format!("{}-menu", self.id(node)), |s| {
            s.solid_background(over_dialog(0.1));
         });
         if !node.children.is_empty() {
            row = gpui::push_div(row, self.beside(node)?);
         }
      }
      if !*disabled {
         let on_event = Arc::clone(self.on_event);
         let key = node.key;
         let action = register_modal_action(ModalAction::PageButton(Arc::new(move || {
            on_event(PageEvent::Pressed(key));
         })));
         gpui::pointing(&mut row);
         listen_mouse_down(&mut row, (action + 1) as *mut u8, &MENU_PICK_VTBL);
      }
      Some(row)
   }

   /// What a menu's row holds, in a card right of it that only shows while the
   /// pointer is over the row.
   #[cfg(x86_desktop)]
   fn beside(&self, node: &PageNode) -> Option<RawDiv> {
      let mut layer = gpui::raw_div()?;
      gpui::style_div(&mut layer, |s| {
         s.set(s.at.position, POSITION_ABSOLUTE);
         s.lengths(&s.at.inset, gpui_px(0.0));
         s.float(s.at.opacity, 0.0);
      });
      gpui::hover_style(&mut layer, &format!("{}-beside", self.id(node)), |s| {
         s.float(s.at.opacity, 1.0);
      });
      let mut card = menu_card()?;
      gpui::style_div(&mut card, |s| {
         s.set(s.at.position, POSITION_ABSOLUTE);
         s.length(s.at.inset[LEFT], gpui_px(MENU_WIDTH - MENU_PAD));
         s.length(s.at.inset[TOP], gpui_px(-MENU_PAD));
      });
      Some(gpui::push_div(layer, self.children(card, node)))
   }
}

/// A menu's surface, as wide as a menu.
fn menu_card() -> Option<RawDiv> {
   let pal = crate::mana_theme::sunbird_palette();
   let mut card = gpui::v_stack(0.0)?;
   gpui::style_div(&mut card, |s| {
      s.length(s.at.size[0], gpui_px(MENU_WIDTH));
      s.lengths(&s.at.padding, gpui_px(MENU_PAD));
      s.lengths(&s.at.corner_radii, gpui_px(8.0));
      s.solid_background(crate::mana_theme::color_to_hsla(pal.bg_surface, Some(1.0)));
      s.lengths(&s.at.border_widths, gpui_px(1.0));
      s.hsla(s.at.border_color, over_dialog(0.12));
   });
   Some(card)
}
