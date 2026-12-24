use crate::{
   ToJson,
   post::{
      Post,
      Site,
   },
   sunbird::plugin::http::{
      FetchError,
      Method,
      Request,
      Response,
      fetch_with_redirects,
   },
};

/// Mirrors send people on to the original site and answer bots with the tags.
const AGENT: &str = "Mozilla/5.0 (compatible; SunbirdBot/1.0; +https://sunbird.tools)";
// The host buffers the whole response if a server ignores Range.
const LONGEST: usize = 1 << 20;
/// Discord's own limits on an embed's texts, in characters.
const TITLE: usize = 256;
const DESCRIPTION: usize = 4096;
const WIDEST: u32 = 1 << 14;

#[derive(Clone, sunbird_sdk::ToJson)]
struct Provider {
   name: String,
}

#[derive(Clone, sunbird_sdk::ToJson)]
struct Media {
   url:       String,
   proxy_url: String,
   width:     u32,
   height:    u32,
}

impl Media {
   fn new(url: String, size: Size) -> Self {
      Self {
         proxy_url: url.clone(),
         url,
         width: size.width,
         height: size.height,
      }
   }
}

#[derive(Clone, sunbird_sdk::ToJson)]
pub struct Preview {
   #[json(rename = "type")]
   kind:        String,
   url:         String,
   #[json(skip_if_none)]
   title:       Option<String>,
   #[json(skip_if_none)]
   description: Option<String>,
   #[json(skip_if_none)]
   color:       Option<u32>,
   #[json(skip_if_none)]
   provider:    Option<Provider>,
   #[json(skip_if_none)]
   image:       Option<Media>,
   #[json(skip_if_none)]
   thumbnail:   Option<Media>,
   #[json(skip_if_none)]
   video:       Option<Media>,
}

impl Preview {
   pub fn json_for(mut self, link: &str) -> String {
      link.clone_into(&mut self.url);
      self.to_json()
   }
}

#[derive(Clone, Copy)]
struct Size {
   width:  u32,
   height: u32,
}

struct Picture {
   url:  String,
   size: Option<Size>,
}

#[derive(Default)]
pub struct Page {
   title:       Option<String>,
   description: Option<String>,
   color:       Option<u32>,
   site:        Option<String>,
   video:       Option<Media>,
   picture:     Option<Picture>,
   small:       bool,
}

impl Page {
   pub const fn complete(&self) -> bool {
      self.title.is_some()
         && self.picture.is_some()
         && (self.video.is_some() || self.description.is_some())
   }

   pub async fn ask(&mut self, url: &str, post: &Post) -> Result<(), &'static str> {
      match get(url).await {
         Ok(response) if matches!(response.status, 200 | 206) => {
            let page = &response.body[..response.body.len().min(LONGEST)];
            self.read(&String::from_utf8_lossy(page), url, post);
            Ok(())
         },
         Ok(response) if response.status == 429 || response.status >= 500 => {
            Err("mirror temporarily unavailable")
         },
         Ok(_) | Err(FetchError::BadUrl | FetchError::TooLarge) => Ok(()),
         Err(_) => Err("could not load preview"),
      }
   }

   fn read(&mut self, page: &str, from: &str, post: &Post) {
      let mut tags = std::collections::HashMap::new();
      let mut rest = page;
      while let Some(at) = rest.find("<meta") {
         let (name, value, after) = attributes(&rest[at + "<meta".len()..]);
         rest = after;
         if !name.is_empty() && !value.is_empty() && !tags.contains_key(name) {
            let content = unescape(value);
            if !content.trim().is_empty() {
               tags.insert(name, content);
            }
         }
      }
      let text = |name: &str, most| {
         let text = tags.get(name)?;
         // Discord draws Markdown here, and a post's `[text](link)` could pass
         // one link off as another.
         Some(
            text
               .replace("](", "]\u{200b}(")
               .chars()
               .take(most)
               .collect(),
         )
      };
      let link = |name: &str| tags.get(name).and_then(|url| post.media(url, from));
      let size = |width, height| {
         let side = |name: &str| {
            tags
               .get(name)?
               .parse::<u32>()
               .ok()
               .filter(|side| (1..=WIDEST).contains(side))
         };
         Some(Size {
            width:  side(width)?,
            height: side(height)?,
         })
      };
      self.title = self.title.take().or_else(|| text("og:title", TITLE));
      self.description = self
         .description
         .take()
         .or_else(|| text("og:description", DESCRIPTION));
      self.site = self.site.take().or_else(|| text("og:site_name", TITLE));
      self.color = self.color.or_else(|| {
         u32::from_str_radix(tags.get("theme-color")?.strip_prefix('#')?, 16)
            .ok()
            .filter(|color| *color <= 0xFF_FFFF)
      });
      if self.video.is_none()
         && let Some(url) = link("og:video:secure_url").or_else(|| link("og:video"))
      {
         let size = size("og:video:width", "og:video:height").unwrap_or(Size {
            width:  1280,
            height: 720,
         });
         self.video = Some(Media::new(url, size));
      }
      if self.picture.is_none()
         && let Some(url) = link("og:image")
      {
         self.picture = Some(Picture {
            url,
            size: size("og:image:width", "og:image:height"),
         });
         self.small = tags
            .get("twitter:card")
            .is_some_and(|card| card == "summary");
      }
   }

   pub async fn preview(self, post: &Post, settled: &mut bool) -> Option<Preview> {
      let mut picture = self.picture;
      let twitter = post.site == Site::Twitter && self.video.is_none();
      // Phoenix appends a WebP query even to profile pictures, which reject
      // any query. Keep the text card without a broken avatar.
      if twitter
         && picture
            .as_ref()
            .is_some_and(|p| p.url.starts_with("https://pbs.twimg.com/profile_images/"))
      {
         picture = None;
      }
      if self.description.is_none() && picture.is_none() && self.video.is_none() {
         return None;
      }
      let picture = match picture {
         Some(Picture { url, size }) => {
            let size = if size.is_some() {
               size
            } else {
               match get(&url).await {
                  Ok(response) if matches!(response.status, 200 | 206) => {
                     size_of(&response.body[..response.body.len().min(LONGEST)])
                  },
                  _ => {
                     *settled = false;
                     None
                  },
               }
            };
            // Discord stretches a picture to the size it is told.
            let size = size.unwrap_or(if self.small {
               Size {
                  width:  200,
                  height: 200,
               }
            } else {
               Size {
                  width:  1200,
                  height: 675,
               }
            });
            let mut image = Media::new(url, size);
            // These mirrors' direct photo route discards Phoenix's resize
            // parameters before redirecting to the original JPEG.
            if twitter
               && image.url.starts_with("https://pbs.twimg.com/media/")
               && let Some(path) = post.page.strip_prefix("https://")
               && (path.starts_with("fixupx.com/") || path.starts_with("fxtwitter.com/"))
            {
               image.proxy_url = format!("https://d.{path}");
            }
            Some(image)
         },
         None => None,
      };
      let (image, thumbnail) = if self.video.is_some() || self.small {
         (None, picture)
      } else {
         (picture, None)
      };
      Some(Preview {
         kind: "rich".to_owned(),
         url: String::new(),
         title: self.title,
         description: self.description,
         color: self.color,
         provider: self.site.map(|name| Provider { name }),
         image,
         thumbnail,
         video: self.video,
      })
   }
}

