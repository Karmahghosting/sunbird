//! Colour swaps across every UI batch, for `phoenix.ui.remapColors`.
//!
//! Only values the host reads as colours change: the colour props, the
//! `colors` of a gradient, a shadow's `color`, a blur's `tint` and `fallback`,
//! a scroll fade's `color`, and a text span's `color` and `bg`. Offsets,
//! radii, angles and stops are never touched, even when their number matches
//! a colour in the map.

use std::collections::HashMap;

use phoenix_wire::{
   Key,
   Value,
};

use crate::{
   Op,
   Prop,
   prop,
};

/// Colours to swap.
///
/// `exact` matches a whole 32-bit ARGB value. `rgb` matches the low 24 bits
/// and keeps the colour's own alpha, so one entry covers every translucent
/// overlay Discord builds from the same grey.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ColorMap {
   pub exact: HashMap<u32, u32>,
   pub rgb:   HashMap<u32, u32>,
}

impl ColorMap {
   #[must_use]
   pub fn is_empty(&self) -> bool {
      self.exact.is_empty() && self.rgb.is_empty()
   }

   /// `other`'s entries on top of these.
   pub fn extend(&mut self, other: &Self) {
      self.exact.extend(&other.exact);
      self.rgb.extend(&other.rgb);
   }

   /// What `argb` becomes, or `None` to leave it.
   #[must_use]
   pub fn get(&self, argb: u32) -> Option<u32> {
      if let Some(new) = self.exact.get(&argb) {
         return Some(*new);
      }
      self
         .rgb
         .get(&(argb & 0x00FF_FFFF))
         .map(|rgb| (argb & 0xFF00_0000) | (rgb & 0x00FF_FFFF))
   }
}

/// Props whose value is one colour.
const SCALAR: [Prop; 19] = [
   Prop::COLOR,
   prop!("background"),
   Prop::TINT,
   prop!("borderColor"),
   prop!("activeBackground"),
   prop!("activeBorderColor"),
   prop!("placeholderColor"),
   prop!("scrimColor"),
   prop!("handleColor"),
   prop!("navScrimColor"),
   prop!("selectionColor"),
   prop!("elevationColor"),
   prop!("focusBorderColor"),
   prop!("thumbTint"),
   prop!("minTrackTint"),
   prop!("maxTrackTint"),
   prop!("track"),
   prop!("bg"),
   prop!("bgBorder"),
];

/// Props holding a list of colours, or an object whose `colors` are.
const GRADIENTS: [Prop; 3] = [
   prop!("backgroundGradient"),
   prop!("activeBackgroundGradient"),
   prop!("textGradient"),
];

/// Objects with their colour under `color`, alone or in a list of them.
const SHADOWS: [Prop; 6] = [
   prop!("shadow"),
   prop!("activeShadow"),
   prop!("textShadow"),
   prop!("bgShadow"),
   prop!("swipeShadow"),
   prop!("scrollFade"),
];

/// Objects with colours under `tint` and `fallback`.
const BLURS: [Prop; 2] = [prop!("blur"), prop!("activeBlur")];

/// Lists of text pieces with colours under `color` and `bg`.
const SPANS: [Prop; 2] = [prop!("spans"), prop!("valueSpans")];

const COLOR: Key = Prop::COLOR.key();
const COLORS: Key = prop!("colors").key();
const TINT: Key = Prop::TINT.key();
const FALLBACK: Key = prop!("fallback").key();
const BG: Key = prop!("bg").key();

/// Swaps colours in every prop `ops` create or update. Returns whether any
/// changed.
pub fn recolor(ops: &mut [Op], map: &ColorMap) -> bool {
   if map.is_empty() {
      return false;
   }
   let mut changed = false;
   for op in ops {
      let (Op::Create { props, .. } | Op::Update { props, .. }) = op else {
         continue;
      };
      for (key, value) in props.iter_mut() {
         changed |= recolor_prop(*key, value, map);
      }
   }
   changed
}

