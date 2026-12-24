//! The desktop share of the `phoenix` object: `phoenix.ui` and message
//! accessories, and `phoenix.native` for the console.

pub mod commands;
#[cfg(all(windows, target_arch = "x86_64"))]
mod composer_draft;
pub(crate) mod current_place;
pub mod fonts;
mod gif_actions;
#[cfg(all(windows, target_arch = "x86_64"))]
mod install_theme;
#[cfg(all(windows, target_arch = "x86_64"))]
mod local_file;
pub mod native;
pub mod themes;
pub mod ui;
#[cfg(all(windows, target_arch = "x86_64"))]
mod scoped_pages;
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) mod soundboard_media;
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) mod soundboard_preview;
#[cfg(all(windows, target_arch = "x86_64"))]
mod window_caption;

use std::{
   cell::RefCell,
   collections::HashMap,
};

use phoenix_runtime::ShortcutSpec as Shortcut;
use rquickjs::{
   Ctx,
   Function,
   JsLifetime,
};

use crate::{
   accessories,
   context_menu,
   emoji,
   holds,
   js::{
      commands::Registered,
      gif_actions::DesktopGifAction,
      ui::{
         DesktopAccessory,
         DesktopAction,
         DesktopMember,
      },
   },
   looks::{
      self,
      Owner,
   },
   members::Place,
   server_tooltip,
   sticker,
   toolbar,
};

/// What a floating panel's plugin asked to hear about it. The panel itself
/// lives in `crate::floating_panels`, which only knows ids.
pub struct PanelHandlers<'js> {
   /// The plugin that opened it, so unloading one takes its panels with it.
   pub plugin:      String,
   pub on_close:    Option<Function<'js>>,
   pub on_move:     Option<Function<'js>>,
   pub on_minimize: Option<Function<'js>>,
}

/// The `phoenix.ui.openPage` page on screen and the plugin that opened it,
/// which unloading that plugin closes.
pub struct OpenPage {
   pub plugin: String,
   /// The modal's id, which closes it.
   pub modal:  u64,
   /// The id its sections are keyed by, which frees their boxes.
   pub page:   u64,
}

/// Which kind of section a handler belongs to, so a report is only run by
/// the handler of the kind that sent it: a plugin can put something else in
/// a section's place while its drag or its keystroke is still in flight.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ControlKind {
   /// A track, with its scale and thumb count, so a drag of another track in
   /// this place cannot hand its numbers to this one.
   Track(crate::slider::Shape),
   Toggle,
   Text,
   /// A select, with a hash of the values its menu offers.
   Pick(u64),
}

/// A page's or panel's section handler.
pub struct SectionHandler<'js> {
   pub plugin: String,
   pub kind:   ControlKind,
   pub func:   Function<'js>,
}

/// What a floating panel's header item presses.
pub struct HeaderPress<'js> {
   pub plugin: String,
   pub func:   Function<'js>,
   /// The number of the header row it was handed in, so a press on a row an
   /// update replaced runs nothing.
   pub header: u64,
}

type ShortcutHandler<'js> = (u64, String, Option<Shortcut>, Function<'js>);

