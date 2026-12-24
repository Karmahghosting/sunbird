//! What draws the server list's entries.

use std::collections::HashMap;

use phoenix_hook::arm64::Insn;

use crate::{
   Found,
   index::{
      Func,
      Index,
      Isa,
      Native,
      Op,
      Reg,
      Step,
      Value,
      flow::{
         self,
         Val,
      },
   },
   locate::{
      abi::{
         Abi,
         Arg::{
            Ptr,
            Scalar,
         },
      },
      framed_steps,
      image::reads_before_writing,
      rows,
      selectable,
      stack_arg,
      stack_arity,
      x86_frame,
   },
   one,
};

/// Home's element id, the server list's first entry.
pub const HOME: &[u8] = b"rail-home";
/// A server folder's element id.
pub const FOLDER: &[u8] = b"rail-folder";
/// The list's element id, which the server list's render names it with.
pub const LIST: &[u8] = b"rail-list";
/// The list state's source, whose `RefCell` borrow panics `remeasure` names.
const LIST_SOURCE: &str = "virtual_list/state.rs";
/// The places that draw an entry, all in the server list's own code with its
/// `Rail`: the list's closure and two others that look an entry up first,
/// which macOS builds fold into one. Build 101557 draws through five closures,
/// one per kind of entry.
const ENTRY_CALLERS: std::ops::RangeInclusive<usize> = 2..=5;
/// `Placement::Right`, where the list has its entries' tooltips open.
const RIGHT: u64 = 3;
/// What a hashbrown table's control bytes span past its bucket mask: one, and
/// a group, 16 bytes with SSE2 on x86-64 and 8 on arm64.
const fn ctrl_tail(isa: Isa) -> isize {
   if matches!(isa, Isa::Aarch64) { 9 } else { 17 }
}
/// How far into the entry drawer it reads the entry's kind.
const KIND_REACH: usize = 64;
/// How many steps past loading a tile's index the entry drawer finds the tile.
const TILE_REACH: usize = 16;
/// The most entry kinds the drawer's jump table is read for.
const KINDS: u32 = 64;

/// The server list's `ListState`, and the method that forgets the heights it
/// measured for its entries.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct List {
   /// `fn(out: &mut Div, &Rail, window, cx) -> out`, the server list's render.
   pub render:    usize,
   /// Where `Rail` keeps its `ListState`, a pointer to the box of an
   /// `Rc<RefCell<_>>`.
   pub field:     isize,
   /// Where that box keeps the `RefCell`'s borrow count.
   pub borrow:    isize,
   /// `ListState::remeasure(&self)`, which lays every entry out anew.
   pub remeasure: usize,
}

/// Where `Rail` keeps its entries, its tiles and its open folders, which the
/// entry drawer and the folder drawer it calls read.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct Folders {
   /// The entries' pointer, their count 8 bytes on.
   pub entries:    isize,
   pub entry_size: usize,
   /// The `u32` an entry opens with for a tile, a lone server or a folder.
   pub tile_kind:  u32,
   /// Where a tile's entry keeps the tile's index.
   pub tile_index: isize,
   /// The tiles' pointer, their count 8 bytes on.
   pub tiles:      isize,
   pub tile_size:  usize,
   /// Where a tile keeps its folder's servers, a `Vec` whose capacity reads
   /// `usize::MAX` in a lone server's tile and whose count sits 16 bytes on.
   pub servers:    isize,
   /// Where a tile keeps its folder's id.
   pub folder_id:  isize,
   /// The `HashSet<u64>` of open folders' ids.
   pub open:       isize,
   /// `fn(&HashSet<u64>, &u64) -> bool`, which the folder drawer asks.
   pub contains:   usize,
}

/// `fn(out: &mut AnyElement, &Rail, index: usize, u32, bool, window, cx) ->
/// out`, which draws the server list's entry `index`: Home first, then the
/// notifications, the servers and the folders.
///
/// It is the one function that loads both Home's and a folder's element ids,
/// with `ENTRY_CALLERS` callers.
pub fn item(ix: &Index<'_>) -> Found<usize> {
   let home = loader(ix, HOME)?;
   let folder = loader(ix, FOLDER)?;
   // Build 2383 draws folders in a callee of the entry's own.
   let outlined = || {
      ix.func(folder)
         .is_ok_and(|folder| folder.callers().iter().all(|caller| caller.start == home))
   };
   if home != folder && !outlined() {
      return Err(format!(
         "Home is drawn by {home:#x} and folders by {folder:#x}"
      ));
   }
   let callers = ix.func(home)?.callers().len();
   if !ENTRY_CALLERS.contains(&callers) {
      return Err(format!(
         "the server list entries have {callers} callers, not {ENTRY_CALLERS:?}"
      ));
   }
   crate::locate::entry_hookable(ix, home)?;
   Ok(home)
}

/// `fn(out: &mut Stateful<Div>, div, name, .., placement: u8, ..) -> out`,
/// which gives an entry the tooltip with its name.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct Tooltip {
   pub entry:     usize,
   /// Which argument `placement` is, past the return slot.
   pub placement: usize,
}

/// What gives the server list's entries their tooltips.
///
/// A server's takes its name as a `&str`, which is two arguments, the others'
/// a `&SharedString`. The entry drawer calls each with `RIGHT`, as its other
/// callers do.
pub fn tooltips(ix: &Index<'_>) -> Found<Vec<Tooltip>> {
   let item = ix.func(item(ix)?)?;
   let mut found = Vec::new();
   for placement in [3, 4] {
      for entry in placed_right(ix, &item, placement) {
         let callers = ix.func(entry)?.callers();
         if callers
            .iter()
            .all(|caller| placed_right(ix, caller, placement).contains(&entry))
         {
            crate::locate::entry_hookable(ix, entry)?;
            found.push(Tooltip { entry, placement });
         }
      }
   }
   if found.is_empty() {
      return Err("nothing gives the server list's entries tooltips".to_owned());
   }
   Ok(found)
}

