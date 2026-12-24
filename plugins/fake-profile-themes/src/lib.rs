use std::cell::RefCell;

use exports::sunbird::plugin::ui_handler::Event;
use sunbird::plugin::{
   discord::{
      Interceptor,
      Method,
      Response,
      Route,
   },
   discord_write::intercept_responses,
   entities::Body,
   json::{
      Kind as JsonKind,
      Value as Json,
   },
   settings::{
      Kind,
      Spec,
      SwitchSpec,
      Value,
      define,
      get,
   },
   storage,
   types::Place,
   ui::{
      Align,
      Button,
      ButtonStyle,
      Component,
      Input,
      InputStyle,
      Mounted,
      Node,
      Space,
      Stack,
      Text,
      TextStyle,
      UiError,
      copy,
      open_page,
      toast,
   },
};
use sunbird_sdk::Api;

/// The colors the editor starts with.
const DEFAULT_PRIMARY: u32 = 0x58_65_F2;
const DEFAULT_ACCENT: u32 = 0xEB_45_9E;
const STORED_PRIMARY: &str = "primary";
const STORED_ACCENT: &str = "accent";

const TAG_PRIMARY: u32 = 1;
const TAG_ACCENT: u32 = 2;
const TAG_COPY: u32 = 3;

thread_local! {
   static INTERCEPTOR: RefCell<Option<Interceptor>> = const { RefCell::new(None) };
   /// The colors page, which closes when dropped.
   static PAGE: RefCell<Option<Mounted>> = const { RefCell::new(None) };
   /// The colors typed into that page.
   static DRAFT: RefCell<Option<(String, String)>> = const { RefCell::new(None) };
}

fn colour(text: &str) -> Option<u32> {
   let text = text.trim();
   let hex = text.strip_prefix('#').unwrap_or(text);
   if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
      return None;
   }
   u32::from_str_radix(hex, 16).ok()
}

fn stored(key: &str, fallback: u32) -> u32 {
   storage::get(key)
      .and_then(|text| colour(text.trim_matches('"')))
      .unwrap_or(fallback)
}

/// `[#primary,#accent]` as invisible text, which a bio can hold.
fn encode(primary: u32, accent: u32) -> String {
   let message = format!("[#{primary:06x},#{accent:06x}]");
   let hidden: String = message
      .chars()
      .filter_map(|ch| char::from_u32(u32::from(ch) + 0xE0000))
      .collect();
   format!(" {hidden}")
}

/// The colors in the invisible text `bio` holds, if it has any.
fn decode(bio: &str) -> Option<[u32; 2]> {
   let ascii: String = bio
      .chars()
      .filter_map(|ch| u32::from(ch).checked_sub(0xE0000))
      .filter(|code| *code <= 0x7F)
      .filter_map(char::from_u32)
      .collect();
   // Existing bios may omit leading zeros. The editor always writes six digits.
   let hex = |value: &str| {
      if !(1..=6).contains(&value.len()) || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
         return None;
      }
      u32::from_str_radix(value, 16).ok()
   };
   ascii.split("[#").skip(1).find_map(|pair| {
      let (pair, _) = pair.split_once(']')?;
      let (primary, accent) = pair.split_once(",#")?;
      Some([hex(primary)?, hex(accent)?])
   })
}

fn define_settings() {
   define(&[
      Spec {
         key:         "set".to_owned(),
         title:       "Set colors".to_owned(),
         description: Some("Choose the primary and accent colors to put in your bio".to_owned()),
         kind:        Kind::Button(None),
      },
      Spec {
         key:         "nitroFirst".to_owned(),
         title:       "Prefer Nitro colors".to_owned(),
         description: Some("Keep a profile's own theme colors when it has them".to_owned()),
         kind:        Kind::Switch(SwitchSpec {
            default: true,
            holds:   None,
         }),
      },
   ]);
}

fn open_editor() -> Result<(), UiError> {
   let primary = format!("{:06x}", stored(STORED_PRIMARY, DEFAULT_PRIMARY));
   let accent = format!("{:06x}", stored(STORED_ACCENT, DEFAULT_ACCENT));
   let root = Node::create(
      0,
      &Component::Column(Stack {
         gap:   Space::Md,
         align: Align::Stretch,
         wrap:  false,
      }),
   )?;
   for (tag, title, initial, default) in [
      (TAG_PRIMARY, "Primary color", &primary, DEFAULT_PRIMARY),
      (TAG_ACCENT, "Accent color", &accent, DEFAULT_ACCENT),
   ] {
      let label = Node::create(
         0,
         &Component::Text(Text {
            value: title.to_owned(),
            style: TextStyle::Label,
            color: None,
         }),
      )?;
      let input = Node::create(
         tag,
         &Component::Input(Input {
            initial:     initial.clone(),
            placeholder: format!("{default:06x}"),
            style:       InputStyle::Plain,
            multiline:   false,
         }),
      )?;
      root.insert(&label, None);
      root.insert(&input, None);
   }
   let copy = Node::create(
      TAG_COPY,
      &Component::Button(Button {
         label:    "Copy 3y3".to_owned(),
         icon:     None,
         style:    ButtonStyle::Primary,
         active:   false,
         disabled: false,
      }),
   )?;
   root.insert(&copy, None);
   let page = open_page("FakeProfileThemes colors", &root)?;
   DRAFT.set(Some((primary, accent)));
   PAGE.set(Some(page));
   Ok(())
}

