//! Home DM list categorization and collapsible headers via GPUI sidebar hooks.

use std::{
   collections::{
      HashMap,
      HashSet,
   },
   sync::{
      Mutex,
      PoisonError,
      atomic::{
         AtomicBool,
         Ordering,
      },
   },
};

use phoenix_hook::image::Image;
use phoenix_runtime::{
   DmListLayoutSpec,
   DmSectionOrder,
   DmSectionSpec,
   UiRefusal,
};

mod desktop_hooks;

const SENTINEL_BASE: u64 = 0xFFFE_0000_0000_0000;
const SENTINEL_DM_HEADER: u64 = 0xFFFF_0000_0000_0001;
const SENTINEL_COLLAPSED_EMPTY: u64 = 0xFFFF_0000_0000_0002;
const CATEGORY_HEADER_HEIGHT: f32 = 28.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VirtualRow {
   Category {
      section: DmSectionSpec,
      count:   usize,
   },
   DmHeader {
      collapsible: bool,
      collapsed:   bool,
   },
   CollapsedEmpty,
   Channel {
      id:         u64,
      section_id: Option<String>,
   },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BuiltList {
   pub ids:  Vec<u64>,
   pub rows: Vec<VirtualRow>,
}

struct State {
   owner:    Option<u64>,
   layout:   Option<DmListLayoutSpec>,
   revision: u64,
}

static STATE: Mutex<State> = Mutex::new(State {
   owner:    None,
   layout:   None,
   revision: 0,
});
static HOOKED: AtomicBool = AtomicBool::new(false);
static DIRTY: AtomicBool = AtomicBool::new(false);

fn state_lock() -> std::sync::MutexGuard<'static, State> {
   STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn category_sentinel(section_id: &str) -> u64 {
   let mut hash = 0xCBF2_9CE4_8422_2325_u64;
   for &byte in section_id.as_bytes() {
      hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01B3);
   }
   SENTINEL_BASE | (hash & 0x0000_FFFF_FFFF_FFFF).max(1)
}

/// Builds the rewritten virtual ID list and row kinds for a Home DM sidebar.
pub fn build_virtual_rows(raw_ids: &[u64], layout: &DmListLayoutSpec) -> BuiltList {
   if layout.sections.is_empty() {
      if layout.dm_section_collapsible && layout.dm_section_collapsed && !raw_ids.is_empty() {
         return BuiltList {
            ids:  vec![SENTINEL_COLLAPSED_EMPTY],
            rows: vec![VirtualRow::CollapsedEmpty],
         };
      }
      return BuiltList {
         ids:  raw_ids.to_vec(),
         rows: raw_ids
            .iter()
            .copied()
            .map(|id| {
               VirtualRow::Channel {
                  id,
                  section_id: None,
               }
            })
            .collect(),
      };
   }

   let raw_pos: HashMap<u64, usize> = raw_ids.iter().enumerate().map(|(i, &id)| (id, i)).collect();
   let (mut seen_pinned, mut used_sentinels) = (HashSet::new(), HashSet::new());
   let cap = raw_ids.len() + layout.sections.len() + 1;
   let (mut ids, mut rows) = (Vec::with_capacity(cap), Vec::with_capacity(cap));

   for section in &layout.sections {
      let mut channels: Vec<u64> = section
         .channels
         .iter()
         .copied()
         .filter(|id| raw_pos.contains_key(id) && seen_pinned.insert(*id))
         .collect();
      if section.order == DmSectionOrder::Recent {
         channels.sort_unstable_by_key(|id| raw_pos[id]);
      }
      let mut sentinel = category_sentinel(&section.id);
      while !used_sentinels.insert(sentinel) {
         sentinel = SENTINEL_BASE | ((sentinel + 1) & 0x0000_FFFF_FFFF_FFFF).max(1);
      }
      ids.push(sentinel);
      rows.push(VirtualRow::Category {
         section: section.clone(),
         count:   channels.len(),
      });
      if !section.collapsed {
         for id in channels {
            ids.push(id);
            rows.push(VirtualRow::Channel {
               id,
               section_id: Some(section.id.clone()),
            });
         }
      }
   }

   ids.push(SENTINEL_DM_HEADER);
   rows.push(VirtualRow::DmHeader {
      collapsible: layout.dm_section_collapsible,
      collapsed:   layout.dm_section_collapsed,
   });
   if !(layout.dm_section_collapsible && layout.dm_section_collapsed) {
      for &id in raw_ids {
         if !seen_pinned.contains(&id) {
            ids.push(id);
            rows.push(VirtualRow::Channel {
               id,
               section_id: None,
            });
         }
      }
   }

   BuiltList { ids, rows }
}