/// What `func` calls with `RIGHT` as the argument `placement`, counted past
/// the return slot.
fn placed_right(ix: &Index<'_>, func: &Func<'_>, placement: usize) -> Vec<usize> {
   let register = ix.isa.slot_arg(placement);
   let mut stored = false;
   let mut found = Vec::new();
   flow::walk(ix.isa, &framed_steps(func), |_, step, regs| {
      match step.op {
         Op::Store {
            value,
            base,
            offset,
            size: 1,
         } if base == ix.isa.sp() && register.is_none() => {
            // A callee finds its stack arguments past its return address.
            if stack_arg(ix, offset + 8) == Some(placement + 1) {
               stored = flow::imm_of(value, regs) == Some(RIGHT);
            }
         },
         Op::Call(target) => {
            if register.map_or(stored, |arg| regs[usize::from(arg)] == Val::Imm(RIGHT)) {
               found.push(target);
            }
            stored = false;
         },
         _ => {},
      }
   });
   found.sort_unstable();
   found.dedup();
   found
}

/// The server list's render, the field its `ListState` sits in and the
/// method that forgets the heights it measured.
///
/// The render calls a few of the list's methods with the field's address.
/// Each opens with the `RefCell`'s borrow check. Among the functions in
/// `LIST_SOURCE`, `remeasure` is the one that borrows the state mutably and
/// fills a table's control bytes with `0xFF`, emptying the heights it keeps.
pub fn list(ix: &Index<'_>) -> Found<List> {
   let render = loader(ix, LIST)?;
   ix.func(render)?
      .callers()
      .one("the server list render's caller")?;
   let this = ix.isa.slot_arg(0).ok_or("no register for self")?;
   let first = ix.isa.arg(0).ok_or("no register for the first argument")?;
   // `first = &self.field`, then a call with it.
   let mut field_arg = None;
   let mut methods = Vec::new();
   flow::follow(
      ix.isa,
      &ix.func(render)?.flat_steps(),
      this,
      |step, holds| {
         match step.op {
            Op::Offset { reg, base, offset } if reg == first && holds(base) => {
               field_arg = Some(offset);
            },
            Op::Call(called) => {
               let target = through_thunk(ix, called);
               if let Some(field) = field_arg.take()
                  && let Some((borrow, ..)) = borrows(ix, target)
               {
                  methods.push((field, borrow, target));
               }
            },
            _ if flow::calls(step) || step.writes & 1 << first != 0 => field_arg = None,
            _ => {},
         }
      },
   );
   let mut fields = methods.iter().map(|m| (m.0, m.1)).collect::<Vec<_>>();
   fields.sort_unstable();
   fields.dedup();
   let (field, borrow) = one("the server list's list field", &fields)?;
   let found = ix
      .source(LIST_SOURCE)
      .iter()
      .filter(|func| {
         borrows(ix, func.start).is_some_and(|(offset, mutable, state)| {
            mutable && offset == borrow && clears(ix, &func.steps(), state)
         })
      })
      .map(|func| func.start)
      .collect::<Vec<usize>>();
   let remeasure = one("the server list's remeasure", &found)?;
   crate::locate::entry_hookable(ix, render)?;
   Ok(List {
      render,
      field,
      borrow,
      remeasure,
   })
}

/// [`Folders`], from the entry drawer and the folder drawer, the one function
/// loading [`FOLDER`], which only the entry drawer calls.
///
/// The folder drawer takes `Rail` and a copy of the tile, checks the tile for
/// a lone server, and asks `contains(&rail.open, &tile.folder_id)` through a
/// stack slot. The entry drawer bounds the index by the entries' count, reads
/// the entry's kind and copies the entry to its frame; the case drawing a tile
/// reloads the tile's index from that copy, multiplies it by the tile's size
/// and reads the tiles' pointer and count.
pub fn folders(ix: &Index<'_>) -> Found<Folders> {
   let item = item(ix)?;
   let folder = loader(ix, FOLDER)?;
   if folder == item {
      return Err(format!(
         "folders are drawn in the entry drawer {item:#x} itself"
      ));
   }
   let drawn = drawn_folder(ix, folder)?;
   let entries = entry_layout(ix, item)?;
   let tile_size = isize::try_from(entries.tile_size).map_err(|err| err.to_string())?;
   if drawn.extent > tile_size || drawn.folder_id + 8 > tile_size || drawn.servers + 24 > tile_size
   {
      return Err(format!(
         "the folder drawer reads tiles up to +{:#x}, past their {tile_size:#x} bytes",
         drawn.extent
      ));
   }
   Ok(Folders {
      entries:    entries.entries,
      entry_size: entries.entry_size,
      tile_kind:  entries.tile_kind,
      tile_index: entries.tile_index,
      tiles:      entries.tiles,
      tile_size:  entries.tile_size,
      servers:    drawn.servers,
      folder_id:  drawn.folder_id,
      open:       drawn.open,
      contains:   drawn.contains,
   })
}

/// The folder drawer's one call to its open transition.
///
/// `fn(out, id, open: bool, cx, ..) -> out` writes the two progress values
/// the folder is drawn at to `out` and `out + 4`, the state the drawer checks
/// they settled in to `out + 8`, and `open` to `out + 9`.
pub fn folder_transition(ix: &Index<'_>) -> Found<usize> {
   drawer_hook(ix, "open transition", |target, site| {
      writes_transition(ix, target).then_some(site)
   })
}

/// Only x86 can redirect a single call. On arm64 hook the callee itself
/// after checking that the drawer is its sole caller.
fn drawer_hook<T: std::marker::Copy>(
   ix: &Index<'_>,
   name: &str,
   identify: impl Fn(usize, usize) -> Option<T>,
) -> Found<T> {
   let folder = loader(ix, FOLDER)?;
   let sites = ix
      .func(folder)?
      .flat_steps()
      .iter()
      .filter_map(|step| {
         match step.op {
            Op::Call(target) if ix.isa == Isa::Aarch64 => {
               (ix.call_sites(target).len() == 1).then(|| identify(target, target))?
            },
            Op::Call(target) => identify(target, step.at),
            _ => None,
         }
      })
      .collect::<Vec<_>>();
   one(&format!("the folder drawer's {name}"), &sites)
}

/// The folder drawer passes the sliding flag, height and progress separately
/// or as three references captured by a closure.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub enum FolderArea {
   Wrapper(usize),
   Closure(usize),
}

