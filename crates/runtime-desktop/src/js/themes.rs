//! `phoenix.themes` on desktop: `.theme.css` themes through
//! [`crate::gpui_theme`], with the method names Android's themes use.

use rquickjs::{
   Array,
   Ctx,
   Exception,
   Function,
   Object,
   Value,
};

#[cfg(all(windows, target_arch = "x86_64"))]
use rquickjs::function::Opt;

use crate::{
   gpui_theme,
   looks::{
      self,
      Owner,
   },
};

pub fn object<'js>(ctx: &Ctx<'js>, plugin: &str) -> rquickjs::Result<Object<'js>> {
   let themes = Object::new(ctx.clone())?;
   themes.set(
      "supported",
      Function::new(ctx.clone(), gpui_theme::is_supported)?,
   )?;
   themes.set(
      "list",
      Function::new(
         ctx.clone(),
         |ctx: Ctx<'js>| -> rquickjs::Result<Array<'js>> {
            let active = looks::active_file();
            let arr = Array::new(ctx.clone())?;
            for (i, theme) in gpui_theme::list(&looks::themes_dir()).into_iter().enumerate() {
               let item = Object::new(ctx.clone())?;
               item.set("active", active.as_deref() == Some(theme.file.as_str()))?;
               item.set("id", theme.file)?;
               item.set("name", theme.name)?;
               if let Some(description) = theme.description {
                  item.set("description", description)?;
               }
               let authors = Array::new(ctx.clone())?;
               if let Some(author) = theme.author {
                  authors.set(0, author)?;
               }
               item.set("authors", authors)?;
               arr.set(i, item)?;
            }
            Ok(arr)
         },
      )?,
   )?;
   let owner = plugin.to_owned();
   themes.set(
      "apply",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, id: String| {
         looks::apply_file(Owner::Js(owner.clone()), &id)
            .map_err(|err| Exception::throw_message(&ctx, &err))
      })?,
   )?;
   let owner = plugin.to_owned();
   themes.set(
      "setCss",
      Function::new(ctx.clone(), move |css: String| {
         looks::set_css(Owner::Js(owner.clone()), &css)
      })?,
   )?;
   themes.set(
      "clear",
      Function::new(ctx.clone(), looks::clear_theme)?,
   )?;
   attach_reload(ctx, &themes, plugin)?;
   themes.set(
      "quickCss",
      Function::new(ctx.clone(), crate::mana_theme::quick_css)?,
   )?;
   #[cfg(all(windows, target_arch = "x86_64"))]
   themes.set(
      "setQuickCss",
      Function::new(
         ctx.clone(),
         |ctx: Ctx<'js>, css: String, expected: String, Opt(account): Opt<Value<'js>>| {
            let expected_account = match account {
               Some(value) if !value.is_undefined() => {
                  let invalid = || {
                     Exception::throw_type(&ctx, "expectedAccount must be a canonical Discord ID")
                  };
                  let text = value.as_string().ok_or_else(invalid)?.to_string()?;
                  Some(parse_account(&text).ok_or_else(invalid)?)
               },
               _ => None,
            };
            if !crate::mana_theme::is_supported() {
               return Err(Exception::throw_message(
                  &ctx,
                  "quick CSS is not supported on this Discord build",
               ));
            }
            let foreground = phoenix_runtime::account::foreground_user;
            let Some(owner) = quick_css_owner(foreground(), expected_account) else {
               return Ok(false);
            };
            crate::mana_theme::set_quick_css_checked(&css, &expected, || foreground() == Some(owner))
               .map_err(|err| Exception::throw_message(&ctx, &err))
         },
      )?,
   )?;
   #[cfg(all(windows, target_arch = "x86_64"))]
   super::install_theme::bind(ctx, &themes, plugin)?;
   themes.set(
      "openThemesDir",
      Function::new(ctx.clone(), || {
         let dir = looks::themes_dir();
         std::thread::spawn(move || gpui_theme::open_dir(&dir));
      })?,
   )?;
   themes.set(
      "params",
      Function::new(
         ctx.clone(),
         |ctx: Ctx<'js>, id: String| -> rquickjs::Result<Value<'js>> {
            let params = crate::mana_theme::theme_params(&looks::themes_dir(), &id)
               .map_err(|err| Exception::throw_message(&ctx, &err))?;
            let json = serde_json::to_string(&params)
               .map_err(|err| Exception::throw_internal(&ctx, &err.to_string()))?;
            ctx.json_parse(json)
         },
      )?,
   )?;
   themes.set(
      "setParam",
      Function::new(
         ctx.clone(),
         |ctx: Ctx<'js>, id: String, name: String, value: Value<'js>| -> rquickjs::Result<()> {
            let json = ctx
               .json_stringify(value)?
               .map_or_else(|| Ok("null".to_owned()), |json| json.to_string())?;
            let value = serde_json::from_str::<serde_json::Value>(&json)
               .map_err(|err| Exception::throw_internal(&ctx, &err.to_string()))?;
            crate::mana_theme::pick_theme_param(&looks::themes_dir(), &id, &name, &value)
               .map_err(|err| Exception::throw_message(&ctx, &err))
         },
      )?,
   )?;
   Ok(themes)
}

