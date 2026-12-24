//! Discord's `hosted::color::ColorPicker` and the `ColorPickerState` entity it
//! draws.
//!
//! Like the slider, the picker keeps no color of its own: `ColorPicker::new`
//! takes the id and an `&Entity<ColorPickerState>`, which it clones, and
//! picking writes the state's hue, saturation and value. Read off the product
//! role picker, which calls `new` with its id as a literal, and off the
//! `cx.new` calls that make a state from a hex `String`.

use crate::{
   Found,
   index::{
      Func,
      Index,
      Op,
      Reg,
      Step,
      flow::{
         self,
         Val,
      },
   },
   layout,
   locate::hosted::{
      self,
      anchored_calls,
      anchored_new,
      extent,
      inlined,
      slider::floats,
      slot_stores,
      stores_through,
   },
};

const ANCHOR: &[u8] = b"product-role-color-picker";
/// The tail of the state's type name, which the functions `cx.new` calls to
/// name the entity load.
const STATE: &[u8] = b"::ColorPickerState";
/// How far before the tail the literal holding the name starts, 24 bytes on
/// Windows 2498 and up to 63 on macOS 2498.
const REACH: usize = 128;
/// The most bytes a `cx.new` building the state runs to, 0x248 on Linux.
const MOST: usize = 0x400;
/// The most bytes `ColorPickerState::new` runs to, 0x2a2 on Linux.
const MOST_NEW: usize = 0x1000;
/// The most bytes of the wrapper `cx.new` calls it through, 0x19 on Windows.
const MOST_WRAP: usize = 0x100;
/// Where a `String` keeps its pointer and length, after its capacity.
const STRING_PTR: isize = 8;
const STRING_LEN: isize = 16;

/// Discord's `ColorPicker` builders and its state's fields. Each builder takes
/// its return slot first.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct ColorPicker {
   /// `ColorPicker::new(sret, id ptr, id len, &Entity<ColorPickerState>)`,
   /// the id as a `&'static str`, cloning the entity.
   pub new:       usize,
   /// `into_any_element(sret, &self, &Location)`.
   pub into_any:  usize,
   /// Enables the picker's own opaque surface, padding and border.
   pub inline:    usize,
   pub size:      usize,
   /// `cx.new(sret, &mut App, &String, &mut Window)`, a new
   /// `Entity<ColorPickerState>` at the color the `String` spells in hex.
   pub state_new: usize,
   pub state:     StateLayout,
}

/// Where `ColorPickerState` keeps its color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StateLayout {
   /// The `String` the picker's hex box holds, `rrggbb` in a state
   /// `state_new` made.
   pub text: usize,
   /// Hue in degrees, saturation and value, three `f32`s: the color the
   /// picker shows, which dragging moves.
   pub hsv:  usize,
   /// The red, green and blue bytes of the hex the box last parsed, which
   /// the Linux build lacks.
   pub rgb:  Option<usize>,
}

/// The builders, or `None` on a build that inlines `new`, which then has
/// none to call.
pub fn color_picker(ix: &Index<'_>) -> Found<Option<ColorPicker>> {
   let (page, hit, calls) = anchored_calls(ix, ANCHOR)?;
   if inlined(ix, &page, hit) {
      return Ok(None);
   }
   let new = anchored_new(&calls, hit, ANCHOR)?;
   // The picker is small enough for `into_any_element` to copy without `memcpy`:
   // its size is how far `new` fills it.
   let (_, into_any) = hosted::into_any(ix, &calls)?;
   let named = crate::locate::hosted_type(ix, "color::ColorPicker")
      .into_iter()
      .any(|hit| {
         ix.loaders(hit..hit + 1)
            .iter()
            .any(|func| func.start == into_any)
      });
   if !named {
      return Err(format!("{into_any:#x} doesn't name the ColorPicker"));
   }
   let size = extent(ix, new, 8)?;
   if size > layout::SCRATCH_CAP {
      return Err(format!(
         "ColorPicker is {size:#x} bytes, the runtime reserves {:#x}",
         layout::SCRATCH_CAP
      ));
   }
   let inline = inline(ix, new)?;
   let (state_new, state) = state_new(ix)?;
   Ok(Some(ColorPicker {
      new,
      into_any,
      inline,
      size,
      state_new,
      state,
   }))
}

/// The one byte `new` clears.
fn inline(ix: &Index<'_>, new: usize) -> Found<usize> {
   let cleared = slot_stores(ix, new)?
      .iter()
      .filter(|store| store.size == 1 && store.value == Some(0))
      .filter_map(|store| usize::try_from(store.offset).ok())
      .collect::<Vec<usize>>();
   crate::only(cleared, "ColorPicker surface byte")
}