/// The drawer sizes the server area to height times progress while sliding
/// and leaves a gap even with no servers once settled.
pub fn folder_area(ix: &Index<'_>) -> Found<FolderArea> {
   drawer_hook(ix, "server area", |target, site| {
      let found = ix.func(target).ok()?;
      if found.callers().len() != 1 {
         return None;
      }
      let steps = found.flat_steps();
      let arg = ix.isa.slot_arg(1)?;
      let (area, args): (_, &'static [_]) = match (
         captures_area(ix, &steps, arg),
         sizes_area(&steps, arg, ix.isa.slot_arg(2)?),
      ) {
         (true, false) => (FolderArea::Closure(site), &[Ptr, Ptr]),
         (false, true) => (FolderArea::Wrapper(site), &[Ptr, Scalar, Ptr, Ptr]),
         _ => return None,
      };
      // A new capture passed separately would otherwise be lost in the detour.
      let forwarded = args.len() + usize::from(ix.isa != Isa::Aarch64);
      if stack_arity(ix, &found).is_some_and(|n| n > forwarded)
         || (args.len()..8)
            .filter_map(|i| ix.isa.slot_arg(i))
            .any(|reg| reads_before_writing(ix.isa, Some(ix.image), &steps, reg))
      {
         return None;
      }
      Abi::sret(args).check(ix, "folder area", target).ok()?;
      super::entry_hookable(ix, target).ok()?;
      Some(area)
   })
}

/// The closure branches on `*args[0]`, then reads one float through each
/// of `args[1]` and `args[2]` on the sliding path.
fn captures_area(ix: &Index<'_>, steps: &[Step], arg: Reg) -> bool {
   let branch = until_written(steps, arg).array_windows().enumerate().find_map(
      |(at, [load, test, branch])| {
         let (reg, base, 0) = rows::load(load)? else { return None };
         let Op::Branch(skip) = branch.op else { return None };
         let flag = matches!(test.op,
            Op::CmpMem { base, offset: 0, size: 1, value: 0 }
            | Op::Load { base, offset: 0, size: 1, .. } if base == reg
         );
         (base == arg && flag).then_some((at + 3, skip))
      },
   );
   let Some((start, skip)) = branch else { return false };
   let path = &steps[start..];
   let Some(end) = path.iter().position(|step| step.at == skip) else { return false };
   let path = &path[..end];
   let pair = until_written(path, arg).iter().enumerate().find_map(|(at, step)| {
      if let Op::LoadPair { regs, base, offset: 8, size: 8 } = step.op
         && base == arg
      {
         return Some((regs, at + 1));
      }
      let (a, first, 8) = rows::load(step)? else { return None };
      let (b, second, 16) = rows::load(path.get(at + 1)?)? else { return None };
      (first == arg && second == arg).then_some(([a, b], at + 2))
   });
   let Some(([height, progress], at)) = pair else { return false };
   let reads = |reg: Reg| {
      path[at..].iter().take_while(|step| {
         step.writes & (1 << reg) == 0
            && (!flow::calls(step) || ix.isa.caller_saved() & (1 << reg) == 0)
      }).any(|step| match step.op {
         Op::VecLoad { base, offset: 0, size: 4, .. } => base == reg,
         _ if matches!(step.native, Native::X86(iced_x86::Mnemonic::Movss)) => {
            selectable::accesses(ix, step).iter()
               .any(|a| !a.write && a.offset == 0 && a.size == 4 && a.base == reg)
         },
         _ => false,
      })
   };
   height != progress && reads(height) && reads(progress)
}

/// The wrapper keeps the sliding byte and height pointer for its sole call.
fn sizes_area(steps: &[Step], sliding: Reg, height: Reg) -> bool {
   let stores = |arg: Reg, width: u8| {
      steps.iter().any(|step| {
         matches!(step.op, Op::Store {
            value: Value::Reg(reg),
            size,
            ..
         } if reg == arg && size == width)
      })
   };
   steps.iter().filter(|step| flow::calls(step)).count() == 1
      && stores(sliding, 1)
      && (stores(height, 8)
         || steps.iter().any(|step| {
            matches!(step.op, Op::StorePair { values, size: 8, .. } if values.contains(&height))
         }))
}

/// Whether `func` writes a transition's four fields through `out`.
fn writes_transition(ix: &Index<'_>, func: usize) -> bool {
   let Ok(steps) = ix.func(func).map(|func| func.flat_steps()) else {
      return false;
   };
   let held = holding(ix.isa, &steps, ix.isa.sret());
   if ix.isa == Isa::Aarch64 {
      let mut fields = [false; 3];
      for (step, mask) in steps.iter().zip(held) {
         match step.op {
            Op::VecStorePair {
               base,
               offset: 0,
               size: 4,
               ..
            } if mask & (1 << base) != 0 => {
               fields[0] = true;
            },
            Op::Store {
               base,
               offset: at @ (8 | 9),
               size: 1,
               ..
            } if mask & (1 << base) != 0 => {
               fields[if at == 8 { 1 } else { 2 }] = true;
            },
            _ => {},
         }
      }
      return fields == [true; 3];
   }
   let written = steps
      .iter()
      .zip(&held)
      .filter(|(step, _)| matches!(step.native, Native::X86(_)))
      .flat_map(|(step, &mask)| {
         selectable::accesses(ix, step)
            .into_iter()
            .filter(move |access| access.write && mask & 1 << access.base != 0)
            .map(|access| (access.offset, access.size))
      })
      .collect::<Vec<_>>();
   [(0, 4), (4, 4), (8, 1), (9, 1)]
      .iter()
      .all(|field| written.contains(field))
}

/// What the folder drawer reads of its tile and `Rail`.
struct Drawn {
   servers:   isize,
   folder_id: isize,
   open:      isize,
   contains:  usize,
   /// Where the reads through the tile end.
   extent:    isize,
}