/// What plugins registered with the desktop UI, kept in the runtime's userdata
/// next to the core's registry.
#[derive(Default)]
pub struct Desktop<'js> {
   /// `phoenix.ui.addMessageAccessory` callbacks.
   pub accessories:      RefCell<Vec<DesktopAccessory<'js>>>,
   /// `phoenix.ui.addMemberDecoration` callbacks.
   pub members:          RefCell<Vec<DesktopMember<'js>>>,
   /// `phoenix.ui.addMessageHeaderDecoration` callbacks.
   pub headers:          RefCell<Vec<DesktopMember<'js>>>,
   /// `phoenix.ui.addServerTooltip` callbacks.
   pub server_tooltips:  RefCell<Vec<DesktopMember<'js>>>,
   /// `phoenix.ui.addChannelDecoration` callbacks.
   pub channels:         RefCell<Vec<DesktopMember<'js>>>,
   /// `phoenix.ui.addMessageAction` callbacks.
   pub actions:          RefCell<Vec<DesktopAction<'js>>>,
   /// `phoenix.ui.addGifAction` callbacks and native menu registrations.
   pub gif_actions:      RefCell<Vec<DesktopGifAction<'js>>>,
   /// Active `phoenix.ui.openPage` button callbacks, keyed by button ID.
   pub page_buttons:     RefCell<HashMap<u64, (u64, String, Function<'js>)>>,
   /// The handler of a page's or floating panel's track, switch, field or
   /// select, keyed by page and place so a drag or keystroke keeps one
   /// callback across the redraws it causes.
   pub page_controls:    RefCell<HashMap<(u64, usize), SectionHandler<'js>>>,
   /// What a floating panel's header items press, by panel and place, with
   /// the number of the row they were handed in so a press queued against an
   /// older row runs nothing. Apart from `page_controls`, since a header is
   /// replaced on its own.
   pub panel_headers:    RefCell<HashMap<(u64, usize), HeaderPress<'js>>>,
   /// `phoenix.ui.notify` `onPress` callbacks, keyed by banner ID.
   pub notices:          RefCell<HashMap<u64, (String, Function<'js>)>>,
   /// `phoenix.ui.showFloatingPanel` panels, keyed by floating panel id.
   pub floating_panels:  RefCell<HashMap<u64, PanelHandlers<'js>>>,
   /// The newest `phoenix.ui.openPage` page: a page replaces the one before.
   pub open_page:        RefCell<Option<OpenPage>>,
   #[cfg(all(windows, target_arch = "x86_64"))]
   scoped_pages:         RefCell<HashMap<u64, scoped_pages::ScopedPage<'js>>>,
   #[cfg(all(windows, target_arch = "x86_64"))]
   caption_owners:       RefCell<HashMap<String, std::sync::Arc<window_caption::Owner>>>,
   /// `phoenix.messages.onEmojiPick` handlers by id and plugin. Desktop has
   /// no picker presses to give them, only the unlock they turn on.
   pub emoji_pickers:    RefCell<Vec<(u64, String)>>,
   /// `phoenix.messages.onStickerPick` handlers by id and plugin.
   pub sticker_pickers:  RefCell<Vec<(u64, String, Function<'js>)>>,
   /// `phoenix.ui.onEvent("rowDoubleTap")` handlers by id and plugin.
   pub double_taps:      RefCell<Vec<(u64, String, Function<'js>)>>,
   /// `phoenix.ui.onEvent("rowClick")` handlers by id and plugin.
   pub row_clicks:       RefCell<Vec<(u64, String, Function<'js>)>>,
   /// `phoenix.ui.addHeaderButton` handlers by id and plugin.
   pub header_buttons:   RefCell<Vec<(u64, String, Function<'js>)>>,
   /// `phoenix.ui.addComposerButton` presses by id and plugin.
   pub composer_buttons: RefCell<Vec<(u64, String, Function<'js>)>>,
   /// `phoenix.ui.addServerListButton` presses by id and plugin.
   pub rail_buttons:     RefCell<Vec<(u64, String, Function<'js>)>>,
   /// Global bindings are matched by ID on Windows, focused ones by chord.
   pub shortcuts:        RefCell<Vec<ShortcutHandler<'js>>>,
   /// `phoenix.ui.addUserPanel` panels by id and plugin.
   pub user_panels:      RefCell<Vec<(u64, String)>>,
   /// The presses of those panels' buttons.
   pub user_panel_buttons: RefCell<Vec<ui::UserPanelPress<'js>>>,
   /// `phoenix.commands.register` commands by lowercase name.
   pub commands:         RefCell<HashMap<String, Registered<'js>>>,
}

impl<'js> Desktop<'js> {
   /// The decorations `place` draws.
   pub const fn decorations(&self, place: Place) -> &RefCell<Vec<DesktopMember<'js>>> {
      match place {
         Place::Members => &self.members,
         Place::Headers => &self.headers,
         Place::Channels => &self.channels,
      }
   }
}

// SAFETY: every field is bound to 'js, and Changed swaps exactly that lifetime.
unsafe impl<'js> JsLifetime<'js> for Desktop<'js> {
   type Changed<'to> = Desktop<'to>;
}

/// Closes pages owned by this plugin and releases their native controls.
fn unload_pages(ctx: &Ctx<'_>, registry: &Desktop<'_>, name: &str) {
   #[cfg(all(windows, target_arch = "x86_64"))]
   scoped_pages::unload(ctx, registry, name);
   #[cfg(not(all(windows, target_arch = "x86_64")))]
   let _ = ctx;
   // An open ordinary page would show controls whose handlers are gone.
   let page = registry.open_page.borrow_mut().take_if(|page| page.plugin == name);
   if let Some(page) = page
      && crate::modal::close_page(page.modal)
   {
      crate::modal::recycle_page_later(Some(page.page), &[]);
   }
}

/// Drops the server tooltip lines `name` added, and repaints the tooltip on
/// screen without them.
fn unload_server_tooltips(registry: &Desktop<'_>, name: &str) {
   let mut tooltips = registry.server_tooltips.borrow_mut();
   let before = tooltips.len();
   tooltips.retain(|entry| entry.plugin != name);
   if tooltips.len() != before {
      server_tooltip::set_active_count(tooltips.len());
      server_tooltip::clear_cache();
   }
}

/// Drops the accessories, member decorations, server tooltip lines, context
/// menu and GIF actions, open page callbacks, banners, emoji pick handlers, hidden
/// counts, call idle holds, avatar viewer unlocks, sidebar collapses, forward
/// stays, header, composer and server list buttons and shortcuts `name`
/// registered and redraws Discord without them.
pub fn unload(ctx: &Ctx<'_>, name: &str) {
   let Some(registry) = ctx.userdata::<Desktop<'_>>() else {
      return;
   };
   let mut list = registry.accessories.borrow_mut();
   let before = list.len();
   list.retain(|entry| entry.plugin != name);
   if list.len() != before {
      accessories::set_active_count(list.len());
      accessories::clear_cache();
      accessories::redraw();
   }
   drop(list);

   unload_server_tooltips(&registry, name);

   for place in [Place::Members, Place::Headers, Place::Channels] {
      let mut decorations = registry.decorations(place).borrow_mut();
      let before = decorations.len();
      decorations.retain(|entry| entry.plugin != name);
      if decorations.len() != before {
         place.decorations().set_active_count(
            decorations.len(),
            decorations.iter().any(|entry| entry.observe_visible),
         );
         place.decorations().clear_cache();
         place.redraw();
      }
   }

   let mut actions = registry.actions.borrow_mut();
   let before_actions = actions.len();
   actions.retain(|entry| entry.plugin != name);
   if actions.len() != before_actions {
      let meta = actions.iter().map(DesktopAction::meta).collect();
      context_menu::sync_actions(meta);
   }
   drop(actions);

   registry.gif_actions.borrow_mut().retain(|entry| entry.plugin != name);

   registry
      .page_buttons
      .borrow_mut()
      .retain(|_, (_, plugin, _)| plugin != name);
   registry
      .notices
      .borrow_mut()
      .retain(|_, (plugin, _)| plugin != name);
   crate::notices::remove_plugin(name);
   registry
      .floating_panels
      .borrow_mut()
      .retain(|_, handlers| handlers.plugin != name);
   registry
      .page_controls
      .borrow_mut()
      .retain(|_, handler| handler.plugin != name);
   registry
      .panel_headers
      .borrow_mut()
      .retain(|_, press| press.plugin != name);
   crate::floating_panels::close_owner(name);
   unload_pages(ctx, &registry, name);
   #[cfg(all(windows, target_arch = "x86_64"))]
   window_caption::unload(&registry, name);

   let mut pickers = registry.emoji_pickers.borrow_mut();
   pickers.retain(|(_, plugin)| plugin != name);
   emoji::unlock(!pickers.is_empty());
   drop(pickers);

   registry.sticker_pickers.borrow_mut().retain(|(_, plugin, _)| plugin != name);
   sticker::set_active(!registry.sticker_pickers.borrow().is_empty());

   registry.double_taps.borrow_mut().retain(|(_, plugin, _)| plugin != name);
   registry.row_clicks.borrow_mut().retain(|(_, plugin, _)| plugin != name);
   ui::refresh_row_clicks(&registry);

   registry
      .header_buttons
      .borrow_mut()
      .retain(|(id, plugin, _)| {
         let held = plugin == name;
         if held {
            toolbar::remove(*id);
         }
         !held
      });

   ui::unload_composer_buttons(&registry, name);
   ui::unload_rail_buttons(&registry, name);

   ui::unload_shortcuts(&registry, name);
   ui::unload_user_panels(&registry, name);
   crate::views::remove(None, name);

   holds::forget(name);
   commands::unload(&registry, name);
   looks::release(&Owner::Js(name.to_owned()));
}
