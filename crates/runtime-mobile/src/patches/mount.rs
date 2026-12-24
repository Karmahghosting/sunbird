//! `phoenix.ui.mount`: raw plugin-built subtrees under any Phoenix node.

use std::sync::atomic::Ordering;

use phoenix_ui_mobile::{
   Op,
   Props,
   ViewKind,
};

use crate::{
   js::mount::mount_closed,
   patches::{
      ACTIVE,
      Before,
      Draft,
      Handler,
      Patches,
      Place,
      Slot,
      SlotKind,
      patches,
      worker::{
         Job,
         queue,
      },
   },
};

/// Placement of a raw JS-mounted subtree inside its parent.
#[derive(Clone, Copy)]
pub enum MountBefore {
   Start,
   End,
   Node(i32),
}

/// A raw node specification for `phoenix.ui.mount`.
pub struct MountNode {
   pub kind:       ViewKind,
   pub props:      Props,
   pub kids:       Vec<Self>,
   pub on_press:   Option<u32>,
   pub on_dismiss: Option<u32>,
}

/// Mounts a raw JS-constructed Phoenix subtree onto `parent` (or the root view
/// when `parent` is `None`).
pub fn mount(id: u32, parent: Option<i32>, before: MountBefore, node: MountNode) {
   ACTIVE.store(true, Ordering::Release);
   queue(Job::Mount {
      id,
      parent,
      before,
      node,
   });
}

/// Unmounts a raw JS-constructed subtree mounted with [`mount`].
pub fn unmount(id: u32) {
   queue(Job::Unmount(id));
}

impl Patches {
   pub fn open_mount(
      &mut self,
      id: u32,
      parent: Option<i32>,
      before: MountBefore,
      node: MountNode,
   ) -> Vec<Op> {
      let Some(parent) = parent.or_else(|| self.mirror.root()) else {
         log::warn!("mount {id}: parent/root not available");
         return Vec::new();
      };
      if !self.mirror.has_kids(parent) && !self.mirror.exists(parent) {
         log::warn!("mount {id}: parent {parent} not found in mirror");
         return Vec::new();
      }
      let draft = to_draft(id, node);
      let before = match before {
         MountBefore::Start => Before::Start,
         MountBefore::End => Before::End,
         MountBefore::Node(sib) => Before::Node(sib),
      };
      let mut out = Vec::new();
      let mut all = Vec::new();
      let root = self.emit(draft, None, &mut out, &mut all);
      self.remember_mount(id, &out, root);
      self.slots.push(Slot {
         kind: SlotKind::Mounted(id),
         anchor: parent,
         parent,
         before,
         place: Place::Screen,
         roots: vec![root],
         all,
      });
      out.push(Op::Children {
         id:  parent,
         ids: self.merged(parent),
      });
      out
   }

   fn close_mount(&mut self, id: u32) -> Vec<Op> {
      let Some(at) = self
         .slots
         .iter()
         .position(|slot| slot.kind == SlotKind::Mounted(id))
      else {
         return Vec::new();
      };
      let slot = self.slots.remove(at);
      self.mounted.remove(&id);
      self.forget_ids(&slot.all);
      let mut out = Vec::new();
      if self.mirror.has_kids(slot.parent) {
         out.push(Op::Children {
            id:  slot.parent,
            ids: self.merged(slot.parent),
         });
      }
      out.push(Op::Delete { ids: slot.all });
      out
   }
}

/// Redraws mounted subtree `id` as `node`, in place where the kinds match.
pub fn redraw(id: u32, node: MountNode) {
   queue(Job::Remount { id, node });
}

/// The ops for [`redraw`], on the worker.
pub fn redrawn(id: u32, node: MountNode) -> Vec<Op> {
   patches().replace_mount(id, to_draft(id, node))
}