#[expect(
   clippy::too_many_lines,
   reason = "one pass follows the tile's loads, their frame slots and the open check together"
)]
fn drawn_folder(ix: &Index<'_>, folder: usize) -> Found<Drawn> {
   let isa = ix.isa;
   let (Some(rail), Some(tile), Some(set), Some(key)) =
      (isa.slot_arg(0), isa.slot_arg(2), isa.arg(0), isa.arg(1))
   else {
      return Err("no registers for the folder drawer's arguments".to_owned());
   };
   let steps = ix.func(folder)?.flat_steps();
   let rails = holding(isa, &steps, rail);
   let tiles = holding(isa, &steps, tile);
   // Registers loaded from the tile, by the field, and the frame slots they
   // were stored to, by base and offset as the frame's base stays put.
   let mut loaded = HashMap::<Reg, isize>::new();
   let mut slots = HashMap::<(Reg, isize), isize>::new();
   let (mut set_from, mut key_from) = (None, None);
   let (mut asked, mut niches, mut reads) = (Vec::new(), Vec::new(), Vec::new());
   for (at, step) in steps.iter().enumerate() {
      let through = |mask: &[u32], base: Reg| mask[at] & 1 << base != 0;
      for (base, offset, size) in memory(ix, step) {
         if through(&tiles, base) {
            reads.push((offset, size));
         }
      }
      // The lone-server branch precedes the open check. Drop glue after it
      // also tests the niche of a different optional vector on the tile.
      match step.op {
         Op::Cmp {
            reg,
            value: u64::MAX,
         } if asked.is_empty() => niches.extend(loaded.get(&reg)),
         Op::CmpMem {
            base,
            offset,
            size: 8,
            value: u64::MAX,
         } if asked.is_empty() && through(&tiles, base) => niches.push(offset),
         Op::Store {
            value: Value::Reg(value),
            base,
            offset,
            size: 8,
         } => {
            if let Some(&field) = loaded.get(&value) {
               slots.insert((base, offset), field);
            }
         },
         Op::Call(target) => {
            if let (Some(open), Some(slot)) = (set_from, key_from)
               && let Some(&id) = slots.get(&slot)
            {
               asked.push((open, id, through_thunk(ix, target)));
            }
         },
         _ => {},
      }
      loaded.retain(|&reg, _| step.writes & 1 << reg == 0);
      if flow::calls(step) {
         loaded.retain(|&reg, _| isa.caller_saved() & 1 << reg == 0);
         (set_from, key_from) = (None, None);
      }
      if step.writes & 1 << set != 0 {
         set_from = None;
      }
      if step.writes & 1 << key != 0 {
         key_from = None;
      }
      match step.op {
         Op::Load {
            reg,
            base,
            offset,
            size: 8,
         } if through(&tiles, base) => {
            loaded.insert(reg, offset);
         },
         Op::Offset { reg, base, offset } if reg == set && through(&rails, base) => {
            set_from = Some(offset);
         },
         Op::Offset { reg, base, offset } if reg == key => key_from = Some((base, offset)),
         _ => {},
      }
   }
   asked.sort_unstable();
   asked.dedup();
   let (open, folder_id, contains) = one("the folder drawer's open folder check", &asked)?;
   niches.sort_unstable();
   niches.dedup();
   let servers = one("the folder drawer's lone server check", &niches)?;
   let read = |offset: isize| {
      reads
         .iter()
         .any(|&(at, size)| at <= offset && at.checked_add_unsigned(size) >= Some(offset + 8))
   };
   if !read(servers + 8) || !read(servers + 16) {
      return Err(format!(
         "the folder drawer never reads servers at tile+{:#x} and +{:#x}",
         servers + 8,
         servers + 16
      ));
   }
   let extent = reads
      .iter()
      .filter_map(|&(at, size)| at.checked_add_unsigned(size))
      .max()
      .unwrap_or(0);
   Ok(Drawn {
      servers,
      folder_id,
      open,
      contains,
      extent,
   })
}

/// What the entry drawer reads of `Rail`'s entries and tiles.
struct Layout {
   entries:    isize,
   entry_size: usize,
   tile_kind:  u32,
   tile_index: isize,
   tiles:      isize,
   tile_size:  usize,
}

/// The entry's kind as the drawer opens: the step loading it, the register
/// it went to and the one its load went through, and the entries' field.
struct Head {
   kind_at: usize,
   kind:    Reg,
   base:    Reg,
   entries: isize,
}

/// The entry's copy in the drawer's frame, each word at its own distance
/// from the kind's slot.
struct Copy {
   frame:     Reg,
   kind_slot: isize,
   size:      usize,
}

fn entry_layout(ix: &Index<'_>, item: usize) -> Found<Layout> {
   let rail = ix
      .isa
      .slot_arg(0)
      .ok_or("no register for the entry drawer's Rail")?;
   let steps = ix.func(item)?.flat_steps();
   let rails = holding(ix.isa, &steps, rail);
   let head = entry_head(ix, &steps, &rails)?;
   let copy = entry_copy(&steps, &head)?;
   let (tile_index, tiles, tile_size, load_at) = tile_case(ix, &steps, &rails, &head, &copy)?;
   let tile_size = usize::try_from(tile_size).map_err(|err| err.to_string())?;
   let tile_kind = tile_kind(ix, &steps, head.kind_at, head.kind, load_at)?;
   Ok(Layout {
      entries: head.entries,
      entry_size: copy.size,
      tile_kind,
      tile_index,
      tiles,
      tile_size,
   })
}

