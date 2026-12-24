//! The chat bar's button row, where `phoenix.ui.addComposerButton` draws.

use crate::{
   Found,
   index::{
      Index,
      Isa,
      LITERAL_REACH,
      Op,
      Step,
      Value,
      flow::{
         Regs,
         Val,
         walk,
      },
   },
   locate::{
      CodePatch,
      clears,
   },
   one,
};

/// DM sidebar `Vec::retain_mut` filter and Nitro/Shop/Quests render addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DmRows {
   /// `Vec::retain_mut` on `Vec<AreaRowDescriptor>`, `(vec, env) -> ()`.
   pub retain:     usize,
   /// Byte offset of the `Vec`'s data pointer inside `*mut Vec`.
   pub ptr_off:    usize,
   /// Byte offset of the `Vec`'s length inside `*mut Vec`.
   pub len_off:    usize,
   /// Stride of one `AreaRowDescriptor` in bytes.
   pub elem_size:  usize,
   /// Byte offset of the row's render function pointer inside an element.
   pub render_off: usize,
   /// Render function address for `dm.nitro`.
   pub nitro:      usize,
   /// Render function address for `dm.shop`.
   pub shop:       usize,
   /// Render function address for `dm.quests`.
   pub quests:     usize,
}

/// The chat bar's button row render, the one function loading the gift
/// button wrapper's `gift-button.wrap` element id.
///
/// It takes five arguments and returns its `AnyElement` through the return
/// slot on every desktop.
pub fn composer_buttons(ix: &Index<'_>) -> Found<usize> {
   ix.literal(b"gift-button.wrap")
      .one("composer buttons")
      .map(|func| func.start)
}

/// The emoji button's render when it is its own component, as from build
/// 101321, with the bar's signature. `None` while `bar` names the emoji
/// button's wrapper itself.
pub fn composer_emoji(ix: &Index<'_>, bar: usize) -> Found<Option<usize>> {
   let wrappers = ix.literal(b"emoji-tooltip");
   if wrappers.iter().any(|func| func.start == bar) {
      return Ok(None);
   }
   // Its tooltip key is pooled behind other text on macOS, so any load
   // reaching the key counts, not only the closest literal start.
   let labels = ix.funcs(
      ix.text(b"CHAT_INPUT_BUTTON_INSERT_EMOJI")
         .into_iter()
         .flat_map(|hit| ix.loads_of(hit.saturating_sub(LITERAL_REACH)..hit + 1))
         .map(|(site, _)| site),
   );
   wrappers
      .and(&labels)
      .one("composer emoji button")
      .map(|func| Some(func.start))
}