fn recolor_prop(key: Prop, value: &mut Value, map: &ColorMap) -> bool {
   if SCALAR.contains(&key) {
      return swap(value, map);
   }
   if GRADIENTS.contains(&key) {
      return match value {
         Value::Arr(_) => swap_all(value, map),
         Value::Obj(_) => fields(value, &[COLORS], map, swap_all),
         _ => false,
      };
   }
   if SHADOWS.contains(&key) {
      return each_object(value, &[COLOR], map);
   }
   if BLURS.contains(&key) {
      return each_object(value, &[TINT, FALLBACK], map);
   }
   if SPANS.contains(&key) {
      return each_object(value, &[COLOR, BG], map);
   }
   false
}

/// Swaps one colour value. Colours travel as `I32` bit patterns or as
/// non-negative `I64`s, and keep their type.
fn swap(value: &mut Value, map: &ColorMap) -> bool {
   let new = match value {
      Value::I32(bits) => {
         map.get(bits.cast_unsigned())
            .map(|new| Value::I32(new.cast_signed()))
      },
      Value::I64(wide) => {
         u32::try_from(*wide)
            .ok()
            .and_then(|bits| map.get(bits))
            .map(|new| Value::I64(i64::from(new)))
      },
      _ => None,
   };
   match new {
      Some(new) if new != *value => {
         *value = new;
         true
      },
      _ => false,
   }
}

fn swap_all(value: &mut Value, map: &ColorMap) -> bool {
   let Value::Arr(items) = value else {
      return false;
   };
   let mut changed = false;
   for item in items {
      changed |= swap(item, map);
   }
   changed
}

/// Applies `each` to the `wanted` fields of an object.
fn fields(
   value: &mut Value,
   wanted: &[Key],
   map: &ColorMap,
   each: fn(&mut Value, &ColorMap) -> bool,
) -> bool {
   let Value::Obj(entries) = value else {
      return false;
   };
   let mut changed = false;
   for (key, field) in entries {
      if wanted.contains(key) {
         changed |= each(field, map);
      }
   }
   changed
}