/// `kind = [entries + index * size]`, checked against `u32::MAX`, the `None`
/// of an `Option` the entry's kind makes room for, after the index is checked
/// against the entries' count.
fn entry_head(ix: &Index<'_>, steps: &[Step], rails: &[u32]) -> Found<Head> {
   let through = |at: usize, base: Reg| rails[at] & 1 << base != 0;
   let kind_at = (0..steps.len().min(KIND_REACH))
      .find(|&at| {
         let (Op::Load {
            reg,
            offset: 0,
            size: 4,
            ..
         }
         | Op::LoadIndexed {
            reg,
            offset: 0,
            size: 4,
            ..
         }) = steps[at].op
         else {
            return false;
         };
         matches!(steps.get(at + 1).map(|step| step.op),
            Some(Op::Cmp { reg: cmp, value }) if cmp == reg
               && (value == u64::MAX || value == u64::from(u32::MAX)))
      })
      .ok_or("the entry drawer never checks an entry's kind")?;
   let (Op::Load {
      reg: kind, base, ..
   }
   | Op::LoadIndexed {
      reg: kind, base, ..
   }) = steps[kind_at].op
   else {
      return Err("the entry's kind is no load".to_owned());
   };
   let entries = steps[..kind_at]
      .iter()
      .enumerate()
      .rev()
      .find_map(|(at, step)| {
         match step.op {
            Op::Load {
               reg,
               base: from,
               offset,
               size: 8,
            } if reg == base && through(at, from) => Some(offset),
            _ => None,
         }
      })
      .ok_or("the entries' pointer is never loaded from Rail")?;
   let bounded = steps[..kind_at].iter().enumerate().any(|(at, step)| {
      memory(ix, step)
         .iter()
         .any(|&(from, offset, _)| offset == entries + 8 && through(at, from))
   });
   if !bounded {
      return Err(format!(
         "the entry index is never checked against Rail+{:#x}",
         entries + 8
      ));
   }
   Ok(Head {
      kind_at,
      kind,
      base,
      entries,
   })
}

fn entry_copy(steps: &[Step], head: &Head) -> Found<Copy> {
   let copy_end = steps[head.kind_at..]
      .iter()
      .position(flow::calls)
      .map_or(steps.len(), |end| head.kind_at + end);
   // The frame's base stays put through the body, unlike what a walk past
   // an early return tells of it.
   let (frame, kind_slot) = steps[head.kind_at..copy_end]
      .iter()
      .find_map(|step| {
         match step.op {
            Op::Store {
               value: Value::Reg(reg),
               base,
               offset,
               size: 4,
            } if reg == head.kind => Some((base, offset)),
            _ => None,
         }
      })
      .ok_or("the entry's kind is never kept in the frame")?;
   let mut size = 4;
   for at in head.kind_at + 2..copy_end {
      let Op::Load {
         reg,
         base: from,
         offset,
         size: read,
      } = steps[at].op
      else {
         continue;
      };
      if from != head.base || offset <= 0 {
         continue;
      }
      let kept = steps[at + 1..copy_end].iter().any(|step| {
         step.op
            == Op::Store {
               value:  Value::Reg(reg),
               base:   frame,
               offset: kind_slot + offset,
               size:   read,
            }
      });
      if !kept {
         return Err(format!(
            "the entry's word +{offset:#x} is not copied beside its kind at {:#x}",
            steps[at].at
         ));
      }
      size = size.max(offset + isize::from(read));
   }
   let size = usize::try_from(size)
      .ok()
      .filter(|size| size.is_power_of_two() && *size >= 8)
      .ok_or_else(|| format!("the entries' copy spans {size:#x} bytes"))?;
   Ok(Copy {
      frame,
      kind_slot,
      size,
   })
}

/// The case drawing a tile: the tile's index reloaded from the copy,
/// multiplied by the tiles' size, and the tiles' pointer and count read from
/// `Rail`. Returns the index's place in the entry, the tiles' field, their
/// size and the reload's step.
fn tile_case(
   ix: &Index<'_>,
   steps: &[Step],
   rails: &[u32],
   head: &Head,
   copy: &Copy,
) -> Found<(isize, isize, u64, usize)> {
   let through = |at: usize, base: Reg| rails[at] & 1 << base != 0;
   let end_of_copy = copy.kind_slot + copy.size.cast_signed();
   let mut cases = Vec::new();
   for (at, step) in steps.iter().enumerate() {
      let Op::Load {
         base: from,
         offset: slot,
         size: 8,
         reg: index,
      } = step.op
      else {
         continue;
      };
      if from != copy.frame || slot <= copy.kind_slot || slot + 8 > end_of_copy {
         continue;
      }
      let end = steps[at + 1..]
         .iter()
         .take(TILE_REACH)
         .position(flow::calls)
         .map_or_else(
            || (at + 1 + TILE_REACH).min(steps.len()),
            |end| at + 1 + end,
         );
      let stride = steps[at + 1..end]
         .iter()
         .find_map(|step| {
            match step.op {
               Op::Imm { value, .. } if value >= 16 && value % 8 == 0 => Some(value),
               _ => imul_imm(ix, step),
            }
         })
         .or_else(|| scaled_index(ix, index, &steps[at + 1..end]));
      let fields = (at + 1..end)
         .flat_map(|read| {
            memory(ix, &steps[read])
               .into_iter()
               .filter(move |&(from, _, size)| size == 8 && through(read, from))
               .map(|(_, offset, _)| offset)
         })
         .collect::<Vec<isize>>();
      let mut pairs = fields
         .iter()
         .copied()
         .filter(|&offset| offset != head.entries && fields.contains(&(offset + 8)))
         .collect::<Vec<isize>>();
      pairs.sort_unstable();
      pairs.dedup();
      if let (Some(stride), &[tiles]) = (stride, &pairs[..]) {
         cases.push((slot - copy.kind_slot, tiles, stride, at));
      }
   }
   cases.sort_unstable();
   cases.dedup_by_key(|case| (case.0, case.1, case.2));
   one("the entry drawer's tile case", &cases)
}