/// Keeps `open` even in a collapsed section: without it Discord jumps to an
/// end of the list.
fn keybind_ids(raw_ids: &[u64], layout: &DmListLayoutSpec, open: Option<u64>) -> Vec<u64> {
   let channels = |layout: &DmListLayoutSpec| {
      build_virtual_rows(raw_ids, layout)
         .rows
         .into_iter()
         .filter_map(|row| {
            match row {
               VirtualRow::Channel { id, .. } => Some(id),
               _ => None,
            }
         })
         .collect::<Vec<_>>()
   };
   let shown: HashSet<u64> = channels(layout).into_iter().collect();
   let mut expanded = layout.clone();
   expanded.dm_section_collapsed = false;
   for section in &mut expanded.sections {
      section.collapsed = false;
   }
   let mut ids = channels(&expanded);
   ids.retain(|id| shown.contains(id) || open == Some(*id));
   ids
}

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   desktop_hooks::install(image, ix);
}

pub fn set_layout(id: u64, layout: DmListLayoutSpec) -> Result<(), UiRefusal> {
   if !HOOKED.load(Ordering::Acquire) {
      return Err(UiRefusal::NotFoundInThisBuild);
   }
   desktop_hooks::prune_sections(&layout);
   let mut state = state_lock();
   state.owner = Some(id);
   state.layout = Some(layout);
   state.revision = state.revision.wrapping_add(1);
   drop(state);
   invalidate_dms();
   Ok(())
}

pub fn update_layout(id: u64, layout: DmListLayoutSpec) {
   let mut state = state_lock();
   if state.owner != Some(id) {
      return;
   }
   desktop_hooks::prune_sections(&layout);
   state.layout = Some(layout);
   state.revision = state.revision.wrapping_add(1);
   drop(state);
   invalidate_dms();
}

pub fn remove_layout(id: u64) {
   let mut state = state_lock();
   if state.owner != Some(id) {
      return;
   }
   state.owner = None;
   state.layout = None;
   state.revision = state.revision.wrapping_add(1);
   drop(state);
   desktop_hooks::clear_drag();
   desktop_hooks::clear_sections();
   invalidate_dms();
}

pub use desktop_hooks::{
   dragging,
   step_drag,
};

fn invalidate_dms() {
   DIRTY.store(true, Ordering::Release);
   #[cfg(any(x86_desktop, target_os = "macos"))]
   crate::redraw::invalidate_or_fallback(&[crate::redraw::Target::Dms]);
   #[cfg(not(any(x86_desktop, target_os = "macos")))]
   crate::modal::force_redraw();
}

#[cfg(test)]
mod tests {
   use super::*;

   fn section(id: &str, channels: &[u64], collapsed: bool, order: DmSectionOrder) -> DmSectionSpec {
      DmSectionSpec {
         id: id.to_owned(),
         name: id.to_owned(),
         color: Some(0x0058_65F2),
         channels: channels.to_vec(),
         collapsed,
         order,
      }
   }

