//! What populates, measures, and renders the private-channel (DM) sidebar list.

use std::collections::{
   HashMap,
   HashSet,
};

use crate::{
   Found,
   index::{
      Func,
      Index,
      Op,
   },
   locate::{
      abi::{
         Abi,
         Arg,
      },
      entry_hookable,
      rail::loaders,
   },
   one,
};

/// Symbols and offsets driving the DM list in the Home sidebar.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct DmList {
   pub render_dm_list:      usize,
   pub render_item:         usize,
   pub sync_list:           usize,
   pub private_channel_ids: usize,
   /// Where `sync_list`'s third `private_channel_ids` call returns to. That
   /// call copies the ids out for Discord to load, so it must get the real
   /// ones.
   pub prefetch_return:     usize,
   /// `None` where the list's builder has the row heights inlined, so rows
   /// keep Discord's heights.
   pub row_height:          Option<usize>,
   pub top_nav_len:         isize,
   pub top_has_req:         isize,
}

/// Locates [`DmList`] for the desktop client.
pub fn dm_list(ix: &Index<'_>) -> Found<DmList> {
   let render_item = intersect_one(ix, b"dm-item", b"dm-top-item", "dm render_item")?;
   let sync_list = intersect_one(ix, b"dm-empty", b"dm-spacer", "dm sync_list")?;
   let (sync_fn, render_fn) = (ix.func(sync_list)?, ix.func(render_item)?);
   check_callers("dm render_item", render_item, &render_fn, 1..=2)?;
   check_callers("dm sync_list", sync_list, &sync_fn, 1..=2)?;

   let sync_callees: HashSet<usize> = sync_fn.calls().into_iter().collect();
   let render_callees: HashSet<usize> = render_fn.calls().into_iter().collect();
   let dm_render_candidates: Vec<usize> = loaders(ix, b"dm-list")?
      .into_iter()
      .filter(|&addr| {
         ix.func(addr).is_ok_and(|f| {
            f.size() > 128
               && f
                  .calls()
                  .into_iter()
                  .any(|c| sync_callees.contains(&c) && render_callees.contains(&c))
         })
      })
      .collect();
   let render_dm_list = one("dm render_dm_list", &dm_render_candidates)?;
   check_callers(
      "dm render_dm_list",
      render_dm_list,
      &ix.func(render_dm_list)?,
      1..=2,
   )?;

   let private_channel_ids = find_private_channel_ids(ix, &sync_fn, &render_fn)?;
   let sync_calls: Vec<usize> = sync_fn
      .calls_at()
      .into_iter()
      .filter_map(|(site, callee)| (callee == private_channel_ids).then_some(site))
      .collect();
   let [_, _, prefetch_call] = sync_calls[..] else {
      return Err(format!(
         "dm sync_list calls private_channel_ids {} times, expected 3",
         sync_calls.len()
      ));
   };
   let prefetch_return =
      return_of(&sync_fn, prefetch_call).ok_or("dm sync_list prefetch call not decoded")?;

   let (top_height, top_nav_len, top_has_req) = find_top_height(ix, &render_fn)?;
   let row_height = find_row_height(ix, top_height, render_item, (top_nav_len, top_has_req))?;
   for addr in [render_dm_list, render_item, sync_list, private_channel_ids]
      .into_iter()
      .chain(row_height)
   {
      entry_hookable(ix, addr)?;
   }

   Abi::sret(&[Arg::Ptr, Arg::Ptr, Arg::Ptr, Arg::Ptr]).check(
      ix,
      "dm render_dm_list",
      render_dm_list,
   )?;
   Abi::sret(&[
      Arg::Ptr,
      Arg::Ptr,
      Arg::Scalar,
      Arg::Ptr,
      Arg::Ptr,
      Arg::Ptr,
   ])
   .check(ix, "dm render_item", render_item)?;
   Abi::plain(&[Arg::Ptr, Arg::Ptr, Arg::Scalar, Arg::Ptr, Arg::Ptr]).check(
      ix,
      "dm sync_list",
      sync_list,
   )?;
   Abi::plain(&[Arg::Ptr, Arg::Ptr]).check(ix, "dm private_channel_ids", private_channel_ids)?;
   if let Some(row_height) = row_height {
      Abi::plain(&[Arg::Scalar, Arg::Ptr, Arg::Scalar]).check(ix, "dm row_height", row_height)?;
   }

   Ok(DmList {
      render_dm_list,
      render_item,
      sync_list,
      private_channel_ids,
      prefetch_return,
      row_height,
      top_nav_len,
      top_has_req,
   })
}

/// Where the DM navigation keybinds' `private_channel_ids` call returns to.
pub fn keybind_return(ix: &Index<'_>, private_channel_ids: usize) -> Found<usize> {
   // 0.1.0.2498 has it in `nav/mod.rs`.
   let mut returns: Vec<usize> = ["keybind_nav.rs", "discord-desktop/src/nav/mod.rs"]
      .into_iter()
      .flat_map(|file| ix.source(file))
      .flat_map(|func| {
         func
            .calls_at()
            .into_iter()
            .filter(|&(_, callee)| callee == private_channel_ids)
            .filter_map(|(site, _)| return_of(&func, site))
            .collect::<Vec<_>>()
      })
      .collect();
   returns.sort_unstable();
   returns.dedup();
   one("dm keybind private_channel_ids call", &returns)
}

fn return_of(func: &Func<'_>, site: usize) -> Option<usize> {
   func
      .steps()
      .iter()
      .find(|step| step.at == site && matches!(step.op, Op::Call(_)))
      .map(|step| step.at + usize::from(step.len))
}