async fn get(url: &str) -> Result<Response, FetchError> {
   let host = super::post::host(url).ok_or(FetchError::BadUrl)?;
   fetch_with_redirects(
      Request {
         method:  Method::Get,
         url:     url.to_owned(),
         headers: vec![
            ("User-Agent".to_owned(), AGENT.to_owned()),
            ("Range".to_owned(), format!("bytes=0-{}", LONGEST - 1)),
         ],
         body:    None,
      },
      vec![host.to_owned()],
   )
   .await
}

fn size_of(image: &[u8]) -> Option<Size> {
   let short = |at: usize| {
      let bytes = image.get(at..at + 2)?;
      Some(u32::from(bytes[0]) << 8 | u32::from(bytes[1]))
   };
   let (width, height) = if image.starts_with(b"\x89PNG") {
      (short(16)? << 16 | short(18)?, short(20)? << 16 | short(22)?)
   } else if image.starts_with(&[0xFF, 0xD8]) {
      let mut at = 2;
      loop {
         // Each segment is its marker, its length and that many bytes. The
         // frame's, SOF0 to SOF15 but for three others there, holds the size.
         let marker = short(at)?;
         if marker >> 8 != 0xFF {
            return None;
         }
         if matches!(marker, 0xFFC0..=0xFFCF) && !matches!(marker, 0xFFC4 | 0xFFC8 | 0xFFCC) {
            break (short(at + 7)?, short(at + 5)?);
         }
         at += 2 + usize::try_from(short(at + 2)?).ok()?;
      }
   } else {
      return None;
   };
   ((1..=WIDEST).contains(&width) && (1..=WIDEST).contains(&height))
      .then_some(Size { width, height })
}

/// The attributes up to the tag's end, and what follows it. A quoted `>` stays
/// in its value.
fn attributes(tag: &str) -> (&str, &str, &str) {
   let (mut key, mut content) = ("", "");
   let mut rest = tag;
   loop {
      rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '/');
      if rest.is_empty() {
         return (key, content, rest);
      }
      if let Some(after) = rest.strip_prefix('>') {
         return (key, content, after);
      }
      let end = rest
         .find(|c: char| c.is_whitespace() || matches!(c, '=' | '>'))
         .unwrap_or(rest.len());
      let name = &rest[..end];
      rest = rest[end..].trim_start();
      let Some(value) = rest.strip_prefix('=') else {
         continue;
      };
      let value = value.trim_start();
      let (value, after) = match value.chars().next() {
         Some(quote @ ('"' | '\'')) => {
            let value = &value[1..];
            value.split_once(quote).unwrap_or((value, ""))
         },
         _ => {
            let end = value
               .find(|c: char| c.is_whitespace() || c == '>')
               .unwrap_or(value.len());
            value.split_at(end)
         },
      };
      if name.eq_ignore_ascii_case("content") {
         content = value;
      } else if name.eq_ignore_ascii_case("name") || name.eq_ignore_ascii_case("property") {
         key = value;
      }
      rest = after;
   }
}

/// The longest entity read, `&#x10FFFF;`, so a run of `&` is gone through once.
const ENTITY: usize = 10;

fn unescape(text: &str) -> String {
   let mut out = String::with_capacity(text.len());
   let mut rest = text;
   while let Some(at) = rest.find('&') {
      out.push_str(&rest[..at]);
      rest = &rest[at..];
      let end = rest.bytes().take(ENTITY).position(|byte| byte == b';');
      let known = end.and_then(|end| {
         let letter = match &rest[1..end] {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            "nbsp" => ' ',
            code => {
               let code = code.strip_prefix('#')?;
               let number = match code.strip_prefix(['x', 'X']) {
                  Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                  None => code.parse().ok()?,
               };
               char::from_u32(number)?
            },
         };
         Some((letter, end + 1))
      });
      let (letter, taken) = known.unwrap_or(('&', 1));
      out.push(letter);
      rest = &rest[taken..];
   }
   out.push_str(rest);
   out
}
