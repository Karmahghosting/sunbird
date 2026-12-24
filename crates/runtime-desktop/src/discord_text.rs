//! Discord's own text by its intl key, for plugins. Discord has tables only
//! for languages other than English, where it returns the English its caller
//! passes, and keeps the language it shows in thread-locals of its UI thread,
//! answering any other thread in English. So a lookup carries its English and,
//! from elsewhere, waits for that thread's next overlay.

use std::{
   collections::HashMap,
   sync::{
      LazyLock,
      Mutex,
      OnceLock,
      PoisonError,
      mpsc,
   },
   thread::{
      self,
      ThreadId,
   },
   time::{
      Duration,
      Instant,
   },
};

/// How long an answer stands, since the language can change.
const FRESH: Duration = Duration::from_secs(10);
/// How long a plugin waits for the UI thread, which a plugin call the UI
/// thread itself is waiting on never gets.
const WAIT: Duration = Duration::from_millis(500);
/// Discord may keep a key or English text it looked up, so each is kept for
/// good, and only this many of this size.
const MAX_KEYS: usize = 1024;
const MAX_KEY_LEN: usize = 128;
const MAX_ENGLISH_LEN: usize = 1024;

/// Keys waiting for the UI thread, answered in one go.
struct Asked {
   keys: Vec<Kept>,
   done: mpsc::Sender<Vec<String>>,
}

/// A key and its English, kept for good.
#[derive(Clone, Copy)]
struct Kept {
   key:     &'static str,
   english: &'static str,
}

/// Discord's text and when it gave it, `None` until it has.
type Known = Option<(String, Instant)>;

static UI_THREAD: OnceLock<ThreadId> = OnceLock::new();
static ASKED: Mutex<Vec<Asked>> = Mutex::new(Vec::new());
/// By key and English, since a plugin may ask for one key with another English.
static KNOWN: LazyLock<Mutex<HashMap<(&'static str, &'static str), Known>>> =
   LazyLock::new(|| Mutex::new(HashMap::new()));

/// Discord's text for each key of `asked` in the language it shows, the
/// English beside the key when Discord shows English, and for a key it hasn't
/// answered lately when its UI thread doesn't answer in time.
pub fn texts(asked: &[(String, String)]) -> Vec<String> {
   enum Slot {
      Answered(String),
      Ask(Kept),
   }
   let slots = {
      let mut known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
      asked
         .iter()
         .map(|(key, english)| {
            let shaped = (1..=MAX_KEY_LEN).contains(&key.len())
               && english.len() <= MAX_ENGLISH_LEN
               && key
                  .bytes()
                  .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_');
            if !shaped {
               return Slot::Answered(english.clone());
            }
            match known.get(&(key.as_str(), english.as_str())) {
               Some(Some((text, at))) if at.elapsed() < FRESH => Slot::Answered(text.clone()),
               None if known.len() >= MAX_KEYS => Slot::Answered(english.clone()),
               _ => {
                  let key = crate::gpui::intern_str(key);
                  let english = crate::gpui::intern_str(english);
                  known.entry((key, english)).or_default();
                  Slot::Ask(Kept { key, english })
               },
            }
         })
         .collect::<Vec<_>>()
   };
   let ask = slots
      .iter()
      .filter_map(|slot| {
         match slot {
            Slot::Ask(kept) => Some(*kept),
            Slot::Answered(_) => None,
         }
      })
      .collect::<Vec<_>>();
   let answers = if ask.is_empty() || UI_THREAD.get() == Some(&thread::current().id()) {
      ask.iter().map(|kept| look_up(*kept)).collect()
   } else {
      let (done, answer) = mpsc::channel();
      ASKED
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .push(Asked {
            keys: ask.clone(),
            done,
         });
      #[cfg(any(x86_desktop, target_os = "macos"))]
      crate::redraw::invalidate(&[crate::redraw::Target::Overlays]);
      crate::accessories::invalidate_discord_windows();
      answer
         .recv_timeout(WAIT)
         .unwrap_or_else(|_| ask.iter().map(|kept| kept.english.to_owned()).collect())
   };
   let mut answers = answers.into_iter();
   slots
      .into_iter()
      .map(|slot| {
         match slot {
            Slot::Answered(text) => text,
            Slot::Ask(kept) => answers.next().unwrap_or_else(|| kept.english.to_owned()),
         }
      })
      .collect()
}

