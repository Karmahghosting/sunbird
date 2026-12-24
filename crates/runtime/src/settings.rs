//! The same defaults, saved choices and write checks for JS and wasm.

use crate::{
   Chosen,
   Control,
   ShortcutSpec,
};

pub fn color(text: &str) -> Option<String> {
   let digits = text.strip_prefix('#')?;
   (digits.len() == 6 && digits.bytes().all(|byte| byte.is_ascii_hexdigit()))
      .then(|| text.to_ascii_lowercase())
}

fn picks(options: &[crate::Choice], selected: &[String]) -> Vec<String> {
   options
      .iter()
      .filter(|choice| selected.contains(&choice.value))
      .map(|choice| choice.value.clone())
      .collect()
}

impl Control {
   pub(crate) fn multiselect(options: Vec<crate::Choice>, default: &[String]) -> Self {
      let chosen = picks(&options, default);
      Self::Multi { options, chosen }
   }

   pub(crate) fn slider(value: f64, min: f64, max: f64, step: f64) -> Option<Self> {
      (value.is_finite()
         && min < max
         && (max - min).is_finite()
         && step.is_finite()
         && step > 0.0
         && step <= max - min)
         .then(|| {
            Self::Slider {
               value: value.clamp(min, max),
               min,
               max,
               step,
            }
         })
   }

   pub(crate) fn accept(&self, value: Chosen) -> Option<Chosen> {
      match (self, value) {
         (Self::Switch(_), value @ Chosen::Switch(_))
         | (Self::Text(_) | Self::Secret(_), value @ Chosen::Text(_)) => Some(value),
         (Self::Number(_), Chosen::Number(number)) if number.is_finite() => {
            Some(Chosen::Number(number))
         },
         (Self::Slider { min, max, .. }, Chosen::Number(number)) if number.is_finite() => {
            Some(Chosen::Number(number.clamp(*min, *max)))
         },
         (Self::Color(_), Chosen::Text(text)) => color(&text).map(Chosen::Text),
         (Self::Select { options, .. }, Chosen::Text(text))
            if options.iter().any(|choice| choice.value == text) =>
         {
            Some(Chosen::Text(text))
         },
         (Self::Multi { options, .. }, Chosen::List(list)) => {
            Some(Chosen::List(picks(options, &list)))
         },
         (Self::Shortcut { .. }, Chosen::Text(text)) => {
            ShortcutSpec::parse(&text).map(|keys| Chosen::Text(keys.label()))
         },
         _ => None,
      }
   }

   /// A declared default with the saved choice applied, if it still fits.
   pub(crate) fn current(&self, saved: Option<&Chosen>) -> Self {
      match (self, saved.and_then(|value| self.accept(value.clone()))) {
         (Self::Switch(_), Some(Chosen::Switch(on))) => Self::Switch(on),
         (Self::Text(_), Some(Chosen::Text(text))) => Self::Text(text),
         (Self::Secret(_), Some(Chosen::Text(text))) => Self::Secret(text),
         (Self::Color(_), Some(Chosen::Text(text))) => Self::Color(text),
         (Self::Number(_), Some(Chosen::Number(number))) => Self::Number(number),
         (Self::Slider { min, max, step, .. }, Some(Chosen::Number(value))) => {
            Self::Slider {
               value,
               min: *min,
               max: *max,
               step: *step,
            }
         },
         (Self::Select { options, .. }, Some(Chosen::Text(chosen))) => {
            Self::Select {
               options: options.clone(),
               chosen,
            }
         },
         (Self::Multi { options, .. }, Some(Chosen::List(chosen))) => {
            Self::Multi {
               options: options.clone(),
               chosen,
            }
         },
         _ => self.clone(),
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn sliders_clamp_without_quantizing_stored_values() {
      let slider = Control::slider(-1.0, 1.0, 50.0, 0.5).unwrap();
      assert_eq!(slider, Control::Slider {
         value: 1.0,
         min:   1.0,
         max:   50.0,
         step:  0.5,
      });
      for (input, expected) in [(-1.0, 1.0), (0.0, 1.0), (3.125, 3.125), (55.0, 50.0)] {
         assert_eq!(
            slider.accept(Chosen::Number(input)),
            Some(Chosen::Number(expected))
         );
      }
      for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
         assert!(slider.accept(Chosen::Number(invalid)).is_none());
         assert!(Control::slider(invalid, 1.0, 50.0, 0.5).is_none());
         assert!(Control::slider(1.0, 1.0, invalid, 0.5).is_none());
         assert!(Control::slider(1.0, 1.0, 50.0, invalid).is_none());
      }
      assert!(Control::slider(1.0, 2.0, 1.0, 0.5).is_none());
      assert!(Control::slider(1.0, 1.0, 2.0, 0.0).is_none());
   }

   #[test]
   fn colors_need_six_hex_digits() {
      let swatch = Control::Color("#001122".into());
      assert_eq!(swatch.current(Some(&Chosen::Text("#123".into()))), swatch);
      assert_eq!(color("#FeA000").as_deref(), Some("#fea000"));
      for text in ["ffaabb", "#123", "#abcdef09", "#+12345", "#12xx44", "#ééé"] {
         assert!(color(text).is_none());
      }
   }
}