/// The branch that leaves the composer's Nitro gift button out, and the
/// patch jumping there unconditionally.
///
/// After the `gift-button.wrap` id, the button's block stores `Some` (`1`) in
/// an `Option` and jumps past the `None` store, a zero stored to the stack
/// (build 2383 reloads a register between the store and the jump). The first
/// branch to just before that store skips the button. On x86 it is a `jne
/// rel32`, patched to `nop; jmp` with the same displacement, its two opcode
/// bytes in one word so the rewrite is one atomic store.
pub fn composer_gift(ix: &Index<'_>) -> Found<CodePatch> {
   /// How many steps after the id the `Some` store comes.
   const BLOCK: usize = 128;
   /// How far before the `None` store the skipped button may end.
   const SKIP: usize = 0x20;
   /// How many steps after the `Some` store its jump may come, past the
   /// register loads 101557 makes on Windows between them.
   const GAP: usize = 6;
   // Windows build gb71ec80 pools the id without a NUL, so `literal` misses it.
   let ids = ix
      .text(b"gift-button.wrap")
      .into_iter()
      .flat_map(|text| ix.loads_of(text..text + 1))
      .map(|(site, _)| site)
      .collect::<Vec<_>>();
   let id = one("gift button id", &ids)?;
   let func = ix
      .function(id)
      .ok_or("gift button has no function bounds")?;
   let steps = func.steps();
   let mut regs = Vec::<Regs>::with_capacity(steps.len());
   walk(ix.isa, &steps, |_, _, before| regs.push(*before));
   let at = steps
      .iter()
      .position(|step| step.at == id)
      .ok_or("gift button id not decoded")?;
   let stores_one = |index: usize| {
      match steps[index].op {
         Op::Store {
            value: Value::Imm(1),
            size: 8,
            ..
         } => true,
         Op::Store {
            value: Value::Reg(reg),
            size: 8,
            ..
         } => regs[index][usize::from(reg)] == Val::Imm(1),
         _ => false,
      }
   };
   let after = (at..steps.len().min(at + BLOCK).saturating_sub(1))
      .find_map(|index| {
         let next = steps[index + 1..]
            .iter()
            .take(GAP)
            .find(|step| matches!(step.op, Op::Jump(_) | Op::Call(_) | Op::Branch(_)))?;
         match next.op {
            Op::Jump(after) if stores_one(index) => Some(after),
            _ => None,
         }
      })
      .ok_or("gift button stores no Some")?;
   let none = none_store(ix, &steps, &regs, after)?;
   let skips = |target: usize| (none.saturating_sub(SKIP)..=none).contains(&target);
   let first = steps
      .iter()
      .take_while(|step| step.at < none)
      .position(|step| matches!(step.op, Op::Branch(target) if skips(target)))
      .ok_or_else(|| format!("no branch skips the gift button before {none:#x}"))?;
   let Op::Branch(target) = steps[first].op else {
      return Err("the gift button skip is no branch".to_owned());
   };
   let site = steps[first].at;
   if let Isa::X86_64 { .. } = ix.isa {
      // From 101557 Linux tests three flags in a row, each skipping the button
      // with its own `jne`, and any of them taken always skips it.
      let patchable = |at: usize| ix.image.read(at, 2) == Some(&[0x0F, 0x85][..]) && at % 8 != 7;
      let jne = steps[first..]
         .iter()
         .take_while(|step| {
            !matches!(step.op, Op::Branch(to) | Op::Jump(to) if to != target)
               && !matches!(step.op, Op::Call(_) | Op::Ret)
         })
         .filter(|step| step.op == Op::Branch(target))
         .map(|step| step.at)
         .find(|&at| patchable(at))
         .ok_or_else(|| format!("the gift button branch at {site:#x} is no patchable jne"))?;
      return CodePatch::at(ix, jne, &[0x90, 0xE9]);
   }
   let delta = target.cast_signed() - site.cast_signed();
   if delta % 4 != 0 || !(-(1 << 27)..(1 << 27)).contains(&delta) {
      return Err(format!("gift button branch at {site:#x} out of B range"));
   }
   #[expect(
      clippy::cast_possible_truncation,
      clippy::cast_sign_loss,
      reason = "checked 26-bit signed word offset"
   )]
   let jump = 0x1400_0000 | (((delta >> 2) as u32) & 0x03FF_FFFF);
   CodePatch::at(ix, site, &jump.to_le_bytes())
}

/// The `None` store, a zero stored to the stack, that ends just before the
/// `Some` branch's jump target `after`.
fn none_store(ix: &Index<'_>, steps: &[Step], regs: &[Regs], after: usize) -> Found<usize> {
   /// How many register loads may sit between the store and the jump's
   /// target, where Windows 2.0.100825 reloads a register, 2.0.101321
   /// zeroes one and 2.0.101557's macOS x64 also spills one.
   const RELOADS: usize = 3;
   let end = steps
      .iter()
      .position(|step| step.at + usize::from(step.len) == after)
      .ok_or_else(|| format!("gift button jumps to {after:#x}, between steps"))?;
   (end.saturating_sub(RELOADS)..=end)
      .rev()
      .take_while(|&index| {
         index == end
            || (index + 1..=end).all(|later| {
               match steps[later].op {
                  Op::Load { .. } | Op::Imm { .. } => true,
                  Op::Store {
                     value: Value::Reg(_),
                     base,
                     ..
                  } => matches!(regs[later][usize::from(base)], Val::Stack(_)),
                  _ => false,
               }
            })
      })
      .find(|&index| {
         let (base, size) = match steps[index].op {
            Op::Store {
               value, base, size, ..
            } if value == Value::Imm(0) || Some(value) == ix.isa.zero().map(Value::Reg) => {
               (base, size)
            },
            _ => {
               let Some((base, _, size)) = clears(ix, &steps[index]) else {
                  return false;
               };
               (base, size)
            },
         };
         size == 8 && matches!(regs[index][usize::from(base)], Val::Stack(_))
      })
      .map(|index| steps[index].at)
      .ok_or_else(|| format!("gift button jumps to {after:#x}, after no None store"))
}

