//! The server icon Discord builds from a server's id: its picture, or its
//! acronym in a rounded square when it has none.

use crate::{
   Found,
   index::{
      Index,
      Op,
      Reg,
      Step,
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
      copies,
      http::rep_width,
      regs_of,
   },
   only,
};

/// `type_name::<GuildIcon>()`, which the icon's `into_any_element` names its
/// element with.
pub const TYPE_NAME: &[u8] = b"discord_desktop_base::features_ui::guild_icon::GuildIcon";
/// The file of the function turning a server's name into its acronym.
const ACRONYM_SOURCE: &str = "view-rules/src/guild_acronym.rs";

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct GuildIcon {
   /// `fn(out: &mut GuildIcon, guild_id: u64, size: u8, client: &T, _) ->
   /// out`, where `T` is what [`super::folder_toggle::FolderToggle::client`]
   /// returns and `size` indexes 16, 20, 24, 30, 40, 50, 64 and 100 points. It
   /// reads the server's name and icon from `client`'s server store, and an
   /// unknown id gives an empty icon.
   pub build:    usize,
   /// `fn(out: &mut AnyElement, icon: &mut GuildIcon, caller: &Location) ->
   /// out`, moving `icon`.
   pub into_any: usize,
   /// The bytes of a `GuildIcon`, which [`Self::into_any`] copies.
   pub size:     usize,
}

/// [`GuildIcon`]: `into_any` is the one loader of [`TYPE_NAME`] with more than
/// one caller. Its icon argument is the slot the builder just filled.
pub fn guild_icon(ix: &Index<'_>) -> Found<GuildIcon> {
   let into_any = ix
      .literal(TYPE_NAME)
      .filter(|func| func.callers().len() > 1)
      .one("the GuildIcon into_any_element")?;
   let (Some(icon), Some(size), Some(src)) =
      (ix.isa.slot_arg(0), ix.isa.slot_arg(1), ix.isa.arg(1))
   else {
      return Err("no registers for the icon".to_owned());
   };
   let mut before = Vec::new();
   for caller in into_any.callers() {
      let mut previous = None;
      flow::walk(ix.isa, &caller.flat_steps(), |_, step, regs| {
         let Op::Call(target) = step.op else {
            if flow::calls(step) || matches!(step.op, Op::Jump(_) | Op::Ret) {
               previous = None;
            }
            return;
         };
         if target == into_any.start
            && let Some((builder, Val::Stack(slot), Val::Imm(0..=7))) = previous
            && regs[usize::from(icon)] == Val::Stack(slot)
         {
            before.push(builder);
         }
         previous = Some((
            target,
            regs[usize::from(ix.isa.sret())],
            regs[usize::from(size)],
         ));
      });
   }
   let build = only(before, "the GuildIcon builder before into_any_element")?;
   let builder = ix.func(build)?;
   // The builder can call into guild_acronym.rs directly or through a helper.
   let acronym = ix.source(ACRONYM_SOURCE);
   let calls = builder.calls();
   if !acronym
      .iter()
      .chain(acronym.callers().iter())
      .any(|f| calls.contains(&f.start))
   {
      return Err("the GuildIcon builder does not compute an acronym".to_owned());
   }
   Abi::sret(&[Scalar, Scalar, Ptr, Scalar]).check(ix, "GuildIcon builder", build)?;
   if let Some(args) = super::commands::reached_arity(ix, &builder) {
      return Err(format!(
         "the GuildIcon builder {build:#x} reads {args} arguments"
      ));
   }
   let steps = into_any.flat_steps();
   let size = icon_size(ix, &steps, icon, src)?;
   Ok(GuildIcon {
      build,
      into_any: into_any.start,
      size,
   })
}

/// The icon moves into a wrapper either as one block or, on Apple silicon,
/// as consecutive pairs of vectors. The pairs need not move in offset order.
fn icon_size(ix: &Index<'_>, steps: &[Step], icon: Reg, src: Reg) -> Found<usize> {
   const RSI: Reg = 6;
   const RCX: usize = 1;
   let regs = regs_of(ix, steps);
   let mut sizes = Vec::new();
   let mut pairs = Vec::new();
   let mut from_icon = Vec::with_capacity(steps.len());
   flow::follow(ix.isa, steps, icon, |step, holds| {
      let at = from_icon.len();
      let rep = rep_width(ix.image, step);
      from_icon.push(rep.is_none() && holds(src));
      if let Some(width) = rep
         && holds(RSI)
         && let Val::Imm(count) = regs[at][RCX]
         && let Ok(count) = usize::try_from(count)
      {
         sizes.extend(count.checked_mul(width));
      }
      if let Op::VecLoadPair {
         regs: loaded,
         base,
         offset,
         size,
      } = step.op
         && holds(base)
         && let Some(Op::VecStorePair {
            values,
            base: dest,
            offset: to,
            size: width,
         }) = steps.get(at + 1).map(|next| next.op)
         && loaded == values
         && size == width
         && let Val::Stack(stack) = regs[at + 1][usize::from(dest)]
      {
         pairs.push((offset, stack + to, 2 * isize::from(size)));
      }
   });
   sizes.extend(
      copies(ix, steps, &regs)
         .into_iter()
         .filter(|copy| from_icon.get(copy.step) == Some(&true))
         .map(|copy| copy.len),
   );
   pairs.sort_unstable();
   if let Some(&(_, start, _)) = pairs.first() {
      let mut len = 0;
      for (from, to, bytes) in pairs {
         if from != len || to != start + len {
            return Err("GuildIcon vector copies are not contiguous".to_owned());
         }
         len += bytes;
      }
      sizes.extend(usize::try_from(len));
   }
   only(sizes, "the GuildIcon copy")
}

#[test]
fn icon_pairs_can_move_out_of_order_but_not_with_a_gap() {
   use crate::index::test_image::{BASE, arm64};

   let size = |second| {
      let words = [
         0xAD41_0400, // ldp q0, q1, [x0, #32]
         second,
         0xAD40_0400, // ldp q0, q1, [x0]
         0xAD00_07E0, // stp q0, q1, [sp]
         0xD65F_03C0, // ret
      ];
      arm64(&words, |ix| {
         icon_size(ix, &ix.func(BASE).unwrap().steps(), 0, 1)
      })
   };
   assert_eq!(size(0xAD01_07E0), Ok(64)); // stp q0, q1, [sp, #32]
   assert!(size(0xAD02_07E0).is_err()); // stp q0, q1, [sp, #64]
}
