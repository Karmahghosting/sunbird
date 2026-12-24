//! Message timestamps in formats a plugin sets, in a subset of `moment.js`
//! tokens, which `CustomTimestamps` users already write theirs in.

use crate::markup::{
   DAYS,
   MONTHS,
   civil,
};

/// Longest first, so `MMMM` never reads as `MM` twice.
const TOKENS: [&str; 20] = [
   "YYYY", "MMMM", "dddd", "MMM", "ddd", "YY", "MM", "DD", "HH", "hh", "mm", "ss", "M", "D", "H",
   "h", "m", "s", "A", "a",
];

#[derive(Clone, Debug, PartialEq, Eq)]
enum Piece {
   Text(String),
   Token(&'static str),
}

/// A parsed format, like `[Today at] HH:mm:ss`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pattern(Vec<Piece>);

impl Pattern {
   /// Characters a format may have. Every token writes at most nine bytes, so
   /// what one draws stays short.
   pub const MAX: usize = 128;

   /// `format`, or why it can't be one.
   pub fn parse(format: &str) -> Result<Self, String> {
      if format.chars().count() > Self::MAX {
         return Err(format!(
            "a timestamp format is over {} characters",
            Self::MAX
         ));
      }
      let mut pieces = Vec::new();
      let mut text = String::new();
      let mut rest = format;
      while let Some(c) = rest.chars().next() {
         if let Some(inside) = rest.strip_prefix('[') {
            let (literal, after) = inside
               .split_once(']')
               .ok_or_else(|| format!("unclosed [ in the timestamp format {format:?}"))?;
            text.push_str(literal);
            rest = after;
         } else if let Some(token) = TOKENS.into_iter().find(|token| rest.starts_with(token)) {
            if !text.is_empty() {
               pieces.push(Piece::Text(std::mem::take(&mut text)));
            }
            pieces.push(Piece::Token(token));
            rest = &rest[token.len()..];
         } else {
            text.push(c);
            rest = &rest[c.len_utf8()..];
         }
      }
      if !text.is_empty() {
         pieces.push(Piece::Text(text));
      }
      Ok(Self(pieces))
   }

   /// `local`, seconds since the epoch already moved to local time.
   fn render(&self, local: i64) -> String {
      let days = local.div_euclid(86_400);
      let of_day = local.rem_euclid(86_400);
      let (year, month, day) = civil(days);
      #[expect(clippy::cast_possible_truncation, reason = "0 to 6")]
      let weekday = DAYS[days.rem_euclid(7) as usize];
      let month_name = MONTHS[month - 1];
      let (hour, minute, second) = (of_day / 3600, of_day / 60 % 60, of_day % 60);
      let hour12 = if hour % 12 == 0 { 12 } else { hour % 12 };
      let half = if hour < 12 { "AM" } else { "PM" };
      self
         .0
         .iter()
         .map(|piece| {
            match piece {
               Piece::Text(text) => text.clone(),
               Piece::Token(token) => {
                  match *token {
                     "YYYY" => year.to_string(),
                     "YY" => format!("{:02}", year.rem_euclid(100)),
                     "MMMM" => month_name.to_owned(),
                     "MMM" => month_name[..3].to_owned(),
                     "MM" => format!("{month:02}"),
                     "M" => month.to_string(),
                     "DD" => format!("{day:02}"),
                     "D" => day.to_string(),
                     "dddd" => weekday.to_owned(),
                     "ddd" => weekday[..3].to_owned(),
                     "HH" => format!("{hour:02}"),
                     "H" => hour.to_string(),
                     "hh" => format!("{hour12:02}"),
                     "h" => hour12.to_string(),
                     "mm" => format!("{minute:02}"),
                     "m" => minute.to_string(),
                     "ss" => format!("{second:02}"),
                     "s" => second.to_string(),
                     "A" => half.to_owned(),
                     _ => half.to_lowercase(),
                  }
               },
            }
         })
         .collect()
   }
}

/// How a plugin writes message timestamps. `None` keeps Discord's own text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Timestamps {
   /// The header over a message sent today.
   pub same_day: Option<Pattern>,
   pub last_day: Option<Pattern>,
   /// Any other day, later ones included.
   pub older:    Option<Pattern>,
   /// The full date on hovering the time.
   pub tooltip:  Option<Pattern>,
}

impl Timestamps {
   /// The header of a message sent at `secs`, read on `now`'s local day.
   /// `offset` gives seconds east of UTC at a moment, so daylight saving time
   /// counts on both days.
   #[must_use]
   pub fn header(&self, secs: i64, now: i64, offset: impl Fn(i64) -> i64) -> Option<String> {
      let local = secs.saturating_add(offset(secs));
      let today = now.saturating_add(offset(now)).div_euclid(86_400);
      let pattern = match today - local.div_euclid(86_400) {
         0 => &self.same_day,
         1 => &self.last_day,
         _ => &self.older,
      };
      Some(pattern.as_ref()?.render(local))
   }

   #[must_use]
   pub fn tooltip(&self, secs: i64, offset: impl Fn(i64) -> i64) -> Option<String> {
      Some(
         self
            .tooltip
            .as_ref()?
            .render(secs.saturating_add(offset(secs))),
      )
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   /// 2025-12-06 05:46:40 UTC, a Saturday.
   const AT: i64 = 1_765_000_000;

   fn render(format: &str, secs: i64) -> String {
      Pattern::parse(format).unwrap().render(secs)
   }

   #[test]
   fn tokens_write_the_date_and_time() {
      assert_eq!(
         render("dddd, MMMM D, YYYY h:mm:ss A", AT),
         "Saturday, December 6, 2025 5:46:40 AM"
      );
      assert_eq!(
         render("ddd DD.MM.YY HH:mm:ss a", AT),
         "Sat 06.12.25 05:46:40 am"
      );
      assert_eq!(
         render("MMM M H m s hh", AT + 12 * 3600),
         "Dec 12 17 46 40 05"
      );
      assert_eq!(render("h A", AT - 5 * 3600 - 2800), "12 AM");
   }

   #[test]
   fn brackets_and_other_characters_stay_as_written() {
      assert_eq!(render("[Today at] HH:mm", AT), "Today at 05:46");
      assert_eq!(render("[]x · ü", AT), "x · ü");
      assert!(Pattern::parse("[Today at HH:mm").is_err());
      assert!(Pattern::parse(&"Y".repeat(Pattern::MAX + 1)).is_err());
   }

   #[test]
   fn the_header_follows_the_local_day() {
      let times = Timestamps {
         same_day: Some(Pattern::parse("[today] HH:mm:ss").unwrap()),
         last_day: Some(Pattern::parse("[yesterday]").unwrap()),
         older:    None,
         tooltip:  Some(Pattern::parse("YYYY").unwrap()),
      };
      let utc = |_| 0;
      assert_eq!(
         times.header(AT, AT + 60, utc).as_deref(),
         Some("today 05:46:40")
      );
      assert_eq!(
         times.header(AT, AT + 86_400, utc).as_deref(),
         Some("yesterday")
      );
      assert_eq!(times.header(AT, AT + 3 * 86_400, utc), None);
      // Six hours west, 05:46 UTC is still the day before, until 06:00.
      let west = |_| -6 * 3600;
      assert_eq!(
         times.header(AT, AT + 60, west).as_deref(),
         Some("today 23:46:40")
      );
      assert_eq!(
         times.header(AT, AT + 3600, west).as_deref(),
         Some("yesterday")
      );
      assert_eq!(times.tooltip(AT, utc).as_deref(), Some("2025"));
   }
}
