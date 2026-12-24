//! `#[derive(Settings)]` and `#[derive(Choice)]`: a plugin's settings page as
//! a struct, read back typed.

use proc_macro2::TokenStream;
use quote::{
   format_ident,
   quote,
};
use syn::{
   Data,
   DeriveInput,
   Expr,
   Fields,
   LitStr,
   Type,
   spanned::Spanned,
};

/// What a field's type makes of it on the settings page.
enum Shape<'a> {
   Switch,
   Text,
   Number,
   /// A `#[derive(Choice)]` enum.
   Select,
   Multi(&'a Type),
   Notice,
}

impl<'a> Shape<'a> {
   fn of(ty: &'a Type) -> Self {
      if matches!(ty, Type::Tuple(tuple) if tuple.elems.is_empty()) {
         return Self::Notice;
      }
      let Type::Path(path) = ty else {
         return Self::Select;
      };
      let Some(segment) = path.path.segments.last() else {
         return Self::Select;
      };
      if segment.ident == "Vec"
         && let syn::PathArguments::AngleBracketed(args) = &segment.arguments
         && let Some(syn::GenericArgument::Type(item)) = args.args.first()
      {
         return Self::Multi(item);
      }
      match segment.ident.to_string().as_str() {
         "bool" => Self::Switch,
         "String" => Self::Text,
         "f64" => Self::Number,
         _ => Self::Select,
      }
   }
}

#[derive(Default)]
enum Text {
   #[default]
   Plain,
   Secret,
   Multiline,
   Color,
}

#[derive(Default)]
struct Setting {
   key:         Option<LitStr>,
   title:       Option<LitStr>,
   description: Option<LitStr>,
   default:     Option<Expr>,
   text:        Text,
   danger:      bool,
   min:         Option<Expr>,
   max:         Option<Expr>,
   step:        Option<Expr>,
   /// What the switch holds while on: a `Tweak` variant or a view id to hide.
   holds:       Option<TokenStream>,
}