/// Locates the DM sidebar's `AreaRowDescriptor` visibility filter and the
/// render functions of the Nitro, Shop and Quests rows.
pub fn dm_rows(ix: &Index<'_>) -> Found<DmRows> {
   let area = ix.source("area_rows.rs");
   let area_starts: Vec<usize> = area.iter().map(|func| func.start).collect();
   if area_starts.is_empty() {
      return Err("no area_rows.rs functions found".to_owned());
   }
   let mut first_callees = Vec::new();
   for func in area.iter() {
      if let Some(callee) = func.calls().first().copied()
         && !first_callees.contains(&callee)
      {
         first_callees.push(callee);
      }
   }
   let mut found_retains = Vec::new();
   for callee in first_callees {
      let Ok(func) = ix.func(callee) else {
         continue;
      };
      let callers = func.callers();
      if !(2..=8).contains(&callers.len()) {
         continue;
      }
      for caller in callers.iter() {
         if area_starts.contains(&caller.start)
            || caller.end - caller.start >= 256
            || caller.calls().first() != Some(&callee)
         {
            continue;
         }
         let Ok(retain) = find_dm_retain(ix, callee, caller.start) else {
            continue;
         };
         if ix.func(retain).map_or(true, |r| r.callers().len() != 1) {
            continue;
         }
         let Ok((ptr_off, len_off, elem_size)) = decode_retain_layout(ix, retain) else {
            continue;
         };
         let entry = (retain, ptr_off, len_off, elem_size);
         if !found_retains.contains(&entry) {
            found_retains.push(entry);
         }
      }
   }
   let (retain, ptr_off, len_off, elem_size) = one("dm entry points filter", &found_retains)?;
   let nitro = row_render(ix, "dm nitro row", b"dm-nitro-row-bounds")?;
   let shop = row_render(ix, "dm shop row", b"dm-shop-row-item")?;
   let quests = row_render(ix, "dm quests row", b"dm-quests-ix")?;
   let render_off = decode_render_off(ix, elem_size, [nitro, shop, quests])?;
   Ok(DmRows {
      retain,
      ptr_off,
      len_off,
      elem_size,
      render_off,
      nitro,
      shop,
      quests,
   })
}

fn find_dm_retain(ix: &Index<'_>, all_entries: usize, visible: usize) -> Found<usize> {
   let func = ix.func(visible)?;
   let calls = func.calls();
   let after = calls
      .iter()
      .position(|&target| target == all_entries)
      .ok_or_else(|| format!("visible_dm_entry_points {visible:#x} does not call {all_entries:#x}"))?;
   let cand = *calls
      .get(after + 1)
      .ok_or_else(|| format!("visible_dm_entry_points {visible:#x} has no retain call"))?;
   let cand_func = ix.func(cand)?;
   if cand_func.end - cand_func.start <= 64 {
      let mut targets = Vec::new();
      for target in cand_func.calls() {
         if ix.func(target).is_ok_and(|inner| inner.end - inner.start > 64)
            && !targets.contains(&target)
         {
            targets.push(target);
         }
      }
      if targets.len() == 1 {
         return Ok(targets[0]);
      }
   }
   Ok(cand)
}

