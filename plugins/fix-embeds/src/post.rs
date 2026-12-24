use crate::{
   InstagramMirror,
   Options,
   Rules,
   bare_host,
   clean_host,
   rewrite_host,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Site {
   Twitter,
   Instagram,
   Tiktok,
   Custom,
}

pub struct Post {
   pub site:     Site,
   key:          String,
   pub page:     String,
   pub fallback: Option<String>,
}

impl Post {
   pub fn of(link: &str, options: &Options, rules: &Rules) -> Option<Self> {
      let Parts { host, rest } = Parts::of(link)?;
      let host = host.to_ascii_lowercase();
      let (site, mirror) = rewrite_host(&host, options, rules)?;
      // Only the domain comes from settings. A pasted URL can still have
      // credentials, a query or a fragment after clean_host.
      if !plain_host(&mirror) {
         return None;
      }
      let path = rest.split('?').next().unwrap_or_default();
      let segments = path
         .split('/')
         .filter(|segment| !segment.is_empty())
         .collect::<Vec<_>>();
      if site == Site::Twitter {
         let [user, "status" | "statuses", id, ..] = segments[..] else {
            return None;
         };
         return (name(user) && number(id)).then(|| {
            Self {
               site,
               key: id.to_owned(),
               page: format!("https://{mirror}/{user}/status/{id}"),
               fallback: None,
            }
         });
      }
      if site == Site::Instagram {
         let (kind, code) = match segments[..] {
            [kind, code] | [_, kind, code] => (kind, code),
            _ => return None,
         };
         let kind = match kind {
            "p" | "tv" => kind,
            "reel" | "reels" => "reel",
            _ => return None,
         };
         // The other mirrors keep their tags for Discord's own crawler, or
         // send everyone else on to pages of their own.
         let custom = clean_host(&options.custom_instagram_domain);
         let mirror = if custom.is_empty() {
            InstagramMirror::Kirkstagram.as_str()
         } else {
            custom
         };
         return name(code).then(|| {
            Self {
               site,
               key: code.to_owned(),
               page: format!("https://{mirror}/{kind}/{code}/"),
               fallback: Some(format!("https://www.instagram.com/{kind}/{code}/")),
            }
         });
      }
      if site == Site::Tiktok {
         let (key, path) = match segments[..] {
            [user, kind @ ("video" | "photo"), id]
               if user.strip_prefix('@').is_some_and(name) && number(id) =>
            {
               (id, format!("{user}/{kind}/{id}"))
            },
            ["t", code] if name(code) => (code, format!("t/{code}")),
            [code] if name(code) && host.starts_with('v') => (code, code.to_owned()),
            _ => return None,
         };
         return Some(Self {
            site,
            key: key.to_owned(),
            page: format!("https://{mirror}/{path}"),
            fallback: None,
         });
      }
      (!segments.is_empty()).then(|| {
         Self {
            site,
            key: format!("{}{rest}", bare_host(&host)),
            page: format!("https://{mirror}{rest}"),
            fallback: None,
         }
      })
   }

   pub fn same(&self, other: &Self) -> bool {
      self.site == other.site && self.key == other.key
   }

   pub fn media(&self, url: &str, page: &str) -> Option<String> {
      let from = Parts::of(page)?.host;
      let url = if url.starts_with('/') && !url.starts_with("//") {
         format!("https://{from}{url}")
      } else {
         url.to_owned()
      };
      // The cache keeps both the original and proxy URLs for every embed.
      if url.len() > 8192 || !url.starts_with("https://") {
         return None;
      }
      let host = Parts::of(&url)?.host.to_ascii_lowercase();
      let hosts: &[&str] = match self.site {
         Site::Twitter => &["twimg.com"],
         Site::Instagram => &["cdninstagram.com", "fbcdn.net"],
         Site::Tiktok => &["tiktokcdn.com", "tiktokcdn-us.com", "tiktokcdn-eu.com"],
         Site::Custom => &[],
      };
      let kept = self.site == Site::Custom
         || host == from.to_ascii_lowercase()
         || hosts.iter().any(|known| {
            host
               .strip_suffix(known)
               .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
         });
      kept.then_some(url)
   }
}

/// A web link's host, and its path and query.
struct Parts<'link> {
   host: &'link str,
   rest: &'link str,
}

impl<'link> Parts<'link> {
   /// `None` for a link with anything else before its path, like a port or the
   /// name and password in `https://x.com:a@example.com`, or with what some
   /// parsers read as another host.
   fn of(link: &'link str) -> Option<Self> {
      let (scheme, after) = link.split_once("://")?;
      if !(scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
         || after.contains(|c: char| c == '\\' || c.is_control() || c.is_whitespace())
      {
         return None;
      }
      let after = after.split('#').next().unwrap_or_default();
      let (host, rest) = after.split_at(after.find(['/', '?']).unwrap_or(after.len()));
      plain_host(host).then_some(Self { host, rest })
   }
}

pub fn host(url: &str) -> Option<&str> {
   Some(Parts::of(url)?.host)
}

fn plain_host(host: &str) -> bool {
   !host.is_empty()
      && host.len() <= 253
      && host.split('.').all(|label| {
         !label.is_empty()
            && label.len() <= 63
            && label
               .bytes()
               .all(|b| b.is_ascii_alphanumeric() || b == b'-')
      })
}

fn name(text: &str) -> bool {
   !text.is_empty()
      && text.len() <= 64
      && text != "."
      && text != ".."
      && text
         .bytes()
         .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn number(text: &str) -> bool {
   !text.is_empty() && text.len() <= 20 && text.bytes().all(|byte| byte.is_ascii_digit())
}
