use std::{
   cell::RefCell,
   collections::{
      HashMap,
      HashSet,
   },
};

use sunbird::plugin::{
   discord_write::{
      Write,
      WriteMethod,
      send,
   },
   entities::Message,
   host::{
      current_user,
      defer,
   },
   log::{
      Level,
      write,
   },
   ui::{
      Mounted,
      add_message_click,
      keys_held,
      toast,
   },
};

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "showSuccessToast",
      title = "Show success notification",
      description = "Show a notification after a Backspace click deletes a message",
      default = false
   )]
   show_success_toast: bool,
   #[setting(
      key = "backspaceClick",
      title = "Backspace click to delete",
      description = "Hold Backspace and click your message to delete it (Desktop only)",
      default = true
   )]
   backspace_click:    bool,
   // Keeps the key of the menu row this replaced, so whoever hid that row is
   // still asked.
   #[setting(
      key = "menuAction",
      title = "Delete without asking",
      description = "Skip the confirmation when you press Discord's own Delete",
      default = true,
      tweak = NoDeleteConfirm
   )]
   #[expect(dead_code, reason = "the host reads this switch itself")]
   skip_confirm:       bool,
}

const CLICK: u32 = 1;

thread_local! {
   static CLICKS: RefCell<Option<Mounted>> = const { RefCell::new(None) };
   static IN_FLIGHT: RefCell<HashSet<u64>> = RefCell::new(HashSet::new());
   static CLICKED: RefCell<HashMap<u64, u64>> = RefCell::new(HashMap::new());
}

/// Only your own messages, since checking Manage Messages for others needs the
/// full permission overwrite walk.
fn own(message: &Message) -> bool {
   let me = current_user();
   me.is_some() && message.author().and_then(|author| author.id()) == me
}

async fn delete(channel: u64, id: u64) -> Result<(), String> {
   let request = Write {
      method: WriteMethod::Delete,
      path:   format!("/channels/{channel}/messages/{id}"),
      body:   None,
   };
   match send(request).await {
      Ok(response) if (200..300).contains(&response.status) => Ok(()),
      // Already gone, as when a click lands twice.
      Ok(response) if response.status == 404 => Ok(()),
      Ok(response) => Err(format!("Discord returned HTTP {}", response.status)),
      Err(err) => Err(format!("{err:?}")),
   }
}

struct QuickDelete;

#[sunbird_sdk::plugin(
   settings: Options,
   grants: [discord_write],
   description: "Deletes messages without asking to confirm",
   version: "2.0.0",
   min_sunbird: "2026.12.20.2205",
   author: "UX-ZERO, amaanq",
)]
impl Plugin for QuickDelete {
   async fn init() -> Result<(), String> {
      sync_clicks(&Options::load());
      Ok(())
   }

   async fn setting_changed(_key: OptionsKey, options: Options) {
      sync_clicks(&options);
   }

   fn message_clicked(_tag: u32, message: &Message) -> bool {
      if !keys_held().is_some_and(|keys| keys.backspace) || !own(message) {
         return false;
      }
      let (Some(channel), Some(id)) = (message.channel(), message.id()) else {
         return false;
      };
      CLICKED.with_borrow_mut(|clicked| clicked.insert(id, channel));
      defer(CLICK, id);
      true
   }

   async fn deferred(_tag: u32, id: u64) {
      let Some(channel) = CLICKED.with_borrow_mut(|clicked| clicked.remove(&id)) else {
         return;
      };
      remove(channel, id).await;
   }
}

/// Asks about clicks only while backspace click is on where the OS reports
/// held keys, since Discord waits on each ask before it handles the click.
fn sync_clicks(options: &Options) {
   let wanted = options.backspace_click && keys_held().is_some();
   CLICKS.with_borrow_mut(|clicks| {
      if !wanted {
         *clicks = None;
      } else if clicks.is_none() {
         match add_message_click(CLICK) {
            Ok(mounted) => *clicks = Some(mounted),
            Err(err) => {
               write(
                  Level::Warn,
                  &format!("quick-delete: no backspace click: {}", err.name()),
               );
            },
         }
      }
   });
}

async fn remove(channel: u64, id: u64) {
   if !IN_FLIGHT.with_borrow_mut(|pending| pending.insert(id)) {
      return;
   }
   let result = delete(channel, id).await;
   IN_FLIGHT.with_borrow_mut(|pending| pending.remove(&id));
   match result {
      Ok(()) if Options::load().show_success_toast => toast("Message deleted"),
      Ok(()) => {},
      Err(reason) => {
         write(Level::Warn, &format!("quick-delete: {reason}"));
         toast(&format!("Delete failed: {reason}"));
      },
   }
}
