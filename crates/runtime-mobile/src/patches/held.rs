//! `phoenix.ui.holdProps` and sticky `patchProps`: props that stay on a node
//! when Phoenix later updates the same props itself.
//!
//! A plain `update` lasts until Rust next sends that prop, which it does
//! whenever it redraws a row or the message box. A hold puts the plugin's
//! value back into each such update, inside the batch, so the screen never
//! shows Rust's value in between.

use std::{
   collections::HashSet,
   sync::atomic::{
      AtomicU64,
      Ordering,
   },
};

use phoenix_ui_mobile::{
   Props,
   get_prop,
   set_prop,
};

use crate::patches::{
   ACTIVE,
   Patches,
   patches,
   props::PatchTarget,
   worker::{
      Job,
      queue,
   },
};

/// Props one plugin holds on one node.
pub struct Hold {
   handle: u64,
   plugin: String,
   node:   i32,
   props:  Props,
}

/// Applies `props` to `node` now and keeps them over Phoenix's own updates
/// until [`release`] or the node is deleted. Returns the handle to release.
pub fn hold(plugin: String, node: i32, props: Props) -> u64 {
   static NEXT: AtomicU64 = AtomicU64::new(1);
   let handle = NEXT.fetch_add(1, Ordering::Relaxed);
   ACTIVE.store(true, Ordering::Release);
   patches().holds.push(Hold {
      handle,
      plugin,
      node,
      props: props.clone(),
   });
   queue(Job::UpdateNode { node, props });
   handle
}

/// Stops holding what [`hold`] returned `handle` for. The node keeps the
/// values until Phoenix sends its own.
pub fn release(handle: u64) {
   patches().holds.retain(|hold| hold.handle != handle);
}

impl Patches {
   pub(super) fn forget_holds(&mut self, plugin: &str) {
      self.holds.retain(|hold| hold.plugin != plugin);
   }

   pub(super) fn drop_held(&mut self, deleted: &[i32]) {
      if self.holds.is_empty() || deleted.is_empty() {
         return;
      }
      let deleted = deleted.iter().copied().collect::<HashSet<_>>();
      self.holds.retain(|hold| !deleted.contains(&hold.node));
   }

   /// Whether anything is held, so batches without holds skip the lookup.
   pub(super) fn holds_anything(&self) -> bool {
      !self.holds.is_empty() || self.prop_rules.iter().any(|rule| rule.sticky)
   }

   /// The held values among the props `update` sets on `id`: per-node holds,
   /// then sticky patches matching the node, the later winning. `None` when
   /// the update sets none of them.
   pub(super) fn held_over(&self, id: i32, update: &Props) -> Option<Props> {
      let mut out = Props::new();
      let mut take = |props: &Props| {
         for (key, value) in props {
            if get_prop(update, *key).is_some() {
               set_prop(&mut out, *key, Some(value.clone()));
            }
         }
      };
      if self.prop_rules.iter().any(|rule| rule.sticky)
         && let Some(aid) = self.mirror.accessibility_id(id)
      {
         for rule in &self.prop_rules {
            if rule.sticky && rule.target == PatchTarget::Node && rule.matcher.matches(aid) {
               take(&rule.props);
            }
         }
      }
      for hold in &self.holds {
         if hold.node == id {
            take(&hold.props);
         }
      }
      (!out.is_empty()).then_some(out)
   }
}

/// `update` with every held value put back in place of Rust's.
pub fn overlay(update: &mut Props, held: &Props) {
   for (key, value) in held {
      set_prop(update, *key, Some(value.clone()));
   }
}

#[cfg(test)]
mod tests {
   use phoenix_ui_mobile::Prop;
   use phoenix_wire::Value;

   use super::*;
   use crate::patches::nodes::NodeMatch;

   fn bg(color: i64) -> Props {
      vec![(Prop::named("background"), Value::I64(color))]
   }

   #[test]
   fn held_values_replace_only_what_the_update_sets() {
      let mut state = Patches::default();
      state.holds.push(Hold {
         handle: 1,
         plugin: "p".to_owned(),
         node:   7,
         props:  bg(0x1100_00FF),
      });
      let mut update = vec![
         (Prop::named("background"), Value::I64(0)),
         (Prop::named("opacity"), Value::F64(1.0)),
      ];
      let held = state.held_over(7, &update).expect("background is held");
      overlay(&mut update, &held);
      assert_eq!(
         get_prop(&update, Prop::named("background")),
         Some(&Value::I64(0x1100_00FF))
      );
      assert_eq!(
         get_prop(&update, Prop::named("opacity")),
         Some(&Value::F64(1.0))
      );
      assert!(
         state
            .held_over(7, &vec![(Prop::named("opacity"), Value::F64(0.5))])
            .is_none()
      );
      assert!(state.held_over(8, &update).is_none());
   }

   #[test]
   fn deleted_nodes_and_unloaded_plugins_drop_their_holds() {
      let mut state = Patches::default();
      for (handle, node, plugin) in [(1, 7, "a"), (2, 8, "a"), (3, 9, "b")] {
         state.holds.push(Hold {
            handle,
            plugin: plugin.to_owned(),
            node,
            props: bg(1),
         });
      }
      state.drop_held(&[7]);
      assert_eq!(state.holds.len(), 2);
      state.forget_holds("a");
      assert_eq!(state.holds.len(), 1);
      assert_eq!(state.holds[0].node, 9);
   }

   #[test]
   fn sticky_patches_hold_by_accessibility_id() {
      let mut state = Patches::default();
      state.prop_rules.push(crate::patches::PropPatch {
         id:       1,
         plugin:   "p".to_owned(),
         matcher:  NodeMatch::Exact("composer-controls-frame".to_owned()),
         target:   PatchTarget::Node,
         props:    bg(0x00FF_00FF),
         add_on:   Vec::new(),
         once:     false,
         sticky:   true,
         deadline: None,
      });
      assert!(state.holds_anything());
      assert!(
         state.held_over(3, &bg(0)).is_none(),
         "an unknown node matches nothing"
      );
      let frame = phoenix_ui_mobile::Op::Create {
         id:    3,
         kind:  phoenix_ui_mobile::ViewKind::View,
         props: vec![(
            Prop::ACCESSIBILITY_ID,
            Value::Str("composer-controls-frame".to_owned()),
         )],
      };
      let _ = state.mirror.apply(&[frame], false);
      assert_eq!(state.held_over(3, &bg(0)), Some(bg(0x00FF_00FF)));
   }
}
