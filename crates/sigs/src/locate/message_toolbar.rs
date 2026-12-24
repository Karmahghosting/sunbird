//! Locates the buttons of the toolbar over a hovered message, which
//! `add-message-button` adds to.
//!
//! The toolbar's builder adds the quick reactions, a divider, then a step for
//! each button. A step builds its button with one shared function and adds it
//! with the headers' `child_node`. That function's body attaches the command a
//! click sends and then one recording the button's bounds, which popouts open
//! at. Clicks in the message list all reach one function, which checks that
//! they are `MessagesMsg` and passes them on.

use crate::{
   Found,
   index::{
      Func,
      Index,
      Op,
      Reg,
      Step,
      Value,
   },
   locate::{
      rows::hookable,
      selectable::holders,
   },
   only,
};

/// The quick reactions' element ids, which only the toolbar draws.
const QUICK_REACTION: &[u8] = b"bar-quick-name-";
/// The fewest buttons the toolbar's builder has had a step for.
const FEWEST: usize = 4;
/// How many steps after the message's id is loaded the command takes it.
const STORE_REACH: usize = 8;
/// How many steps after a flag is loaded it is tested.
const TEST_REACH: usize = 16;
/// What the message list's clicks are, which the panic for any other names.
const CLICK: &[u8] = b"discord_desktop_app_api::ui::message_row::MessagesMsg";
/// Where commands hold the message they are about, past their two tags.
pub const COMMAND_MESSAGE: usize = 0x10;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MessageToolbar {
   /// The call of `toolbar(&props, cx, u32) -> node`, its one caller's.
   pub toolbar: usize,
   /// The message's id in `props`.
   pub id:      usize,
   /// The bytes in `props` that show the quick reactions and each button, and
   /// the value that hides them.
   pub shown:   Vec<(usize, u8)>,
   /// The toolbar's call of `react(node, shown, &&cx) -> node`, its first
   /// button after the quick reactions.
   pub react:   usize,
   /// `button(&&cx, id ptr, id len, icon: u16, &label, kind: u8) -> node`.
   pub button:  usize,
   /// Where `cx` holds the address of the message's id.
   pub message: usize,
   /// The button's call of `attach(out, &button, &command) -> out`.
   pub attach:  usize,
   /// The button's call of `record(node, message, kind) -> node`, which tells
   /// Discord where the button is.
   pub record:  usize,
   /// The dispatchers of the type-checked clicks in the
   /// message list.
   pub receive: Vec<usize>,
   /// The compact builder takes the context directly and two extra flags.
   pub inlined: bool,
}

pub fn message_toolbar(ix: &Index<'_>, child_node: usize) -> Found<MessageToolbar> {
   let quick = ix.literal(QUICK_REACTION).one("quick reaction")?;
   let toolbar = quick.callers().one("message toolbar")?;
   let drawn = toolbar.steps();
   let buttons = drawn
      .iter()
      .enumerate()
      .skip_while(|(_, step)| step.op != Op::Call(quick.start))
      .filter_map(|(at, step)| {
         match step.op {
            Op::Call(callee) => Some((at, step, built_button(ix, callee, child_node)?)),
            _ => None,
         }
      })
      .collect::<Vec<_>>();
   let (_, react, button) = *buttons
      .iter()
      .find(|(.., button)| buttons.iter().filter(|(.., other)| other == button).count() >= FEWEST)
      .ok_or("the message toolbar's steps share no button builder")?;
   let last = buttons.last().map_or(0, |(at, ..)| *at);
   if !hookable(ix, react) {
      return Err(format!(
         "the react button's call at {:#x} can't be hooked",
         react.at
      ));
   }

   // The builder either forwards to the body or inlines it.
   let builder = ix.func(button)?;
   let mut steps = builder.steps();
   let direct = message_slot(ix, &steps);
   let inlined = direct.is_ok();
   let (message, sent) = direct.or_else(|_| {
      steps = builder.call(0)?.steps();
      message_slot(ix, &steps)
   })?;
   let attach = sent
      + steps[sent..]
         .iter()
         .position(|step| matches!(step.op, Op::Call(_)))
         .filter(|at| hookable(ix, &steps[sent + at]))
         .ok_or("the message button attaches no command")?;
   // The inlined builder also calls the rest of the rendering pipeline.
   // Find the call where the message is passed in the second register.
   let record = if inlined {
      let arg = ix.isa.arg(1).ok_or("missing message register")?;
      steps[attach + 1..].windows(6).find_map(|window| {
         if !matches!(window[0].op, Op::Load {reg, offset: 0, size: 8, ..} if reg == arg) {
            return None;
         }
         window
            .iter()
            .skip(1)
            .take_while(|step| matches!(step.op, Op::Call(_)) || step.writes & (1 << arg) == 0)
            .find(|step| matches!(step.op, Op::Call(_)))
      })
   } else {
      steps[attach + 1..]
         .iter()
         .take_while(|step| !matches!(step.op, Op::Jump(_)))
         .filter(|step| matches!(step.op, Op::Call(_)))
         .last()
   }
   .filter(|step| hookable(ix, step))
   .ok_or("the message button records no bounds")?;
   let site = only(ix.call_sites(toolbar.start), "message toolbar's call")?;
   let caller = ix
      .function(site)
      .ok_or("the message toolbar's call is in no function")?;
   if !caller
      .steps()
      .iter()
      .any(|step| step.at == site && hookable(ix, step))
   {
      return Err(format!(
         "the message toolbar's call at {site:#x} can't be hooked"
      ));
   }
   let (id, shown) = props(ix, &without_exit(&toolbar, &drawn[..last]), message)?;
   let receive = receivers(ix, inlined)?;
   Ok(MessageToolbar {
      toolbar: site,
      id,
      shown,
      react: react.at,
      button,
      message,
      attach: steps[attach].at,
      record: record.at,
      receive,
      inlined,
   })
}