impl Setting {
   fn parse(field: &syn::Field) -> syn::Result<Self> {
      let mut setting = Self::default();
      for attr in field
         .attrs
         .iter()
         .filter(|attr| attr.path().is_ident("setting"))
      {
         attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("key") {
               setting.key = Some(meta.value()?.parse()?);
            } else if meta.path.is_ident("title") {
               setting.title = Some(meta.value()?.parse()?);
            } else if meta.path.is_ident("description") {
               setting.description = Some(meta.value()?.parse()?);
            } else if meta.path.is_ident("default") {
               setting.default = Some(meta.value()?.parse()?);
            } else if meta.path.is_ident("multiline")
               || meta.path.is_ident("secret")
               || meta.path.is_ident("color")
            {
               if !matches!(setting.text, Text::Plain) {
                  return Err(meta.error("choose one of multiline, secret or color"));
               }
               setting.text = if meta.path.is_ident("color") {
                  Text::Color
               } else if meta.path.is_ident("secret") {
                  Text::Secret
               } else {
                  Text::Multiline
               };
            } else if meta.path.is_ident("danger") {
               setting.danger = true;
            } else if meta.path.is_ident("min") {
               setting.min = Some(meta.value()?.parse()?);
            } else if meta.path.is_ident("max") {
               setting.max = Some(meta.value()?.parse()?);
            } else if meta.path.is_ident("step") {
               setting.step = Some(meta.value()?.parse()?);
            } else if meta.path.is_ident("tweak") {
               let tweak: syn::Ident = meta.value()?.parse()?;
               setting.holds =
                  Some(quote!(Tweak(::sunbird_sdk::Tweak::#tweak.name().to_owned())));
            } else if meta.path.is_ident("hide") {
               let id: LitStr = meta.value()?.parse()?;
               setting.holds = Some(quote!(Hide(#id.to_owned())));
            } else {
               return Err(meta.error(
                  "expected key, title, description, default, multiline, secret, color, min, max, \
                   step, danger, tweak or hide",
               ));
            }
            Ok(())
         })?;
      }
      Ok(setting)
   }

   fn extended(&self, ty: &Type) -> bool {
      matches!(self.text, Text::Color)
         || self.min.is_some()
         || matches!(Shape::of(ty), Shape::Multi(_) | Shape::Notice)
   }

   fn validate(&self, field: &syn::Field) -> syn::Result<()> {
      let shape = Shape::of(&field.ty);
      let error = |message| syn::Error::new(field.span(), message);
      if self.holds.is_some() && !matches!(shape, Shape::Switch) {
         return Err(error("only a bool setting holds a tweak"));
      }
      if !matches!(self.text, Text::Plain) && !matches!(shape, Shape::Text) {
         return Err(error("color, secret and multiline need a String setting"));
      }
      if (self.min.is_some() || self.max.is_some() || self.step.is_some())
         && (!matches!(shape, Shape::Number) || self.min.is_none() || self.max.is_none())
      {
         return Err(error("a slider needs an f64 setting with min and max"));
      }
      if self.danger && !matches!(shape, Shape::Notice) {
         return Err(error("danger needs a () notice"));
      }
      Ok(())
   }

   /// The field's key, its declaration, and the expression loading it.
   fn tokens(
      self,
      field: &syn::Field,
      settings: &TokenStream,
      page: bool,
   ) -> syn::Result<(LitStr, TokenStream, TokenStream)> {
      self.validate(field)?;
      let extended = self.extended(&field.ty);
      let key = self
         .key
         .as_ref()
         .ok_or_else(|| syn::Error::new(field.span(), "#[setting(key = ..)]"))?;
      let (kind, load) = self.kind(field, key, settings)?;
      let title = self
         .title
         .ok_or_else(|| syn::Error::new(field.span(), "#[setting(title = ..)]"))?;
      let description = self
         .description
         .map_or_else(|| quote!(None), |text| quote!(Some(#text.to_owned())));
      let record = if page { quote!(Field) } else { quote!(Spec) };
      let kind = if page && !extended {
         quote!(#settings::FieldKind::Basic(#kind))
      } else {
         kind
      };
      let spec = quote!(#settings::#record {
         key:         #key.to_owned(),
         title:       #title.to_owned(),
         description: #description,
         kind:        #kind,
      });
      Ok((key.clone(), spec, load))
   }

   fn kind(
      &self,
      field: &syn::Field,
      key: &LitStr,
      settings: &TokenStream,
   ) -> syn::Result<(TokenStream, TokenStream)> {
      let shape = Shape::of(&field.ty);
      let default = self.default.as_ref();
      if default.is_none() && !matches!(shape, Shape::Notice) {
         return Err(syn::Error::new(field.span(), "#[setting(default = ..)]"));
      }
      let field_ty = &field.ty;
      Ok(match shape {
         Shape::Notice => {
            let danger = self.danger;
            (quote!(#settings::FieldKind::Notice(#danger)), quote!(()))
         },
         Shape::Multi(item) => {
            (
               quote!(#settings::FieldKind::Multiselect(#settings::Multiselect {
                  options: <#item>::choices(),
                  default: (#default).into_iter().map(|item| <#item>::as_str(item).to_owned()).collect(),
               })),
               quote!(#settings::get_list(#key).map_or_else(|| #default, |values|
                  values.into_iter().filter_map(|text| text.parse::<#item>().ok()).collect()
               )),
            )
         },
         Shape::Switch => {
            let holds = self
               .holds
               .as_ref()
               .map_or_else(|| quote!(None), |hold| quote!(Some(#settings::Hold::#hold)));
            (
               quote!(#settings::Kind::Switch(#settings::SwitchSpec {
                  default: #default,
                  holds:   #holds,
               })),
               quote!(match #settings::get(#key) {
                  #settings::Value::Switch(on) => on,
                  _ => #default,
               }),
            )
         },
         Shape::Number => {
            let kind = if let (Some(min), Some(max)) = (&self.min, &self.max) {
               let step = self
                  .step
                  .as_ref()
                  .map_or_else(|| quote!((max - min) / 100.0), |step| quote!(#step));
               quote!({
                  let (min, max) = (#min, #max);
                  #settings::FieldKind::Slider(#settings::Slider { default: #default, min, max, step: #step })
               })
            } else {
               quote!(#settings::Kind::Number(#default))
            };
            (
               kind,
               quote!(match #settings::get(#key) {
                  #settings::Value::Number(number) => number,
                  _ => #default,
               }),
            )
         },
         Shape::Text => {
            let kind = match self.text {
               Text::Color => quote!(FieldKind::Color),
               Text::Secret => quote!(Kind::Secret),
               Text::Multiline => quote!(Kind::Multiline),
               Text::Plain => quote!(Kind::Text),
            };
            (
               quote!(#settings::#kind(#default.to_owned())),
               quote!(match #settings::get(#key) {
                  #settings::Value::Text(text) => text,
                  _ => #default.to_owned(),
               }),
            )
         },
         Shape::Select => {
            (
               quote!(#settings::Kind::Select(#settings::Select {
                  options: <#field_ty>::choices(),
                  default: <#field_ty>::as_str(#default).to_owned(),
               })),
               quote!(match #settings::get(#key) {
                  #settings::Value::Text(text) => text.parse::<#field_ty>().unwrap_or(#default),
                  _ => #default,
               }),
            )
         },
      })
   }
}

pub fn derive_settings(input: &DeriveInput) -> syn::Result<TokenStream> {
   let ty = &input.ident;
   let Data::Struct(data) = &input.data else {
      return Err(syn::Error::new_spanned(
         ty,
         "Settings derives only for structs",
      ));
   };
   let Fields::Named(fields) = &data.fields else {
      return Err(syn::Error::new_spanned(ty, "Settings needs named fields"));
   };
   let settings = quote!(crate::sunbird::plugin::settings);
   let key_ty = format_ident!("{ty}Key");
   let (mut specs, mut loads, mut variants, mut keys) = (vec![], vec![], vec![], vec![]);
   let fields = fields
      .named
      .iter()
      .map(|field| Ok((field, Setting::parse(field)?)))
      .collect::<syn::Result<Vec<_>>>()?;
   // Basic pages must still build for older loaders.
   let page = fields
      .iter()
      .any(|(field, setting)| setting.extended(&field.ty));
   let (define, record) = if page {
      (quote!(define_page), quote!(Field))
   } else {
      (quote!(define), quote!(Spec))
   };
   for (field, setting) in fields {
      let name = field
         .ident
         .as_ref()
         .ok_or_else(|| syn::Error::new(field.span(), "unnamed"))?;
      let (key, spec, load) = setting.tokens(field, &settings, page)?;
      specs.push(spec);
      loads.push(quote!(#name: #load));
      let variant = format_ident!("{}", pascal(&name.to_string()));
      keys.push(quote!(#key => Ok(Self::#variant)));
      variants.push(variant);
   }
   let count = specs.len();
   Ok(quote! {
      impl #ty {
         /// The fixed settings, for pages that also have rows built at runtime.
         fn specs() -> [#settings::#record; #count] {
            [#(#specs),*]
         }

         /// Puts the settings page up, replacing any earlier one.
         fn define() {
            #settings::#define(&Self::specs());
         }

         /// Every setting as saved, or its default.
         fn load() -> Self {
            Self {
               #(#loads),*
            }
         }
      }

      /// One setting of [`#ty`], as `setting_changed` names it.
      #[derive(Clone, Copy, PartialEq, Eq)]
      enum #key_ty {
         #(#variants),*
      }

      impl ::core::str::FromStr for #key_ty {
         type Err = ();

         fn from_str(key: &str) -> Result<Self, ()> {
            match key {
               #(#keys,)*
               _ => Err(()),
            }
         }
      }
   })
}

pub fn derive_choice(input: &DeriveInput) -> syn::Result<TokenStream> {
   let ty = &input.ident;
   let Data::Enum(data) = &input.data else {
      return Err(syn::Error::new_spanned(ty, "Choice derives only for enums"));
   };
   let settings = quote!(crate::sunbird::plugin::settings);
   let (mut variants, mut values, mut labels) = (vec![], vec![], vec![]);
   for variant in &data.variants {
      if !variant.fields.is_empty() {
         return Err(syn::Error::new_spanned(
            variant,
            "a choice carries no fields",
         ));
      }
      let (mut value, mut label) = (None::<LitStr>, None::<LitStr>);
      for attr in variant
         .attrs
         .iter()
         .filter(|attr| attr.path().is_ident("choice"))
      {
         attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("value") {
               value = Some(meta.value()?.parse()?);
            } else if meta.path.is_ident("label") {
               label = Some(meta.value()?.parse()?);
            } else {
               return Err(meta.error("expected value or label"));
            }
            Ok(())
         })?;
      }
      let missing = |what: &str| syn::Error::new(variant.span(), format!("#[choice({what} = ..)]"));
      values.push(value.ok_or_else(|| missing("value"))?);
      labels.push(label.ok_or_else(|| missing("label"))?);
      variants.push(&variant.ident);
   }
   Ok(quote! {
      impl #ty {
         fn choices() -> Vec<#settings::Choice> {
            vec![#(#settings::Choice {
               value: #values.to_owned(),
               label: #labels.to_owned(),
            }),*]
         }

         const fn as_str(self) -> &'static str {
            match self {
               #(Self::#variants => #values,)*
            }
         }
      }

      impl ::core::str::FromStr for #ty {
         type Err = ();

         fn from_str(value: &str) -> Result<Self, ()> {
            match value {
               #(#values => Ok(Self::#variants),)*
               _ => Err(()),
            }
         }
      }
   })
}

/// `blur_images` as `BlurImages`.
fn pascal(snake: &str) -> String {
   snake
      .split('_')
      .map(|word| {
         let mut chars = word.chars();
         chars.next().map_or_else(String::new, |first| {
            first.to_ascii_uppercase().to_string() + chars.as_str()
         })
      })
      .collect()
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn basic_pages_keep_the_old_import() {
      let page = derive_settings(&syn::parse_quote! {
         struct Options {
            #[setting(key = "z", title = "Zoom", default = 1.0)]
            zoom: f64,
         }
      })
      .unwrap()
      .to_string();
      assert!(page.contains("Kind :: Number"));
      assert!(!page.contains("define_page"));
   }

   #[test]
   fn mixed_pages_use_typed_fields() {
      let page = derive_settings(&syn::parse_quote! {
         struct Options {
            #[setting(key = "on", title = "On", default = true)]
            on: bool,
            #[setting(key = "z", title = "Zoom", default = 1.0, min = -1.0, max = 50.0, step = 0.5)]
            zoom: f64,
            #[setting(key = "c", title = "Color", default = "#aabbcc", color)]
            color: String,
            #[setting(key = "m", title = "Modes", default = vec![])]
            modes: Vec<Mode>,
            #[setting(key = "n", title = "Warning", danger)]
            notice: (),
         }
      })
      .unwrap()
      .to_string();
      for token in [
         "define_page",
         "Basic",
         "Slider",
         "Color",
         "Multiselect",
         "Notice",
         "get_list",
      ] {
         assert!(page.contains(token), "{token}");
      }
   }

   #[test]
   fn refuses_mixed_or_incomplete_attributes() {
      for attrs in [
         quote!(min = 1.0),
         quote!(step = 1.0),
         quote!(color),
         quote!(danger),
         quote!(color, secret),
         quote!(min = 1.0, max = 3.0, color),
      ] {
         let input = syn::parse_quote! {
            struct Options {
               #[setting(key = "z", title = "Zoom", default = 1.0, #attrs)]
               zoom: f64,
            }
         };
         assert!(derive_settings(&input).is_err());
      }
   }
}