fn entered() -> Option<(u32, u32)> {
   DRAFT.with_borrow(|draft| {
      let (primary, accent) = draft.as_ref()?;
      Some((colour(primary)?, colour(accent)?))
   })
}

fn theme(profile: &Json) -> Option<[u32; 2]> {
   decode(&profile.get("bio")?.text()?)
}

fn apply(profile: &Json, colors: [u32; 2], prefer_nitro: bool) -> bool {
   if prefer_nitro
      && profile
         .get("theme_colors")
         .is_some_and(|value| !value.items().is_empty())
   {
      return false;
   }
   let [primary, accent] = colors;
   profile.set("theme_colors", &format!("[{primary},{accent}]"))
}

struct FakeProfileThemes;

#[sunbird_sdk::plugin(
   grants: [discord_write],
   platform: ["android", "desktop"],
   description: "Shows custom profile theme colors encoded in invisible 3y3 text in a bio",
   version: "1.0.0",
   author: "michei69",
)]
impl Plugin for FakeProfileThemes {
   async fn init() -> Result<(), String> {
      define_settings();
      INTERCEPTOR.set(Some(intercept_responses(0, &Route {
         method:   Some(Method::Get),
         endpoint: Api::Profile.into(),
      })));
      Ok(())
   }

   async fn discord_rewrite_response(
      _tag: u32,
      _request: sunbird::plugin::discord::Request,
      status: u16,
      body: &Body,
   ) -> Option<Response> {
      if !(200..300).contains(&status) {
         return None;
      }
      let json = body.json()?;
      let prefer_nitro = !matches!(get("nitroFirst"), Value::Switch(false));
      let user = json
         .get("user_profile")
         .filter(|p| p.kind() == JsonKind::Object);
      let global = user
         .as_ref()
         .and_then(theme)
         .or_else(|| theme(&json.get("user")?));
      let mut changed = false;
      if let Some(colors) = global {
         if let Some(profile) = &user {
            changed = apply(profile, colors, prefer_nitro);
         } else {
            let [primary, accent] = colors;
            changed = json.set(
               "user_profile",
               &format!("{{\"theme_colors\":[{primary},{accent}]}}"),
            );
         }
      }
      if let Some(guild) = json.get("guild_member_profile")
         && let Some(colors) = theme(&guild).or(global.filter(|_| changed))
      {
         changed |= apply(&guild, colors, prefer_nitro);
      }
      // Phoenix only draws theme colors for a Nitro profile, so a profile
      // wearing fake ones is presented as one. The badges and the account's
      // real premium state are untouched.
      if changed
         && json
            .get("premium_type")
            .and_then(|premium| premium.unsigned())
            .unwrap_or(0)
            == 0
      {
         json.set("premium_type", "2");
      }
      None
   }

   async fn setting_pressed(key: String) {
      if key == "set"
         && let Err(err) = open_editor()
      {
         toast(&format!("Could not open the colors page: {}", err.name()));
      }
   }

   async fn ui_event(tag: u32, event: Event, _place: Place) {
      match event {
         Event::Input(text) => {
            DRAFT.with_borrow_mut(|draft| {
               if let Some((primary, accent)) = draft {
                  match tag {
                     TAG_PRIMARY => *primary = text,
                     TAG_ACCENT => *accent = text,
                     _ => {},
                  }
               }
            })
         },
         Event::Press if tag == TAG_COPY => {
            let Some((primary, accent)) = entered() else {
               toast("Colors must be six hex digits");
               return;
            };
            let primary_saved = storage::set(STORED_PRIMARY, &format!("\"{primary:06x}\""));
            let accent_saved = storage::set(STORED_ACCENT, &format!("\"{accent:06x}\""));
            copy(&encode(primary, accent));
            if primary_saved.is_err() || accent_saved.is_err() {
               toast("Copied 3y3 colors, but could not save them");
            } else {
               toast("Copied 3y3 colors");
            }
         },
         _ => {},
      }
   }
}