/// Swaps the `wanted` colour fields of an object, or of every object in a
/// list.
fn each_object(value: &mut Value, wanted: &[Key], map: &ColorMap) -> bool {
   match value {
      Value::Obj(_) => fields(value, wanted, map, swap),
      Value::Arr(items) => {
         let mut changed = false;
         for item in items {
            changed |= fields(item, wanted, map, swap);
         }
         changed
      },
      _ => false,
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::ViewKind;

   const BASE: u32 = 0xFF12_1214;
   const OURS: u32 = 0xFF0F_0F11;

   fn map() -> ColorMap {
      ColorMap {
         exact: HashMap::from([(BASE, OURS)]),
         rgb:   HashMap::from([(0x0097_979F, 0x00A0_A0B0), (0x0000_0000, 0x0011_1111)]),
      }
   }

   fn create(props: Vec<(Prop, Value)>) -> Vec<Op> {
      vec![Op::Create {
         id: 1,
         kind: ViewKind::View,
         props,
      }]
   }

   fn props(ops: &[Op]) -> &[(Prop, Value)] {
      match &ops[0] {
         Op::Create { props, .. } | Op::Update { props, .. } => props,
         _ => unreachable!(),
      }
   }

   #[test]
   fn swaps_scalar_colours_and_keeps_their_type() {
      let mut ops = create(vec![
         (prop!("background"), Value::I64(i64::from(BASE))),
         (Prop::COLOR, Value::I32(BASE.cast_signed())),
      ]);
      assert!(recolor(&mut ops, &map()));
      assert_eq!(props(&ops), [
         (prop!("background"), Value::I64(i64::from(OURS))),
         (Prop::COLOR, Value::I32(OURS.cast_signed())),
      ]);
   }

   #[test]
   fn rgb_entries_keep_alpha() {
      let mut ops = create(vec![(prop!("background"), Value::I32(0x1497_979F))]);
      assert!(recolor(&mut ops, &map()));
      assert_eq!(props(&ops), [(
         prop!("background"),
         Value::I32(0x14A0_A0B0)
      )]);
   }

   #[test]
   fn gradients_in_both_forms() {
      let mut ops = create(vec![
         (
            prop!("backgroundGradient"),
            Value::Arr(vec![Value::I64(i64::from(BASE)), Value::I32(0x0012_1214)]),
         ),
         (
            prop!("activeBackgroundGradient"),
            Value::Obj(vec![
               (prop!("angle").key(), Value::F64(180.0)),
               (COLORS, Value::Arr(vec![Value::I64(i64::from(BASE))])),
               (prop!("positions").key(), Value::Arr(vec![Value::F64(0.0)])),
            ]),
         ),
      ]);
      assert!(recolor(&mut ops, &map()));
      let Value::Arr(stops) = &props(&ops)[0].1 else {
         panic!("not a list");
      };
      assert_eq!(stops[0], Value::I64(i64::from(OURS)));
      // Same RGB, different alpha: only exact entries match it.
      assert_eq!(stops[1], Value::I32(0x0012_1214));
      let Value::Obj(object) = &props(&ops)[1].1 else {
         panic!("not an object");
      };
      assert_eq!(object[0].1, Value::F64(180.0));
      assert_eq!(object[1].1, Value::Arr(vec![Value::I64(i64::from(OURS))]));
   }

   #[test]
   fn leaves_numbers_that_are_not_colours() {
      // The rgb entry for black would turn a zero offset into a colour.
      let shadow = Value::Obj(vec![
         (COLOR, Value::I64(i64::from(BASE))),
         (prop!("offsetX").key(), Value::I32(0)),
         (prop!("radius").key(), Value::F64(8.0)),
      ]);
      let mut ops = create(vec![
         (prop!("shadow"), shadow),
         (prop!("width"), Value::I32(0)),
         (prop!("translateX"), Value::I32(0)),
      ]);
      assert!(recolor(&mut ops, &map()));
      let Value::Obj(object) = &props(&ops)[0].1 else {
         panic!("not an object");
      };
      assert_eq!(object[0].1, Value::I64(i64::from(OURS)));
      assert_eq!(object[1].1, Value::I32(0));
      assert_eq!(props(&ops)[1].1, Value::I32(0));
      assert_eq!(props(&ops)[2].1, Value::I32(0));
   }

   #[test]
   fn blurs_spans_and_scroll_fades() {
      let mut ops = create(vec![
         (
            prop!("blur"),
            Value::Obj(vec![
               (TINT, Value::I64(i64::from(BASE))),
               (FALLBACK, Value::I32(0x1F97_979F)),
               (prop!("amount").key(), Value::F64(0.25)),
            ]),
         ),
         (
            prop!("spans"),
            Value::Arr(vec![Value::Obj(vec![
               (Prop::TEXT.key(), Value::Str("hi".to_owned())),
               (COLOR, Value::I64(i64::from(BASE))),
               (BG, Value::I32(0x3397_979F)),
            ])]),
         ),
         (
            prop!("scrollFade"),
            Value::Arr(vec![Value::Obj(vec![(COLOR, Value::I64(i64::from(BASE)))])]),
         ),
      ]);
      assert!(recolor(&mut ops, &map()));
      let found = props(&ops);
      assert_eq!(
         found[0].1,
         Value::Obj(vec![
            (TINT, Value::I64(i64::from(OURS))),
            (FALLBACK, Value::I32(0x1FA0_A0B0)),
            (prop!("amount").key(), Value::F64(0.25)),
         ])
      );
      assert_eq!(
         found[1].1,
         Value::Arr(vec![Value::Obj(vec![
            (Prop::TEXT.key(), Value::Str("hi".to_owned())),
            (COLOR, Value::I64(i64::from(OURS))),
            (BG, Value::I32(0x33A0_A0B0)),
         ])])
      );
      assert_eq!(
         found[2].1,
         Value::Arr(vec![Value::Obj(vec![(COLOR, Value::I64(i64::from(OURS)))])])
      );
   }

   #[test]
   fn reports_no_change_when_nothing_matches() {
      let mut ops = create(vec![(prop!("background"), Value::I32(0x7FFF_0000))]);
      assert!(!recolor(&mut ops, &map()));
      assert!(!recolor(&mut ops, &ColorMap::default()));
   }

   #[test]
   fn later_maps_win() {
      let mut first = map();
      first.extend(&ColorMap {
         exact: HashMap::from([(BASE, 0xFF00_0000)]),
         rgb:   HashMap::new(),
      });
      assert_eq!(first.get(BASE), Some(0xFF00_0000));
   }
}