/// The entry kind whose jump table case runs into the tile's index load at
/// `steps[load_at]`. x86 tables hold `i32`s from the table's own address;
/// arm64 ones `u8`s or `u16`s, in instructions from an `adr` beside the load.
fn tile_kind(
   ix: &Index<'_>,
   steps: &[Step],
   kind_at: usize,
   kind: Reg,
   load_at: usize,
) -> Found<u32> {
   // The jump table can follow calls that clone the drawer's context.
   // It must precede the tile-index reload in the selected case.
   let mut table = None;
   let mut holds = 1_u32 << kind;
   flow::walk(
      ix.isa,
      &steps[..load_at],
      |at, step, regs| {
         if at <= kind_at || table.is_some() {
            return;
         }
         if let Op::LoadIndexed {
            base,
            index,
            scale,
            size,
            offset: 0,
            ..
         } = step.op
            && holds & 1 << index != 0
            && scale == size
            && let Val::Addr(start) = regs[usize::from(base)]
         {
            table = Some((at, start, base, index, size));
         }
         let copied = match step.op {
            Op::Move { dst, src } if holds & 1 << src != 0 => Some(dst),
            _ => None,
         };
         holds &= !step.writes;
         holds |= copied.map_or(0, |dst| 1 << dst);
      },
   );
   let (at, start, base, index, size) = table.ok_or("the entry's kind picks no jump table")?;
   let target: Box<dyn Fn(u32) -> Option<usize>> = match (ix.isa, size) {
      (Isa::Aarch64, 1 | 2) => {
         let branch = steps[at.saturating_sub(4)..(at + 4).min(steps.len())]
            .iter()
            .filter_map(|step| {
               match step.op {
                  Op::Addr { reg, target } if reg != base && reg != index => Some(target),
                  _ => None,
               }
            })
            .next_back()
            .ok_or("the arm64 jump table has no branch base")?;
         let width = usize::from(size);
         Box::new(move |kind| {
            let entry = ix.image.read(start + width * kind as usize, width)?;
            let entry = if width == 1 {
               usize::from(entry[0])
            } else {
               usize::from(u16::from_le_bytes([entry[0], entry[1]]))
            };
            Some(branch + entry * 4)
         })
      },
      (Isa::X86_64 { .. }, 4) => {
         Box::new(move |kind| {
            let entry = ix.image.read(start + 4 * kind as usize, 4)?;
            let entry = i32::from_le_bytes(entry.try_into().ok()?);
            start.checked_add_signed(entry as isize)
         })
      },
      _ => {
         return Err(format!(
            "the jump table at {:#x} reads {size} bytes",
            steps[at].at
         ));
      },
   };
   // The case's block, from the last jump before the load.
   let open = steps[..load_at]
      .iter()
      .rposition(|step| {
         matches!(step.op, Op::Jump(_) | Op::Branch(_) | Op::Ret) || flow::jumps_away(step)
      })
      .map_or(load_at, |end| end + 1);
   let block = steps[open].at..=steps[load_at].at;
   let kinds = (0..KINDS)
      .filter(|&kind| target(kind).is_some_and(|target| block.contains(&target)))
      .collect::<Vec<u32>>();
   one("the tile's entry kind", &kinds)
}

/// What carries a value through [`holding`]: the registers holding a copy,
/// and the frame slots it was spilled to, by base and offset since the
/// frame's base stays put.
#[derive(Clone)]
struct Held {
   copies: u32,
   spills: Vec<(Reg, isize)>,
}

impl Held {
   fn meet(&mut self, other: &Self) {
      self.copies &= other.copies;
      self.spills.retain(|spill| other.spills.contains(spill));
   }
}

/// Each step's registers holding what `entry` held on entry, as
/// [`flow::follow`] tells, but along forward branches: a branch target starts
/// from what every branch to it agrees on, and a block only a jump table
/// reaches starts from the table's own. A spill through the stack pointer
/// outlives the `push`es and `pop`s x86 bodies pair to load small constants.
pub(super) fn holding(isa: Isa, steps: &[Step], entry: Reg) -> Vec<u32> {
   let sp = isa.sp();
   let mut held = Held {
      copies: 1 << entry,
      spills: Vec::new(),
   };
   let mut incoming = HashMap::<usize, Held>::new();
   let mut dispatch = None::<Held>;
   let mut ended = false;
   let mut masks = Vec::with_capacity(steps.len());
   for (at, step) in steps.iter().enumerate() {
      match (incoming.remove(&step.at), ended) {
         (Some(joined), true) => held = joined,
         (Some(joined), false) => held.meet(&joined),
         (None, true) => {
            if let Some(table) = &dispatch {
               held = table.clone();
            }
         },
         (None, false) => {},
      }
      ended = false;
      masks.push(held.copies);
      let holds = |reg: Reg| held.copies & 1 << reg != 0;
      let (spill, alias) = match step.op {
         Op::Store {
            value: Value::Reg(value),
            base,
            offset,
            size: 8,
         } if holds(value) => (Some((base, offset)), None),
         Op::StorePair {
            values: [first, second],
            base,
            offset,
            size: 8,
         } if holds(first) || holds(second) => {
            (
               Some((base, if holds(first) { offset } else { offset + 8 })),
               None,
            )
         },
         Op::Move { dst, src } if holds(src) => (None, Some(dst)),
         Op::Load {
            reg,
            base,
            offset,
            size: 8,
         } if held.spills.contains(&(base, offset)) => (None, Some(reg)),
         _ => (None, None),
      };
      held.copies &= !step.writes;
      if flow::calls(step) && !flow::probes_stack(isa, steps, at) {
         held.copies &= !isa.caller_saved();
      }
      held
         .spills
         .retain(|&(base, _)| base == sp || step.writes & 1 << base == 0);
      held.spills.extend(spill);
      if let Some(dst) = alias {
         held.copies |= 1 << dst;
      }
      let mut record = |target: usize| {
         incoming
            .entry(target)
            .and_modify(|joined| joined.meet(&held))
            .or_insert_with(|| held.clone());
      };
      match step.op {
         Op::Branch(target) => record(target),
         Op::Jump(target) => {
            record(target);
            ended = true;
         },
         Op::Ret => ended = true,
         _ if flow::jumps_away(step) => {
            dispatch = Some(held.clone());
            ended = true;
         },
         _ => {},
      }
   }
   masks
}

/// The memory a step reads or writes, `(base, offset, size)`: every operand
/// on x86, where arithmetic takes memory too, and the [`Op`]'s on arm64.
fn memory(ix: &Index<'_>, step: &Step) -> Vec<(Reg, isize, usize)> {
   if matches!(step.native, Native::X86(_)) {
      return selectable::accesses(ix, step)
         .into_iter()
         .map(|access| (access.base, access.offset, access.size))
         .collect();
   }
   match step.op {
      Op::Load {
         base, offset, size, ..
      }
      | Op::Store {
         base, offset, size, ..
      }
      | Op::CmpMem {
         base, offset, size, ..
      }
      | Op::TestMem {
         base, offset, size, ..
      } => vec![(base, offset, usize::from(size))],
      Op::LoadPair {
         base, offset, size, ..
      }
      | Op::StorePair {
         base, offset, size, ..
      } => {
         vec![
            (base, offset, usize::from(size)),
            (base, offset + isize::from(size), usize::from(size)),
         ]
      },
      _ => Vec::new(),
   }
}