/// The `cx.new` that makes a `ColorPickerState` from nothing but a `&String`,
/// and the state's layout read off the `ColorPickerState::new` it calls.
///
/// One picker per build goes through a variant that also turns on the `#` in
/// the hex box, which calls the plain constructor itself, so the constructor
/// the others call is the one kept.
fn state_new(ix: &Index<'_>) -> Found<(usize, StateLayout)> {
   let (Some(app), Some(hex)) = (ix.isa.slot_arg(0), ix.isa.slot_arg(1)) else {
      return Err("no cx.new argument registers".to_owned());
   };
   // The name sits inside a longer literal, loaded from its start.
   let mut news = ix
      .text(STATE)
      .into_iter()
      .flat_map(|hit| ix.flat_loaders(hit.saturating_sub(REACH)..hit + 1))
      .flat_map(|holder| holder.flat_callers())
      .map(|func| func.start)
      .collect::<Vec<_>>();
   news.sort_unstable();
   news.dedup();

   let mut found = Vec::new();
   for func in news {
      let Ok(func) = ix.func(func) else {
         continue;
      };
      if func.size() > MOST {
         continue;
      }
      let steps = func.flat_steps();
      if !crate::locate::fields::bumps(ix, &steps[..steps.len().min(24)], app)
         || !reads_string(ix, &steps, hex)
      {
         continue;
      }
      match layouts_under(ix, &func)[..] {
         [] => {},
         [(wrapper, layout)] => found.push((func.start, wrapper, layout)),
         ref many => {
            return Err(format!(
               "cx.new at {:x} builds the state more than one way: {many:x?}",
               func.start
            ));
         },
      }
   }
   let wrappers = found.iter().map(|&(_, by, _)| by);
   let bases = wrappers
      .clone()
      .filter(|&base| {
         wrappers
            .clone()
            .all(|other| other == base || calls_on(ix, other, base))
      })
      .collect();
   let base = crate::only(bases, "shared ColorPickerState constructor")?;
   // Copies of the same closure must agree on the layout.
   let mut matching = found.into_iter().filter(|&(_, by, _)| by == base);
   let (func, _, layout) = matching.next().ok_or("no color state constructor")?;
   if matching.any(|(_, _, other)| other != layout) {
      return Err("ColorPickerState layouts disagree".to_owned());
   }
   Ok((func, layout))
}

/// Whether `func` calls or jumps on to `target`.
fn calls_on(ix: &Index<'_>, func: usize, target: usize) -> bool {
   ix.func(func).is_ok_and(|func| {
      func
         .flat_steps()
         .iter()
         .any(|step| matches!(step.op, Op::Call(to) | Op::Jump(to) if to == target))
   })
}

/// Whether `steps` read the pointer argument in `hex` only for a `String`'s
/// pointer and length, the `&String` a closure capturing nothing else gets,
/// and hand them on as one `&str`: the word at [`STRING_PTR`] then the one at
/// [`STRING_LEN`], in two argument registers in a row, which tells the two
/// apart.
fn reads_string(ix: &Index<'_>, steps: &[Step], hex: Reg) -> bool {
   let args = (0..8).map_while(|at| ix.isa.arg(at)).collect::<Vec<Reg>>();
   let mut held = 1u32 << hex;
   // The registers holding the word read at each offset.
   let (mut ptrs, mut lens) = (0u32, 0u32);
   let mut read = Vec::new();
   let mut handed = false;
   for step in steps {
      if flow::calls(step)
         && args
            .windows(2)
            .any(|pair| ptrs & 1 << pair[0] != 0 && lens & 1 << pair[1] != 0)
      {
         handed = true;
      }
      let words = match step.op {
         Op::Load {
            reg,
            base,
            offset,
            size: 8,
         } if held & 1 << base != 0 => [Some((reg, offset)), None],
         Op::LoadPair {
            regs: [first, second],
            base,
            offset,
            size: 8,
         } if held & 1 << base != 0 => [Some((first, offset)), Some((second, offset + 8))],
         Op::Load { base, .. }
         | Op::LoadPair { base, .. }
         | Op::Store { base, .. }
         | Op::StorePair { base, .. }
         | Op::Offset { base, .. }
            if held & 1 << base != 0 =>
         {
            return false;
         },
         _ => [None, None],
      };
      if let Op::Move { dst, src } = step.op {
         for regs in [&mut held, &mut ptrs, &mut lens] {
            if *regs & 1 << src == 0 {
               *regs &= !(1 << dst);
            } else {
               *regs |= 1 << dst;
            }
         }
         continue;
      }
      let mut kept = !step.writes;
      if flow::calls(step) {
         kept &= !ix.isa.caller_saved();
      }
      held &= kept;
      ptrs &= kept;
      lens &= kept;
      for (reg, offset) in words.into_iter().flatten() {
         read.push(offset);
         match offset {
            STRING_PTR => ptrs |= 1 << reg,
            STRING_LEN => lens |= 1 << reg,
            _ => {},
         }
      }
      if (held | ptrs | lens) == 0 {
         break;
      }
   }
   read.sort_unstable();
   read.dedup();
   handed && read == [STRING_PTR, STRING_LEN]
}

