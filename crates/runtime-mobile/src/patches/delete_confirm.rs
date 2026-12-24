//! Deleting messages without Discord's confirmation, for
//! `Tweak::NoDeleteConfirm`: the question its own Delete row asks opens hidden
//! and is answered.

use std::{
   collections::HashMap,
   time::{
      Duration,
      Instant,
   },
};

use phoenix_ui_mobile::{
   Op,
   Prop,
   Props,
   ViewKind,
   prop,
};
use phoenix_wire::{
   Value,
   encode_view_event,
};

use crate::{
   bridge,
   patches::{
      HIDDEN,
      Patches,
      Place,
      aids,
      nodes,
      patches,
      tweak::Holds,
      worker::{
         Job,
         press_context,
         try_queue,
      },
   },
};

/// Plugins holding the tweak.
pub static HOLDS: Holds = Holds::new();
/// Includes time spent waiting for the worker.
const WINDOW: Duration = Duration::from_secs(2);

/// A press on Delete in the menu of the message at `on`.
pub struct Pressed {
   at: Instant,
   on: Place,
}

/// Discord asking whether to delete `message`, hidden.
pub struct Question {
   at:               Instant,
   message:          String,
   node:             i32,
   pub(super) modal: i32,
}

/// Resolve grouped rows off the guest thread. Only queue a one-use plugin
/// node, so the guest checks the live dialog before sending a real press.
pub fn answer(id: i32, on: Place) -> Vec<Op> {
   let message = match on {
      Place::Message(id) => Some(id),
      _ => press_context(&on).message_id,
   };
   let matches = patches()
      .confirmations
      .get(&id)
      .is_some_and(|q| Some(&q.message) == message.as_ref());
   if matches {
      if bridge::inject(&press(id)) {
         return Vec::new();
      }
      log::warn!("patches: could not queue the Delete confirmation");
   }
   let Some(question) = patches().confirmations.remove(&id) else {
      return Vec::new();
   };
   vec![Op::Update {
      id:    question.modal,
      props: shown(true),
   }]
}

impl Question {
   pub(super) fn confirm(&self, state: &Patches, frames: &mut Vec<Vec<u8>>) {
      if self.at.elapsed() <= WINDOW
         && HOLDS.any()
         && state.delete_modal(self.node) == Some(self.modal)
         && state.delete_message(self.node) == Some(&self.message)
      {
         if let Some(yes) = state.mirror.find_down(
            self.node,
            &|aid| aid.starts_with(aids::ALERT_ACTION_PREFIX),
            8,
         ) {
            frames.push(press(yes));
            return;
         }
         log::warn!("patches: Delete confirmation has no action");
      }
      nodes::update_node(self.modal, shown(true));
   }
}

fn press(node: i32) -> Vec<u8> {
   encode_view_event(node, Prop::PRESS.key(), &Value::Obj(Vec::new()))
}

fn shown(on: bool) -> Props {
   vec![
      (HIDDEN, Value::Bool(!on)),
      (prop!("opacity"), Value::F64(if on { 1.0 } else { 0.0 })),
   ]
}

impl Patches {
   /// Notes a press on the message menu's Delete, whose question
   /// [`Self::answer_delete`] then answers.
   pub fn delete_pressed(&mut self, node: i32) {
      if self.mirror.accessibility_id(node) == Some(aids::MESSAGE_DELETE) {
         self.delete_pressed = self.seen.menu_on.clone().filter(|_| HOLDS.any()).map(|on| {
            Pressed {
               at: Instant::now(),
               on,
            }
         });
      }
   }

   fn delete_message(&self, node: i32) -> Option<&str> {
      aids::snowflake(
         self.mirror.accessibility_id(node)?,
         aids::DELETE_QUESTION_PREFIX,
      )
   }

   fn delete_modal(&self, node: i32) -> Option<i32> {
      std::iter::successors(Some(node), |&id| self.mirror.parent(id))
         .take(40)
         .find(|&id| self.mirror.kind(id) == Some(&ViewKind::Modal))
   }

   fn question(&mut self, named: &[i32]) -> Option<(Question, Place)> {
      self.delete_pressed.as_ref()?;
      let (node, message) = named
         .iter()
         .find_map(|&id| Some((id, self.delete_message(id)?.to_owned())))?;
      let pressed = self.delete_pressed.take()?;
      if pressed.at.elapsed() > WINDOW || !HOLDS.any() {
         return None;
      }
      Some((
         Question {
            at: pressed.at,
            message,
            node,
            modal: self.delete_modal(node)?,
         },
         pressed.on,
      ))
   }

   pub fn answer_delete(
      &mut self,
      named: &[i32],
      patch_ops: &mut HashMap<i32, (Props, Vec<String>)>,
   ) {
      if let Some((question, on)) = self.question(named) {
         let id = self.next_id;
         self.next_id += 1;
         if try_queue(Job::ConfirmDelete(id, on)) {
            patch_ops
               .entry(question.modal)
               .or_default()
               .0
               .extend(shown(false));
            self.confirmations.insert(id, question);
         }
      }
   }
}
