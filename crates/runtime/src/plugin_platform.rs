//! The host targets declared in a plugin manifest or catalog entry.

use std::env::consts::{
   ARCH,
   OS,
};

use crate::{
   Platform,
   platform,
};

#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
#[serde(untagged)]
pub enum PluginPlatform {
   /// Older plugins omit the field and can run everywhere.
   #[default]
   #[serde(skip)]
   All,
   One(String),
   AnyOf(Vec<String>),
}

pub fn host() -> (&'static str, &'static str) {
   platform().map_or((OS, ARCH), <dyn Platform>::host)
}

impl PluginPlatform {
   #[must_use]
   pub fn supported(&self) -> bool {
      let (os, arch) = host();
      self.matches(os, arch, false)
   }

   /// Android lists uncertain targets for manual installation. Running a plugin
   /// and updating it automatically still require a positive match.
   #[must_use]
   pub fn catalog_candidate(&self) -> bool {
      let (os, arch) = host();
      self.matches(os, arch, os == "android")
   }

   fn matches(&self, os: &str, arch: &str, unknown: bool) -> bool {
      let matches = |target: &str| {
         let (system, cpu) = target
            .split_once('-')
            .map_or((target, None), |(os, cpu)| (os, Some(cpu)));
         if system != os {
            return match system {
               "mobile" if cpu.is_none() => matches!(os, "android" | "ios"),
               "desktop" if cpu.is_none() => matches!(os, "windows" | "linux" | "macos"),
               "android" | "ios" | "windows" | "linux" | "macos" => false,
               _ => unknown,
            };
         }
         cpu.is_none_or(|cpu| {
            match cpu {
               "x86" => matches!(arch, "x86" | "x86_64"),
               "arm" => matches!(arch, "arm" | "aarch64"),
               "arm64" | "aarch64" => arch == "aarch64",
               "armv7" => arch == "arm",
               "i686" => arch == "x86",
               "x86_64" => arch == "x86_64",
               _ => unknown,
            }
         })
      };
      match self {
         Self::All => true,
         Self::One(target) => matches(target),
         Self::AnyOf(targets) => {
            (targets.is_empty() && unknown) || targets.iter().any(|target| matches(target))
         },
      }
   }

   pub(crate) const fn unrestricted(&self) -> bool {
      matches!(self, Self::All)
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn android_catalog_only_excludes_known_mismatches() {
      let missing: crate::update::Listed =
         serde_json::from_str(r#"{"name":"legacy","description":""}"#).unwrap();
      assert!(missing.platform.matches("android", "aarch64", true));
      for (json, arm64, armv7, runs_on_arm64) in [
         (r#""mobile""#, true, true, true),
         (r#""android""#, true, true, true),
         (r#""android-arm""#, true, true, true),
         (r#""android-arm64""#, true, false, true),
         (r#""android-aarch64""#, true, false, true),
         (r#""android-armv7""#, false, true, false),
         (r#""android-x86""#, false, false, false),
         (r#""macos-arm64""#, false, false, false),
         (r#"["desktop","ios"]"#, false, false, false),
         (r#"["windows","android"]"#, true, true, true),
         (r#"["linux","future"]"#, true, true, false),
         (r#""android-future""#, true, true, false),
         (r#""armv7""#, true, true, false),
         ("[]", true, true, false),
      ] {
         let target: PluginPlatform = serde_json::from_str(json).unwrap();
         assert_eq!(target.matches("android", "aarch64", true), arm64, "{json}");
         assert_eq!(target.matches("android", "arm", true), armv7, "{json}");
         assert_eq!(
            target.matches("android", "aarch64", false),
            runs_on_arm64,
            "{json}"
         );
      }
   }

   #[test]
   fn family_os_and_cpu_match_the_client_process() {
      for (target, os, arch, expected) in [
         ("mobile", "ios", "aarch64", true),
         ("desktop", "android", "aarch64", false),
         ("desktop", "macos", "x86_64", true),
         ("android", "android", "arm", true),
         ("linux-x86", "linux", "x86_64", true),
         ("linux-arm", "linux", "aarch64", true),
         ("linux-arm64", "linux", "x86_64", false),
         ("linux-x86_64", "windows", "x86_64", false),
         ("android-armv7", "android", "aarch64", false),
         ("linux arm", "linux", "aarch64", false),
         ("unknown", "windows", "x86_64", false),
      ] {
         assert_eq!(
            PluginPlatform::One(target.into()).matches(os, arch, false),
            expected,
            "{target}"
         );
      }
      let header = crate::Header::from("// @platform android,linux-x86_64");
      assert!(header.platform.matches("android", "aarch64", false));
      assert!(header.platform.matches("linux", "x86_64", false));
      assert!(!header.platform.matches("linux", "aarch64", false));
      assert!(crate::Header::from("").platform.supported());
      assert!(!crate::Header::from("// @platform").platform.supported());
   }
}