fn decode_retain_layout(ix: &Index<'_>, retain: usize) -> Found<(usize, usize, usize)> {
   let arg0 = ix
      .isa
      .arg(0)
      .ok_or_else(|| "ISA has no arg0 register".to_owned())?;
   let func = ix.func(retain)?;
   let steps = func.steps();

   let mut vec_regs = vec![arg0];
   let mut vec_spills: Vec<(u8, isize)> = Vec::new();
   let mut vec_loads: Vec<(usize, u8, usize)> = Vec::new();
   for (index, step) in steps.iter().enumerate() {
      match step.op {
         Op::Move { dst, src } => {
            if vec_regs.contains(&src) {
               if !vec_regs.contains(&dst) {
                  vec_regs.push(dst);
               }
            } else {
               vec_regs.retain(|&reg| reg != dst);
            }
         },
         Op::Store {
            value: Value::Reg(reg),
            base,
            offset,
            size: 8,
         } if vec_regs.contains(&reg) => {
            if !vec_spills.contains(&(base, offset)) {
               vec_spills.push((base, offset));
            }
         },
         Op::Load {
            reg,
            base,
            offset,
            size: 8,
         } if vec_spills.contains(&(base, offset)) => {
            if !vec_regs.contains(&reg) {
               vec_regs.push(reg);
            }
         },
         Op::Load {
            reg,
            base,
            offset,
            size: 8,
         } if vec_regs.contains(&base) => {
            if let Ok(off) = usize::try_from(offset)
               && off <= 16
               && off.is_multiple_of(8)
               && !vec_loads.iter().any(|(_, _, seen)| *seen == off)
            {
               vec_loads.push((index, reg, off));
            }
            if reg != base {
               vec_regs.retain(|&seen| seen != reg);
            }
         },
         Op::LoadPair {
            regs: pair,
            base,
            offset,
            size: 8,
         } if vec_regs.contains(&base) => {
            if let Ok(off) = usize::try_from(offset)
               && off <= 8
               && off.is_multiple_of(8)
            {
               for (slot, reg) in pair.into_iter().enumerate() {
                  let field = off + slot * 8;
                  if field <= 16 && !vec_loads.iter().any(|(_, _, seen)| *seen == field) {
                     vec_loads.push((index, reg, field));
                  }
               }
            }
         },
         _ => {},
      }
      if vec_loads.len() >= 2 {
         break;
      }
   }
   if vec_loads.len() < 2 {
      return Err(format!(
         "dm rows retain {retain:#x}: expected 2 Vec field loads, got {}",
         vec_loads.len()
      ));
   }
   let (len_off, ptr_off) = order_vec_fields(&steps, vec_loads[0], vec_loads[1]);
   let elem_size = decode_retain_stride(ix, &steps)?;
   Ok((ptr_off, len_off, elem_size))
}

fn order_vec_fields(
   steps: &[Step],
   first: (usize, u8, usize),
   second: (usize, u8, usize),
) -> (usize, usize) {
   let (first_idx, first_reg, first_off) = first;
   let (second_idx, second_reg, second_off) = second;
   if first_idx != second_idx {
      return (first_off, second_off);
   }
   let used_as_base = |target: u8| {
      steps[first_idx + 1..].iter().take(24).any(|step| {
         matches!(
            step.op,
            Op::Load { base, .. } | Op::LoadIndexed { base, .. } if base == target
         )
      })
   };
   if used_as_base(first_reg) && !used_as_base(second_reg) {
      (second_off, first_off)
   } else {
      (first_off, second_off)
   }
}

fn decode_retain_stride(ix: &Index<'_>, steps: &[Step]) -> Found<usize> {
   let sp = ix.isa.sp();
   let collect = |slice: &[Step]| {
      let mut strides = Vec::new();
      for step in slice {
         if let Op::Offset { reg, base, offset } = step.op
            && reg == base
            && reg != sp
            && let Ok(stride) = usize::try_from(offset)
            && (0x18..=0x80).contains(&stride)
            && stride.is_multiple_of(8)
            && !strides.contains(&stride)
         {
            strides.push(stride);
         }
      }
      strides
   };
   let ret_pos = steps
      .iter()
      .position(|step| step.op == Op::Ret)
      .unwrap_or(steps.len());
   let mut strides = collect(&steps[..ret_pos]);
   if strides.is_empty() && ret_pos < steps.len() {
      strides = collect(&steps[ret_pos + 1..]);
   }
   one("dm row descriptor size", &strides)
}

fn row_render(ix: &Index<'_>, label: &str, needle: &[u8]) -> Found<usize> {
   let sites = ix
      .text(needle)
      .into_iter()
      .flat_map(|text| ix.loads_of(text..text + 1))
      .map(|(site, _)| site);
   ix.funcs(sites).one(label).map(|func| func.start)
}

fn decode_render_off(ix: &Index<'_>, elem_size: usize, renders: [usize; 3]) -> Found<usize> {
   let mut found = Vec::new();
   for render in renders {
      let mut offs = Vec::new();
      for slot in ix.image.pointers_to(render) {
         let closest = ix
            .loads_of(slot.saturating_sub(elem_size)..slot + 1)
            .into_iter()
            .filter(|&(_, target)| ix.location_at(target).is_none())
            .filter_map(|(_, target)| {
               let off = slot.checked_sub(target)?;
               (off < elem_size && off.is_multiple_of(8)).then_some(off)
            })
            .min();
         if let Some(off) = closest
            && !offs.contains(&off)
         {
            offs.push(off);
         }
      }
      found.push(one("dm row render slot offset", &offs)?);
   }
   if found[0] != found[1] || found[0] != found[2] {
      return Err(format!("dm row render slot offsets disagree: {found:x?}"));
   }
   Ok(found[0])
}