   fn layout(sections: Vec<DmSectionSpec>, collapsible: bool, collapsed: bool) -> DmListLayoutSpec {
      DmListLayoutSpec {
         sections,
         dm_section_collapsible: collapsible,
         dm_section_collapsed: collapsed,
      }
   }

   #[test]
   fn empty_layout_passes_through_and_handles_collapsed_dm_list() {
      let pass = build_virtual_rows(&[30, 10, 20], &layout(Vec::new(), false, false));
      assert_eq!(pass.ids, [30, 10, 20]);
      assert_eq!(pass.rows[0], VirtualRow::Channel {
         id:         30,
         section_id: None,
      });

      let collapsed = build_virtual_rows(&[30, 10], &layout(Vec::new(), true, true));
      assert_eq!(collapsed.ids, [SENTINEL_COLLAPSED_EMPTY]);
      assert_eq!(collapsed.rows, vec![VirtualRow::CollapsedEmpty]);
   }

   #[test]
   fn recent_and_custom_order_and_deduplication() {
      let raw = [100, 200, 300, 400, 500];
      let built = build_virtual_rows(
         &raw,
         &layout(
            vec![
               section(
                  "recent-cat",
                  &[400, 200, 999],
                  false,
                  DmSectionOrder::Recent,
               ),
               section(
                  "custom-cat",
                  &[500, 200, 300, 888],
                  false,
                  DmSectionOrder::Custom,
               ),
            ],
            true,
            false,
         ),
      );
      assert_eq!(built.ids, vec![
         category_sentinel("recent-cat"),
         200,
         400,
         category_sentinel("custom-cat"),
         500,
         300,
         SENTINEL_DM_HEADER,
         100,
      ]);
      assert_eq!(built.rows[1], VirtualRow::Channel {
         id:         200,
         section_id: Some("recent-cat".to_owned()),
      });
      assert_eq!(built.rows[7], VirtualRow::Channel {
         id:         100,
         section_id: None,
      });
   }

   #[test]
   fn keybinds_follow_the_list_and_skip_collapsed_sections() {
      let raw = [1, 2, 3, 4, 5];
      let sections = |collapsed| {
         vec![
            section("closed", &[2, 4], collapsed, DmSectionOrder::Recent),
            section("open", &[5, 3], false, DmSectionOrder::Custom),
         ]
      };
      let folded = layout(sections(true), true, false);
      assert_eq!(keybind_ids(&raw, &folded, Some(3)), [5, 3, 1]);
      assert_eq!(keybind_ids(&raw, &folded, Some(4)), [4, 5, 3, 1]);
      let dms_folded = layout(sections(false), true, true);
      assert_eq!(keybind_ids(&raw, &dms_folded, None), [2, 4, 5, 3]);
      assert_eq!(keybind_ids(&raw, &dms_folded, Some(1)), [2, 4, 5, 3, 1]);
      assert_eq!(
         keybind_ids(&raw, &layout(Vec::new(), true, true), Some(2)),
         [2]
      );
   }

   #[test]
   fn collapsed_category_and_collapsed_dm_section_behave_independently() {
      let raw = [1, 2, 3, 4];
      let cat_closed = build_virtual_rows(
         &raw,
         &layout(
            vec![section("friends", &[2, 4], true, DmSectionOrder::Custom)],
            true,
            false,
         ),
      );
      assert_eq!(cat_closed.ids, vec![
         category_sentinel("friends"),
         SENTINEL_DM_HEADER,
         1,
         3
      ]);
      assert!(matches!(&cat_closed.rows[0], VirtualRow::Category {
         count: 2,
         ..
      }));

      let dm_closed = build_virtual_rows(
         &raw,
         &layout(
            vec![section("vip", &[3], false, DmSectionOrder::Custom)],
            true,
            true,
         ),
      );
      assert_eq!(dm_closed.ids, vec![
         category_sentinel("vip"),
         3,
         SENTINEL_DM_HEADER
      ]);
   }
}