/// The newer dispatchers take the window and app before the handler and
/// click. Follow that fourth argument to the type check. Inner adapters
/// take the checked value or unpack a task frame instead.
fn receivers(ix: &Index<'_>, inlined: bool) -> Found<Vec<usize>> {
   let check = ix.literal(CLICK).one("message list click check")?;
   let receive = if inlined {
      let first = ix.isa.arg(0).ok_or("no argument registers")?;
      let click = ix.isa.arg(3).ok_or("no click register")?;
      let receivers = check
         .callers()
         .iter()
         .filter_map(|func| {
            let steps = func.steps();
            let held = holders(ix.isa, &steps, click);
            let at = steps.iter().position(|s| s.op == Op::Call(check.start))?;
            (held[at] & (1 << first) != 0)
               .then_some(func.start)
         })
         .collect::<Vec<_>>();
      if receivers.len() != 2 {
         return Err(format!(
            "expected both message click receivers, got {receivers:x?}"
         ));
      }
      receivers
   } else {
      vec![check.callers().one("message list click")?.start]
   };
   Ok(receive)
}

/// `steps` without the early exit to the toolbar of a message that failed to
/// send, whose epilogue would pass for the end of every saved register.
fn without_exit(func: &Func<'_>, steps: &[Step]) -> Vec<Step> {
   let leaves =
      |step: &Step| matches!(step.op, Op::Jump(to) if !(func.start..func.end).contains(&to));
   let mut kept = steps.to_vec();
   if let Some(exit) = steps.iter().find(|step| leaves(step))
      && let Some((from, to)) = steps.iter().rev().find_map(|step| {
         match step.op {
            Op::Branch(to) if step.at < exit.at && exit.at < to => Some((step.at, to)),
            _ => None,
         }
      })
   {
      kept.retain(|step| step.at <= from || to <= step.at);
   }
   kept
}

/// The message id's offset in the toolbar's props, and the flags `steps` test
/// or pass on as a button's `shown`, where the context holds the address of a
/// copy of the id at `message`.
fn props(ix: &Index<'_>, steps: &[Step], message: usize) -> Found<(usize, Vec<(usize, u8)>)> {
   let props = ix.isa.arg(0).ok_or("no argument registers")?;
   let held = holders(ix.isa, steps, props);
   let mut shown = Vec::new();
   let mut ids = Vec::new();
   for (at, step) in steps.iter().enumerate() {
      let Op::Load {
         reg,
         base,
         offset,
         size,
      } = step.op
      else {
         continue;
      };
      if held[at] & 1 << base == 0 {
         continue;
      }
      let offset = usize::try_from(offset).map_err(|err| err.to_string())?;
      match size {
         1 if ix.isa.arg(1) == Some(reg)
            || steps[at + 1..].iter().take(3).any(|next| {
               matches!(next.op, Op::Store {
                  value: Value::Reg(value), offset: 0, size: 1, ..
               } if value == reg)
            })
            || steps[at + 1..]
               .iter()
               .take(TEST_REACH)
               .any(|step| matches!(step.op, Op::Test { lhs, .. } if lhs == reg)) =>
         {
            shown.push((offset, 0));
         },
         1 if ix.isa.arg(2) == Some(reg) => {
            let hides = none_of(ix, &steps[at + 1..], reg)
               .ok_or_else(|| format!("no value hides the button of flag +{offset:#x}"))?;
            shown.push((offset, hides));
         },
         8 if copied_to(&steps[at + 1..], reg)
            .is_some_and(|slot| addressed(steps, slot, message)) =>
         {
            ids.push(offset);
         },
         _ => {},
      }
   }
   shown.sort_unstable();
   shown.dedup();
   if shown.len() < FEWEST {
      return Err(format!(
         "the message toolbar reads only the flags {shown:x?}"
      ));
   }
   Ok((only(ids, "message toolbar's message")?, shown))
}