/// The functions `func` calls that build the state, each with the layout of
/// the `ColorPickerState::new` it hands a return slot to, without repeats.
/// The arm64 constructor takes it in `x0` rather than `x8`, and macOS reaches
/// it through a frameless wrapper that [`Func::flat_steps`] reads as an
/// outlined stub, so a call passes the slot in whichever argument register
/// holds it.
fn layouts_under(ix: &Index<'_>, func: &Func<'_>) -> Vec<(usize, StateLayout)> {
   let Some(slot) = ix.isa.slot() else {
      return Vec::new();
   };
   let steps = func.flat_steps();
   let regs = crate::locate::regs_of(ix, &steps);
   let mut found = Vec::new();
   let mut add = |entry: (usize, StateLayout)| {
      if !found.contains(&entry) {
         found.push(entry);
      }
   };
   for (step, regs) in steps.iter().zip(&regs) {
      let Op::Call(callee) = step.op else {
         continue;
      };
      let held = regs[usize::from(slot)];
      let bases = (0..4)
         .filter_map(|at| ix.isa.arg(at))
         .filter(|&reg| held != Val::Unknown && regs[usize::from(reg)] == held)
         .chain([slot]);
      for base in bases {
         if let Some(layout) = layout(ix, callee, base) {
            add((callee, layout));
            continue;
         }
         let Ok(wrapper) = ix.func(callee) else {
            continue;
         };
         if wrapper.size() > MOST_WRAP {
            continue;
         }
         for (target, reg) in handed(ix, &wrapper, base) {
            if let Some(layout) = layout(ix, target, reg) {
               add((callee, layout));
            }
         }
      }
   }
   found
}

/// The functions `wrapper` calls or jumps on to with its return slot still in
/// an argument register, and that register.
fn handed(ix: &Index<'_>, wrapper: &Func<'_>, slot: Reg) -> Vec<(usize, Reg)> {
   let args = (0..4)
      .filter_map(|at| ix.isa.arg(at))
      .chain([slot])
      .collect::<Vec<Reg>>();
   let mut handed = Vec::new();
   flow::follow(ix.isa, &wrapper.flat_steps(), slot, |step, holds| {
      if let Op::Call(target) | Op::Jump(target) = step.op
         && !(wrapper.start..wrapper.end).contains(&target)
      {
         handed.extend(args.iter().filter(|&&reg| holds(reg)).map(|&reg| (target, reg)));
      }
   });
   handed
}

/// `ColorPickerState::new`'s layout, filled through the pointer in `base`:
/// the hue, saturation and value it works out go in as three floats in a
/// row, the parsed red, green and blue as three bytes in a row, and the hex
/// it formats as a `String`, the only field it moves whole words into.
fn layout(ix: &Index<'_>, func: usize, base: Reg) -> Option<StateLayout> {
   if ix.func(func).ok()?.size() > MOST_NEW {
      return None;
   }
   let stored = stores_through(ix, func, base).ok()?;
   let mut channels = Vec::new();
   let run = |of: &[usize], step: usize| {
      let starts = of
         .iter()
         .copied()
         .filter(|&at| of.contains(&(at + step)) && of.contains(&(at + 2 * step)))
         .collect();
      crate::only(starts, "picker field triple").ok()
   };
   let unknown = |size: usize| {
      let mut at = stored
         .iter()
         .filter(|store| store.size == size && store.value.is_none())
         .filter_map(|store| usize::try_from(store.offset).ok())
         .collect::<Vec<usize>>();
      at.sort_unstable();
      at.dedup();
      at
   };
   // A String is moved either word by word or with a vector copy of two words.
   let mut words = unknown(8);
   flow::follow(
      ix.isa,
      &ix.func(func).ok()?.flat_steps(),
      base,
      |step, holds| {
         // The animation id after HSV in 101652 is an integer.
         if !matches!(
            step.native,
            crate::index::Native::X86(iced_x86::Mnemonic::Mov)
         ) {
            channels.extend(
               floats(ix, step)
                  .into_iter()
                  .filter_map(|(reg, offset)| usize::try_from(offset).ok().filter(|_| holds(reg))),
            );
         }
         let store = match step.op {
            Op::VecStore {
               base, offset, size, ..
            } => Some((base, offset, usize::from(size))),
            Op::VecStorePair {
               base, offset, size, ..
            } => Some((base, offset, 2 * usize::from(size))),
            _ if matches!(step.native, crate::index::Native::X86(_)) => {
               crate::locate::x86_memory(ix, step)
            },
            _ => None,
         };
         if let Some((reg, at, 16)) = store
            && holds(reg)
            && let Ok(at) = usize::try_from(at)
         {
            words.extend([at, at + 8]);
         }
      },
   );
   let hsv = run(&channels, 4)?;
   let bytes = unknown(1);
   let rgb = run(&bytes, 1);
   if rgb.is_some_and(|at| at < hsv + 12) || (rgb.is_none() && bytes.len() >= 3) {
      return None;
   }
   let text = run(&words, 8)?;
   if text % 8 != 0 || text + 24 > hsv {
      return None;
   }
   Some(StateLayout { text, hsv, rgb })
}