/// LLVM also multiplies by an odd stride in words with a LEA and a shift.
fn scaled_index(ix: &Index<'_>, index: Reg, steps: &[Step]) -> Option<u64> {
   use iced_x86::Mnemonic;
   let [lea, shift, ..] = steps else { return None };
   if !matches!(lea.native, Native::X86(Mnemonic::Lea))
      || !matches!(shift.native, Native::X86(Mnemonic::Shl))
   {
      return None;
   }
   let lea = rows::decode(ix, lea)?;
   let shift = rows::decode(ix, shift)?;
   let base = lea.memory_base();
   if !base.is_gpr64()
      || base.number() != usize::from(index)
      || lea.memory_index() != base
      || lea.memory_displacement64() != 0
      || shift.op0_register() != lea.op0_register()
      || !lea.op0_register().is_gpr64()
   {
      return None;
   }
   let shift = u32::try_from(shift.try_immediate(1).ok()?).ok()?;
   let stride = u64::from(1 + lea.memory_index_scale()).checked_shl(shift)?;
   (stride >= 16 && stride.is_multiple_of(8)).then_some(stride)
}

/// The immediate an x86 `imul r, r/m, imm` multiplies by.
fn imul_imm(ix: &Index<'_>, step: &Step) -> Option<u64> {
   if !matches!(step.native, Native::X86(iced_x86::Mnemonic::Imul)) {
      return None;
   }
   rows::decode(ix, step)?.try_immediate(2).ok()
}

/// Where a method of a `ListState` keeps its `RefCell`'s borrow count,
/// whether it borrows mutably, and the register holding the state: `s =
/// [self]`, then `[s+b]` checked against 0 and set to -1, or loaded and
/// checked against `isize::MAX`. Both checks read through `s`, so they stop at
/// its first write or call.
fn borrows(ix: &Index<'_>, func: usize) -> Option<(isize, bool, Reg)> {
   let first = ix.isa.arg(0)?;
   let head = ix.func(func).ok()?.head(24);
   let at = head.iter().position(
      |step| matches!(step.op, Op::Load { base, offset: 0, size: 8, .. } if base == first),
   )?;
   let Op::Load { reg: state, .. } = head[at].op else {
      return None;
   };
   let rest = until_written(&head[at + 1..head.len().min(at + 6)], state);
   if let Op::CmpMem {
      base,
      offset,
      size: 8,
      value: 0,
   } = rest.first()?.op
      && base == state
      && rest.iter().any(|step| {
         step.op
            == Op::Store {
               value: Value::Imm(u64::MAX),
               base: state,
               offset,
               size: 8,
            }
      })
   {
      return Some((offset, true, state));
   }
   // arm64 may load the `isize::MAX` it compares with before the count.
   let count_at = rest
      .iter()
      .position(|step| matches!(step.op, Op::Load { base, size: 8, .. } if base == state))?;
   let Op::Load {
      reg: count, offset, ..
   } = rest[count_at].op
   else {
      return None;
   };
   if compared_to_max(ix, rest, count_at, count) {
      Some((offset, false, state))
   } else if taken_if_zero(&rest[count_at + 1..], count, state, offset) {
      Some((offset, true, state))
   } else {
      None
   }
}

/// Whether arm64 code takes the borrow count `[state + offset]` it loaded into
/// `count`: `cbnz count` away, then -1 stored back through a register.
fn taken_if_zero(steps: &[Step], count: Reg, state: Reg, offset: isize) -> bool {
   let Some((first, rest)) = steps.split_first() else {
      return false;
   };
   matches!(first.native, Native::Arm64(Insn::Cbz { rt, nonzero: true, .. }) if rt == count)
      && rest.windows(2).any(|pair| {
         matches!(pair[0].op, Op::Imm { reg, value: u64::MAX }
            if pair[1].op == Op::Store { value: Value::Reg(reg), base: state, offset, size: 8 })
      })
}

/// Whether `count`, loaded at `steps[count_at]`, is compared with
/// `isize::MAX` set in another register, before either changes.
fn compared_to_max(ix: &Index<'_>, steps: &[Step], count_at: usize, count: Reg) -> bool {
   let after = until_written(&steps[count_at + 1..], count);
   after.iter().enumerate().any(|(at, cmp)| {
      let before = &steps[..count_at + 1 + at];
      before.iter().enumerate().any(|(set, step)| {
         matches!(step.op, Op::Imm { reg: max, value } if value == isize::MAX as u64
            && before[set + 1..].iter().all(|step| step.writes & 1 << max == 0)
            && compares(ix, cmp, count, max))
      })
   })
}

/// Whether `step` is a `cmp` of registers `a` and `b`, either way round.
fn compares(ix: &Index<'_>, step: &Step, a: Reg, b: Reg) -> bool {
   use iced_x86::{
      Decoder,
      DecoderOptions,
      Mnemonic,
      Register,
   };
   let operands = match step.native {
      Native::Arm64(Insn::CmpReg { rn, rm, wide: true }) => (Some(rn), Some(rm)),
      Native::X86(Mnemonic::Cmp) => {
         let Some(code) = ix.image.read(step.at, usize::from(step.len)) else {
            return false;
         };
         let insn = Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
         let gpr = |register: Register| {
            let full = register.full_register();
            Some(full)
               .filter(|full| full.is_gpr64())
               .and_then(|full| Reg::try_from(full.number()).ok())
         };
         (gpr(insn.op0_register()), gpr(insn.op1_register()))
      },
      _ => return false,
   };
   operands == (Some(a), Some(b)) || operands == (Some(b), Some(a))
}

