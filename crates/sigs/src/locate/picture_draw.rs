//! Where Phoenix's Windows renderer draws a run of the scene's pictures, and
//! the sampler it reads them through.
//!
//! The scene-size panic names the scene's lists, so the list of pictures is
//! known ([`super::mana_theme::scene_draw`]). The upload the renderer's draw
//! calls hands that list to one pipeline's buffer, and the one other function
//! the draw calls that reads that pipeline's buffer draws the pictures.

use crate::{
   Found,
   index::{
      Index,
      Isa,
      Op,
      Reg,
      Step,
   },
   locate::mana_theme::{
      SceneDraw,
      picture_layout_confirmed,
   },
   one,
};

/// `ID3D11DeviceContext::PSSetSamplers`'s place in its vtable.
const SET_SAMPLERS: isize = 0x50;
/// How much of a pipeline follows its buffer: the buffer's capacity and view,
/// and the blend state.
const BUFFER: isize = 0x28;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PictureDraw {
   /// `draw_polychrome_sprites(&mut renderer, texture index, texture kind,
   /// start, len)`, whose result is null when it drew.
   pub draw:     usize,
   /// `Scene::polychrome_sprites`, its `cap`, `ptr` and `len`.
   pub pictures: usize,
   /// The renderer's `ID3D11SamplerState`.
   pub sampler:  usize,
}

/// Locates [`PictureDraw`] from `scene`. Direct3D only.
pub fn picture_draw(ix: &Index<'_>, scene: &SceneDraw) -> Found<PictureDraw> {
   if !matches!(ix.isa, Isa::X86_64 { win64: true }) {
      return Err("pictures are drawn through Direct3D on x86-64 Windows only".to_owned());
   }
   if !picture_layout_confirmed(ix) {
      return Err("no shader reflection confirms the picture layout".to_owned());
   }
   let pictures = scene.pictures.ok_or("the scene names no pictures")?;
   let list = isize::try_from(pictures + 8).map_err(|_| "pictures offset overflows")?;
   let mut callees = ix.func(scene.draw)?.calls();
   callees.sort_unstable();
   callees.dedup();
   let callees = callees
      .into_iter()
      .filter_map(|at| Some((at, ix.func(at).ok()?.steps())))
      .collect::<Vec<_>>();

   let [this, _, samplers, list_arg] = [0, 1, 2, 3].map(|n| ix.isa.arg(n).unwrap_or_default());
   let mut buffers = Vec::new();
   for (upload, steps) in &callees {
      for (at, _) in calls(steps) {
         let before = &steps[..at];
         if matches!(written(ix.isa, before, list_arg), Some(Op::Load { offset, .. }) if offset == list)
            && let Some(Op::Offset { offset, .. }) = written(ix.isa, before, this)
         {
            buffers.push((*upload, offset));
         }
      }
   }
   let (upload, buffer) = one("the pictures' buffer", &buffers)?;

   let pipeline = buffer + 8..buffer + BUFFER;
   let draws = callees
      .iter()
      .filter(|(at, steps)| {
         *at != upload
            && steps.iter().any(|step| {
               matches!(step.op, Op::Offset { offset, .. } | Op::Load { offset, .. }
                  if pipeline.contains(&offset))
            })
      })
      .collect::<Vec<_>>();
   let (draw, steps) = one("the pictures' draw", &draws)?;
   // `sharp`'s detour forwards five arguments.
   if crate::locate::stack_arity(ix, &ix.func(*draw)?) != Some(5) {
      return Err("the pictures' draw takes other than five arguments".to_owned());
   }

   let mut found = calls(steps)
      .filter(|&(_, callee)| {
         ix.func(callee).is_ok_and(|callee| {
            let head = callee.head(6);
            head.iter().any(|step| {
               matches!(step.op, Op::Load {
                  offset: SET_SAMPLERS,
                  size: 8,
                  ..
               })
            })
         })
      })
      .filter_map(|(at, _)| {
         match written(ix.isa, &steps[..at], samplers)? {
            Op::Offset { offset, .. } => usize::try_from(offset).ok(),
            _ => None,
         }
      })
      .collect::<Vec<_>>();
   found.sort_unstable();
   found.dedup();
   Ok(PictureDraw {
      draw: *draw,
      pictures,
      sampler: one("the renderer's sampler", &found)?,
   })
}

/// Each direct call in `steps`: its index and target.
fn calls(steps: &[Step]) -> impl Iterator<Item = (usize, usize)> + '_ {
   steps.iter().enumerate().filter_map(|(at, step)| {
      match step.op {
         Op::Call(target) => Some((at, target)),
         _ => None,
      }
   })
}

/// What last wrote `reg` in `steps`, through the registers it was copied from,
/// unless a call has changed it since.
fn written(isa: Isa, steps: &[Step], mut reg: Reg) -> Option<Op> {
   for step in steps.iter().rev() {
      if matches!(step.op, Op::Call(_)) && isa.caller_saved() & 1 << reg != 0 {
         return None;
      }
      if step.writes & 1 << reg == 0 {
         continue;
      }
      let Op::Move { src, .. } = step.op else {
         return Some(step.op);
      };
      reg = src;
   }
   None
}