/// The value of `flag` the step called next compares it with first, like the
/// `None` of Publish's `Option<bool>`.
fn none_of(ix: &Index<'_>, steps: &[Step], flag: Reg) -> Option<u8> {
   let step = steps.iter().find_map(|step| {
      match step.op {
         Op::Call(callee) => ix.func(callee).ok(),
         _ => None,
      }
   })?;
   let steps = step.steps();
   let held = holders(ix.isa, &steps, flag);
   steps.iter().zip(held).find_map(|(step, held)| {
      match step.op {
         Op::Cmp { reg, value } if held & 1 << reg != 0 => u8::try_from(value).ok(),
         _ => None,
      }
   })
}

/// The slot `reg`'s value is stored to next, as its base and offset.
fn copied_to(steps: &[Step], reg: Reg) -> Option<(Reg, isize)> {
   steps.iter().take(STORE_REACH).find_map(|step| {
      match step.op {
         Op::Store {
            value: Value::Reg(value),
            base,
            offset,
            size: 8,
         } if value == reg => Some((base, offset)),
         _ => None,
      }
   })
}

/// Whether the address of `slot` is stored at `offset` of something.
fn addressed(steps: &[Step], slot: (Reg, isize), offset: usize) -> bool {
   steps.iter().enumerate().any(|(at, step)| {
      matches!(step.op, Op::Offset { base, offset, .. } if (base, offset) == slot)
         && matches!(step.op, Op::Offset { reg, .. }
            if copied_to(&steps[at + 1..], reg)
               .is_some_and(|(_, to)| usize::try_from(to) == Ok(offset)))
   })
}

/// The button builder the toolbar step `start` calls right before it adds the
/// button, itself or in the one function it wraps.
fn built_button(ix: &Index<'_>, start: usize, child_node: usize) -> Option<usize> {
   let mut calls = ix.func(start).ok()?.calls();
   if let [inner] = calls[..] {
      calls = ix.func(inner).ok()?.calls();
   }
   // What unwinding drops comes after it on Linux.
   let added = calls.iter().position(|&callee| callee == child_node)?;
   calls.get(added.checked_sub(1)?).copied()
}

/// Where the context the button's body takes holds the address of the
/// message's id, and the step that puts the id in the command.
fn message_slot(ix: &Index<'_>, steps: &[Step]) -> Found<(usize, usize)> {
   let context = ix.isa.arg(0).ok_or("no argument registers")?;
   let held = holders(ix.isa, steps, context);
   let mut slots = Vec::new();
   for (at, step) in steps.iter().enumerate() {
      let Op::Load {
         reg,
         base,
         offset,
         size: 8,
      } = step.op
      else {
         continue;
      };
      if held[at] & 1 << base != 0
         && let Some(sent) = commanded(&steps[at + 1..], reg)
      {
         slots.push((offset, at + 1 + sent));
      }
   }
   let (slot, sent) = only(slots, "message button's message")?;
   Ok((usize::try_from(slot).map_err(|err| err.to_string())?, sent))
}

/// The step that puts what `address` points to in a command.
fn commanded(steps: &[Step], address: Reg) -> Option<usize> {
   steps.iter().enumerate().find_map(|(at, step)| {
      let Op::Load {
         reg,
         base,
         offset: 0,
         size: 8,
      } = step.op
      else {
         return None;
      };
      if base != address {
         return None;
      }
      let stored = steps[at + 1..].iter().take(STORE_REACH).position(|step| {
         matches!(
            step.op,
            Op::Store { value: Value::Reg(value), offset, size: 8, .. }
               if value == reg && usize::try_from(offset) == Ok(COMMAND_MESSAGE)
         )
      })?;
      Some(at + 1 + stored)
   })
}