/// Whether `steps` empty a hashbrown table kept in the state, as
/// `RawTable::clear` does: `memset(ctrl, 0xFF, bucket_mask + ctrl_tail)` with
/// `ctrl = [s + c]` and `bucket_mask = [s + c + 8]`, `s` the borrowed state.
/// `s` holds the state from the borrow to the call, with no call before it, and
/// each argument keeps its value until the call.
fn clears(ix: &Index<'_>, steps: &[Step], state: Reg) -> bool {
   let (Some(first), Some(table), Some(fill), Some(len)) =
      (ix.isa.arg(0), ix.isa.arg(0), ix.isa.arg(1), ix.isa.arg(2))
   else {
      return false;
   };
   let Some(borrow) = steps.iter().position(|step| {
      matches!(step.op, Op::Load { reg, base, offset: 0, size: 8 } if reg == state && base == first)
   }) else {
      return false;
   };
   let kept = |from: usize, to: usize, reg: Reg| {
      steps[from + 1..to]
         .iter()
         .all(|step| step.writes & 1 << reg == 0)
   };
   steps.iter().enumerate().skip(borrow + 1).any(|(at, step)| {
      if !matches!(step.op, Op::Imm { reg, value: 0xFF } if reg == fill) {
         return false;
      }
      let Some(call) = steps[at + 1..steps.len().min(at + 5)]
         .iter()
         .position(flow::calls)
         .map(|after| at + 1 + after)
      else {
         return false;
      };
      if steps[borrow + 1..call].iter().any(flow::calls) || !kept(borrow, call, state) {
         return false;
      }
      let from = at.saturating_sub(8).max(borrow + 1);
      let find = |want: &dyn Fn(Op) -> bool| (from..call).rev().find(|&i| want(steps[i].op));
      let Some(ctrl_at) = find(
         &|op| matches!(op, Op::Load { reg, base, size: 8, .. } if reg == table && base == state),
      ) else {
         return false;
      };
      let Op::Load { offset: ctrl, .. } = steps[ctrl_at].op else {
         return false;
      };
      let Some(len_at) = find(
         &|op| matches!(op, Op::Offset { reg, offset, .. } if reg == len && offset == ctrl_tail(ix.isa)),
      ) else {
         return false;
      };
      let Op::Offset { base: mask, .. } = steps[len_at].op else {
         return false;
      };
      let Some(mask_at) = (from..len_at).rev().find(|&i| {
         steps[i].op
            == Op::Load {
               reg:    mask,
               base:   state,
               offset: ctrl + 8,
               size:   8,
            }
      }) else {
         return false;
      };
      kept(ctrl_at, call, table)
         && kept(len_at, call, len)
         && kept(at, call, fill)
         && kept(mask_at, len_at, mask)
   })
}

/// Where the `jmp [slot]` thunk at `target` leads, or `target` itself.
fn through_thunk(ix: &Index<'_>, target: usize) -> usize {
   let Ok(func) = ix.func(target) else {
      return target;
   };
   // macOS thunks open `push rbp; mov rbp, rsp; pop rbp` before the jump.
   let head = func.head(4);
   let jump = match x86_frame(ix, &head) {
      0 => head.first(),
      frame => {
         head
            .get(frame + 1)
            .filter(|_| ix.image.read(head[frame].at, 1) == Some(&[0x5D][..]))
      },
   };
   match jump.map(|step| step.op) {
      Some(Op::Jump(tail)) if !(func.start..func.end).contains(&tail) => tail,
      _ => target,
   }
}

/// `steps` up to the first call or write to `reg`.
fn until_written(steps: &[Step], reg: Reg) -> &[Step] {
   let end = steps
      .iter()
      .position(|step| flow::calls(step) || step.writes & 1 << reg != 0)
      .unwrap_or(steps.len());
   &steps[..end]
}

/// Every function loading `key` by its first byte.
pub(crate) fn loaders(ix: &Index<'_>, key: &[u8]) -> Found<Vec<usize>> {
   let name = String::from_utf8_lossy(key);
   let mut funcs = ix
      .text(key)
      .into_iter()
      .flat_map(|at| ix.loads_of(at..at + 1))
      .map(|(site, _)| {
         ix.function(site)
            .map(|func| func.start)
            .ok_or_else(|| format!("the {name} load at {site:#x} is in no function"))
      })
      .collect::<Found<Vec<_>>>()?;
   funcs.sort_unstable();
   funcs.dedup();
   Ok(funcs)
}

/// The one function loading `key`. Ids sit back to back without a NUL, so
/// this counts loads of the id's first byte, as `counts` does.
pub(crate) fn loader(ix: &Index<'_>, key: &[u8]) -> Found<usize> {
   let name = String::from_utf8_lossy(key);
   let funcs = loaders(ix, key)?;
   one(&format!("{name} loader"), &funcs)
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::index::{op, test_image::{BASE, image}};
   use phoenix_hook::image::Format;

   fn check<T>(code: Vec<u8>, read: impl FnOnce(&Index<'_>, &[Step]) -> T) -> T {
      let isa = Isa::X86_64 { win64: true };
      let end = BASE + code.len();
      let image = image(Format::Pe, code);
      read(&Index::new(&image, isa), &op::decode(&image, isa, BASE, end))
   }

   #[test]
   fn tile_stride_requires_the_index_on_both_sides_of_the_lea() {
      let stride = |sib| {
         // lea rcx, [rax + 8*rax]; shl rcx, 3
         let code = vec![0x48, 0x8D, 0x0C, sib, 0x48, 0xC1, 0xE1, 3];
         check(code, |ix, steps| scaled_index(ix, 0, steps))
      };
      assert_eq!(stride(0xC0), Some(72));
      assert_eq!(stride(0xC1), None);
   }

   #[test]
   fn folder_area_must_read_both_borrowed_floats() {
      let matches = |progress| {
         let code = vec![
            0x49, 0x8B, 0x00, // mov rax, [r8]
            0x80, 0x38, 0x00, // cmp byte ptr [rax], 0
            0x74, 0x10, // je done
            0x49, 0x8B, 0x78, 8, // mov rdi, [r8 + 8]
            0x49, 0x8B, 0x58, progress, // mov rbx, [r8 + progress]
            0xF3, 0x0F, 0x10, 0x37, // movss xmm6, [rdi]
            0xF3, 0x0F, 0x10, 0x3B, // movss xmm7, [rbx]
            0xC3, // done: ret
         ];
         check(code, |ix, steps| captures_area(ix, steps, 8))
      };
      assert!(matches(16));
      assert!(!matches(24));
   }
}
