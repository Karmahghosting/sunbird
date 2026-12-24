//! Port of Vencord's QuickMention by kemo.
//! https://github.com/Vendicated/Vencord/tree/main/src/plugins/quickMention

use std::cell::RefCell;

use sunbird::plugin::{
   entities::Message,
   types::Icon,
   ui::{
      Action,
      Choice,
      MessageAction,
      add_message_action,
      insert_composer,
      toast,
   },
};

#[derive(Clone, Copy, sunbird_sdk::Tag)]
enum Hook {
   Message,
}

fn mention(id: u64) -> String {
   format!("<@{id}> ")
}

thread_local! {
   static HELD: RefCell<Option<Action>> = const { RefCell::new(None) };
}

struct QuickMention;

#[sunbird_sdk::plugin(
   tags: Hook,
   grants: [],
   description: "Adds Quick Mention to the message menu",
   version: "1.0.0",
   author: "kemo, Zergiv2",
)]
impl Plugin for QuickMention {
   async fn init() -> Result<(), String> {
      let action = add_message_action(Hook::Message.into(), &MessageAction {
         row:         Choice {
            label:  "Quick Mention".to_owned(),
            icon:   Some(Icon::Mana("At".to_owned())),
            danger: false,
         },
         priority:    0,
         conditional: true,
         children:    Vec::new(),
      })
      .map_err(|err| format!("no message menu: {}", err.name()))?;
      HELD.set(Some(action));
      Ok(())
   }

   fn action_visible(_tag: Hook, message: &Message) -> bool {
      message.author().and_then(|author| author.id()).is_some()
   }

   async fn message_action(_tag: Hook, _child: Option<u32>, message: &Message) {
      let Some(id) = message.author().and_then(|author| author.id()) else {
         toast("No user");
         return;
      };
      if let Err(err) = insert_composer(&mention(id)) {
         toast(&format!("Could not mention: {}", err.name()));
      }
   }
}