/// Answers the lookups waiting for the UI thread, where the main window's
/// overlay draws.
pub fn deliver() {
   UI_THREAD.get_or_init(|| thread::current().id());
   let asked = std::mem::take(&mut *ASKED.lock().unwrap_or_else(PoisonError::into_inner));
   for Asked { keys, done } in asked {
      let _ = done.send(keys.into_iter().map(look_up).collect());
   }
}

fn look_up(Kept { key, english }: Kept) -> String {
   let text = crate::settings::translated(key, xxh64(key.as_bytes()), english)
      .filter(|text| !text.is_empty())
      .unwrap_or_else(|| english.to_owned());
   KNOWN
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .insert((key, english), Some((text.clone(), Instant::now())));
   text
}

/// `xxh64` with seed 0, which Discord looks its texts up by.
pub fn xxh64(bytes: &[u8]) -> u64 {
   const P1: u64 = 0x9E37_79B1_85EB_CA87;
   const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
   const P3: u64 = 0x1656_67B1_9E37_79F9;
   const P4: u64 = 0x85EB_CA77_C2B2_AE63;
   const P5: u64 = 0x27D4_EB2F_1656_67C5;
   let round = |acc: u64, lane: u64| {
      acc.wrapping_add(lane.wrapping_mul(P2))
         .rotate_left(31)
         .wrapping_mul(P1)
   };
   let merge = |acc: u64, lane: u64| (acc ^ round(0, lane)).wrapping_mul(P1).wrapping_add(P4);
   let word = |at: &[u8]| u64::from_le_bytes(at[..8].try_into().unwrap_or_default());
   let (stripes, tail) = bytes.as_chunks::<32>();
   let mut hash = if bytes.len() >= 32 {
      let mut lanes = [P1.wrapping_add(P2), P2, 0, P1.wrapping_neg()];
      for stripe in stripes {
         for (lane, at) in lanes.iter_mut().zip(stripe.as_chunks::<8>().0) {
            *lane = round(*lane, word(at));
         }
      }
      let [a, b, c, d] = lanes;
      let joined = a
         .rotate_left(1)
         .wrapping_add(b.rotate_left(7))
         .wrapping_add(c.rotate_left(12))
         .wrapping_add(d.rotate_left(18));
      lanes.into_iter().fold(joined, merge)
   } else {
      P5
   };
   hash = hash.wrapping_add(bytes.len() as u64);
   let mut rest = tail;
   while rest.len() >= 8 {
      hash = (hash ^ round(0, word(rest)))
         .rotate_left(27)
         .wrapping_mul(P1)
         .wrapping_add(P4);
      rest = &rest[8..];
   }
   if let Some(at) = rest.get(..4) {
      let half = u64::from(u32::from_le_bytes(at.try_into().unwrap_or_default()));
      hash = (hash ^ half.wrapping_mul(P1))
         .rotate_left(23)
         .wrapping_mul(P2)
         .wrapping_add(P3);
      rest = &rest[4..];
   }
   for &byte in rest {
      hash = (hash ^ u64::from(byte).wrapping_mul(P5))
         .rotate_left(11)
         .wrapping_mul(P1);
   }
   hash ^= hash >> 33;
   hash = hash.wrapping_mul(P2);
   hash ^= hash >> 29;
   hash = hash.wrapping_mul(P3);
   hash ^ (hash >> 32)
}

#[cfg(test)]
mod tests {
   #[test]
   fn xxh64_matches_discords_keys() {
      assert_eq!(super::xxh64(b"MARK_AS_READ"), 0xF014_962C_716C_A47B);
      assert_eq!(
         super::xxh64(b"MESSAGE_EDITED_TIMESTAMP_A11Y_LABEL"),
         0x52FC_16DA_15CE_3C08
      );
   }
}