#[cfg(all(windows, target_arch = "x86_64"))]
pub(super) fn parse_account(text: &str) -> Option<u64> {
   let account = text.parse::<u64>().ok()?;
   (account != 0 && account.to_string() == text).then_some(account)
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn quick_css_owner(owner: Option<u64>, expected: Option<u64>) -> Option<u64> {
   owner.filter(|id| *id != 0 && expected.is_none_or(|account| account == *id))
}

fn attach_reload<'js>(
   ctx: &Ctx<'js>,
   themes: &Object<'js>,
   plugin: &str,
) -> rquickjs::Result<()> {
   let owner = plugin.to_owned();
   themes.set(
      "reload",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
         if !crate::mana_theme::is_supported() {
            return Ok(false);
         }
         if !looks::owns_file(&Owner::Js(owner.clone())) {
            return Ok(false);
         }
         crate::mana_theme::reload_active()
            .map(|reloaded| reloaded.unwrap_or(false))
            .map_err(|err| Exception::throw_message(&ctx, &err))
      })?,
   )?;
   Ok(())
}

#[cfg(all(test, windows, target_arch = "x86_64"))]
mod tests {
   #[test]
   fn quick_css_owner_requires_a_live_exact_account_when_supplied() {
      use super::{parse_account, quick_css_owner};

      let account = parse_account("100000000000000001");
      assert_eq!(account, Some(100_000_000_000_000_001));
      for invalid in ["", "0", "0100000000000000001", "+100000000000000001", "18446744073709551616"] {
         assert_eq!(parse_account(invalid), None);
      }
      assert_eq!(quick_css_owner(account, None), account);
      assert_eq!(quick_css_owner(account, account), account);
      assert_eq!(quick_css_owner(account, Some(100_000_000_000_000_002)), None);
      assert_eq!(quick_css_owner(None, account), None);
      assert_eq!(quick_css_owner(None, None), None);
      assert_eq!(quick_css_owner(Some(0), None), None);
   }

   #[test]
   fn quick_css_js_binding_requires_two_strings_and_accepts_a_third_account_string() {
      let runtime = rquickjs::Runtime::new().expect("create JS runtime");
      let context = rquickjs::Context::full(&runtime).expect("create JS context");
      context.with(|ctx| {
         let themes = super::object(&ctx, "test").expect("build themes API");
         ctx.globals().set("themes", themes).expect("expose themes API");
         let result: bool = ctx
            .eval(
               r#"
               (() => {
                  function rejected(input) {
                     try {
                        themes.setQuickCss(...input);
                        return false;
                     } catch (error) {
                        return !String(error).includes("not supported");
                     }
                  }
                  function usesHost(input) {
                     try {
                        return themes.setQuickCss(...input) === false;
                     } catch (error) {
                        return String(error).includes("not supported");
                     }
                  }
                  return rejected([""])
                     && rejected(["", undefined])
                     && rejected(["", null])
                     && rejected(["", 7])
                     && rejected(["", "", null])
                     && rejected(["", "", 7])
                     && rejected(["", "", "0100000000000000001"])
                     && rejected(["", "", "0"])
                     && usesHost(["", ""])
                     && usesHost(["", "", undefined])
                     && usesHost(["", "", "100000000000000001"]);
               })()
               "#,
            )
            .expect("check arguments passed to setQuickCss");
         assert!(result);
      });
   }
}