fn check_callers(
   what: &str,
   addr: usize,
   func: &Func<'_>,
   expected: std::ops::RangeInclusive<usize>,
) -> Found<()> {
   let callers = func.callers().len();
   if !expected.contains(&callers) {
      return Err(format!(
         "{what} {addr:#x} has {callers} callers, expected {expected:?}"
      ));
   }
   Ok(())
}

fn intersect_one(ix: &Index<'_>, first: &[u8], second: &[u8], what: &str) -> Found<usize> {
   let (a, b) = (loaders(ix, first)?, loaders(ix, second)?);
   let both: Vec<usize> = a.into_iter().filter(|addr| b.contains(addr)).collect();
   one(what, &both)
}

fn find_private_channel_ids(
   ix: &Index<'_>,
   sync_fn: &Func<'_>,
   render_fn: &Func<'_>,
) -> Found<usize> {
   let mut sync_counts = HashMap::<usize, usize>::new();
   for callee in sync_fn.calls() {
      *sync_counts.entry(callee).or_default() += 1;
   }
   let mut render_scope = HashSet::new();
   for callee in render_fn.calls() {
      render_scope.insert(callee);
      if let Ok(sub) = ix.func(callee)
         && sub.size() <= 512
      {
         render_scope.extend(sub.calls());
      }
   }
   let mut found: Vec<usize> = sync_counts
      .into_iter()
      .filter(|&(callee, count)| {
         count >= 3
            && render_scope.contains(&callee)
            && ix
               .func(callee)
               .is_ok_and(|f| f.size() <= 512 && f.callers().len() <= 16 && reads_self(ix, &f))
      })
      .map(|(callee, _)| callee)
      .collect();
   found.sort_unstable();
   one("dm private_channel_ids", &found)
}

/// Whether `func` reads a field of its first argument before calling
/// anything. The getter reads the store's ids, while on Linux and macOS a drop
/// wrapper `sync_list` also calls three times only hands the pointer on.
fn reads_self(ix: &Index<'_>, func: &Func<'_>) -> bool {
   let Some(this) = ix.isa.arg(0) else {
      return false;
   };
   for step in func.head(16) {
      match step.op {
         Op::Load { base, .. } if base == this => return true,
         Op::Call(_) | Op::Jump(_) | Op::Branch(_) | Op::Ret => return false,
         _ if this < 32 && step.writes & (1_u32 << this) != 0 => return false,
         _ => {},
      }
   }
   false
}

/// `fn(index, top_items) -> f32`, the height of a row above the DMs, which
/// `render_item` calls for those rows. Its head reads where `TopItems` keeps
/// its counts.
fn find_top_height(ix: &Index<'_>, render_fn: &Func<'_>) -> Found<(usize, isize, isize)> {
   let arg1 = ix.isa.arg(1).ok_or("no arg1 register for top_items")?;
   let mut found: Vec<(usize, isize, isize)> = render_fn
      .calls()
      .into_iter()
      .filter_map(|callee| {
         let func = ix.func(callee).ok().filter(|func| func.size() <= 256)?;
         top_items_offsets(&func, arg1).map(|(nav_len, has_req)| (callee, nav_len, has_req))
      })
      .collect();
   found.sort_unstable();
   found.dedup();
   one("dm top_height", &found)
}

/// The DM list's `fn(index, top_items, len) -> f32` row height: the small
/// caller of `top_height` other than `render_item`, reading the same counts.
/// `None` where only list builders call `top_height` besides `render_item`,
/// with the row height inlined (Linux, macOS x86-64 and every 2.0.100825).
fn find_row_height(
   ix: &Index<'_>,
   top_height: usize,
   render_item: usize,
   counts: (isize, isize),
) -> Found<Option<usize>> {
   let arg1 = ix.isa.arg(1).ok_or("no arg1 register for top_items")?;
   let small: Vec<usize> = ix
      .func(top_height)?
      .callers()
      .into_iter()
      .filter(|func| func.start != render_item && func.size() <= 256)
      .map(|func| {
         if top_items_offsets(&func, arg1) == Some(counts) {
            Ok(func.start)
         } else {
            Err(format!(
               "dm row_height {:#x} does not read top_items",
               func.start
            ))
         }
      })
      .collect::<Found<_>>()?;
   match small[..] {
      [] => Ok(None),
      [row_height] => Ok(Some(row_height)),
      _ => Err(format!("dm row_height matched {} times", small.len())),
   }
}

fn top_items_offsets(func: &Func<'_>, arg1: u8) -> Option<(isize, isize)> {
   let (mut tracked, mut off8, mut off1) = (Some(arg1), None, None);
   for step in func.head(20) {
      match step.op {
         Op::Branch(_) | Op::Call(_) | Op::Jump(_) | Op::Ret => break,
         Op::Load {
            base,
            offset,
            size: size @ (1 | 8),
            reg,
         } if Some(base) == tracked && offset >= 0 => {
            if size == 8 {
               off8 = off8.or(Some(offset));
            } else {
               off1 = off1.or(Some(offset));
            }
            if Some(reg) == tracked {
               tracked = None;
            }
         },
         Op::Move { dst, src } => {
            if Some(src) == tracked {
               tracked = Some(dst);
            } else if Some(dst) == tracked {
               tracked = None;
            }
         },
         _ if tracked.is_some_and(|r| r < 32 && step.writes & (1_u32 << r) != 0) => tracked = None,
         _ => {},
      }
   }
   match (off8, off1) {
      (Some(nav), Some(req)) if req == nav + 8 => Some((nav, req)),
      _ => None,
   }
}
