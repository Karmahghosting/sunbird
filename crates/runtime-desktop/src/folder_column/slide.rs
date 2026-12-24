//! A single transition for the column, independent of the number of open
//! folders. No folder rows, account data or UI objects survive a frame.

const DURATION_MS: u16 = 200;

#[derive(Clone, Copy, Default)]
pub(crate) struct Slide {
   opening: bool,
   from:    u16,
   start:   u64,
}

impl Slide {
   fn position(self, now: u64) -> u16 {
      let elapsed = u16::try_from(now.saturating_sub(self.start)).unwrap_or(u16::MAX);
      if self.opening {
         self.from.saturating_add(elapsed).min(DURATION_MS)
      } else {
         self.from.saturating_sub(elapsed)
      }
   }

   pub(crate) fn sample(&mut self, now: u64, open: bool, animate: bool) -> f32 {
      if !animate {
         self.opening = open;
         self.from = if open { DURATION_MS } else { 0 };
         self.start = now;
      } else if open != self.opening {
         // Reverse at the current width, even on a second click mid-slide.
         self.from = self.position(now);
         self.start = now;
         self.opening = open;
      }
      f32::from(self.position(now)) / f32::from(DURATION_MS)
   }
}

#[cfg(test)]
mod tests {
   use super::Slide;

   #[test]
   fn opens_once_and_closes_without_retaining_entries() {
      let mut slide = Slide::default();
      assert_eq!(slide.sample(100, false, true), 0.0);
      assert_eq!(slide.sample(200, true, true), 0.0);
      assert_eq!(slide.sample(300, true, true), 0.5);
      assert_eq!(slide.sample(400, true, true), 1.0);
      assert_eq!(slide.sample(500, true, true), 1.0);
      assert_eq!(slide.sample(500, false, true), 1.0);
      assert_eq!(slide.sample(600, false, true), 0.5);
      assert_eq!(slide.sample(700, false, true), 0.0);
   }

   #[test]
   fn rapid_changes_reverse_continuously_and_disabling_snaps_to_target() {
      let mut slide = Slide::default();
      slide.sample(50, true, true);
      assert_eq!(slide.sample(150, false, true), 0.5);
      assert_eq!(slide.sample(200, true, true), 0.25);
      assert_eq!(slide.sample(201, true, false), 1.0);
      assert_eq!(slide.sample(202, true, true), 1.0);
      assert_eq!(slide.sample(203, false, false), 0.0);
      assert_eq!(slide.sample(u64::MAX, false, true), 0.0);
   }
}