/// Discord's own bottom sheet (scrim, handle, rounded top, swipe to dismiss),
/// from the captured templates, holding `content` where its rows go.
pub fn sheet(content: MountNode, on_dismiss: Option<u32>) -> MountNode {
   fn from(node: &phoenix_ui_mobile::Node) -> MountNode {
      MountNode {
         kind:       node.kind.clone(),
         props:      node.props.clone(),
         kids:       node.kids.iter().map(from).collect(),
         on_press:   None,
         on_dismiss: None,
      }
   }
   let mut shell = from(&phoenix_ui_mobile::templates().sheet);
   shell.on_dismiss = on_dismiss;
   let mut inner = &mut shell;
   while !inner.kids.is_empty() {
      inner = &mut inner.kids[0];
   }
   inner.kids = vec![content];
   shell
}

pub fn to_draft(mount: u32, node: MountNode) -> Draft {
   let press = (node.on_press.is_some() || node.on_dismiss.is_some()).then_some(Handler::Mounted {
      mount,
      press: node.on_press,
      dismiss: node.on_dismiss,
   });
   Draft {
      kind: node.kind,
      props: node.props,
      kids: node
         .kids
         .into_iter()
         .map(|kid| to_draft(mount, kid))
         .collect(),
      press,
      src: None,
   }
}

pub fn close(id: u32) -> Vec<Op> {
   let ops = patches().close_mount(id);
   if let Some(engine) = phoenix_runtime::engine() {
      mount_closed(&engine, id);
   }
   ops
}

#[cfg(test)]
mod tests {
   use phoenix_ui_mobile::{
      Op,
      Prop,
      ViewKind,
   };
   use phoenix_wire::Value;

   use super::*;

   fn text(said: &str) -> MountNode {
      MountNode {
         kind:       ViewKind::Text,
         props:      vec![(Prop::TEXT, Value::Str(said.to_owned()))],
         kids:       Vec::new(),
         on_press:   None,
         on_dismiss: None,
      }
   }

   fn column(kids: Vec<MountNode>) -> MountNode {
      MountNode {
         kind: ViewKind::View,
         props: Vec::new(),
         kids,
         on_press: None,
         on_dismiss: None,
      }
   }

   #[test]
   fn a_redraw_keeps_views_of_the_same_kind() {
      let mut state = Patches {
         next_id: 0x5000_0000,
         ..Patches::default()
      };
      let _ = state.mirror.apply(
         &[Op::Root { id: 1 }, Op::Create {
            id:    1,
            kind:  ViewKind::View,
            props: Vec::new(),
         }],
         false,
      );
      let opened = state.open_mount(
         9,
         None,
         MountBefore::End,
         column(vec![text("a"), text("b")]),
      );
      assert!(
         opened
            .iter()
            .any(|op| matches!(op, Op::Children { id: 1, .. }))
      );

      let redrawn = state.replace_mount(9, to_draft(9, column(vec![text("a"), text("c")])));
      assert!(
         !redrawn.iter().any(|op| matches!(op, Op::Create { .. })),
         "same kinds keep their nodes"
      );
      assert!(redrawn.iter().any(|op| {
         matches!(op, Op::Update { props, .. }
            if props.contains(&(Prop::TEXT, Value::Str("c".to_owned()))))
      }));

      let shrunk = state.replace_mount(9, to_draft(9, column(vec![text("a")])));
      assert!(shrunk.iter().any(|op| matches!(op, Op::Delete { .. })));

      let closed = state.close_mount(9);
      assert!(closed.iter().any(|op| matches!(op, Op::Delete { .. })));
      assert!(
         state.replace_mount(9, to_draft(9, text("x"))).is_empty(),
         "a closed mount redraws nothing"
      );
   }

   #[test]
   fn sheets_wrap_content_in_discords_template() {
      let shell = sheet(text("hi"), Some(3));
      assert_eq!(shell.kind, ViewKind::Sheet);
      assert_eq!(shell.on_dismiss, Some(3));
      let mut inner = &shell;
      while let Some(kid) = inner.kids.first() {
         inner = kid;
      }
      assert_eq!(inner.kind, ViewKind::Text);
   }
}
