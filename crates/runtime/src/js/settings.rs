//! `phoenix.settings`, the settings a plugin defines and what the user chose.

use std::sync::atomic::{
   AtomicBool,
   Ordering,
};

use rquickjs::{
   CatchResultExt,
   Ctx,
   Exception,
   FromJs,
   Function,
   IntoJs,
   Object,
   Value,
   object::Accessor,
};

use crate::{
   Choice,
   Chosen,
   Control,
   js::{
      Engine,
      Registry,
   },
};

impl<'js> IntoJs<'js> for Control {
   fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
      match self {
         Self::Switch(on) => on.into_js(ctx),
         Self::Text(text) | Self::Secret(text) | Self::Shortcut { keys: text, .. } => {
            text.into_js(ctx)
         },
         Self::Select { chosen, .. } => chosen.into_js(ctx),
         Self::Multi { chosen, .. } => chosen.into_js(ctx),
         Self::Number(number) => number.into_js(ctx),
         Self::Button | Self::Notice { .. } => Ok(Value::new_undefined(ctx.clone())),
      }
   }
}

impl Engine {
   pub fn set_setting(&self, plugin: &str, key: &str, value: Chosen) {
      let saved = self.with(|ctx| {
         let notice = ctx.userdata::<Registry<'_>>().is_some_and(|registry| {
            registry
               .defined
               .borrow()
               .get(plugin)
               .and_then(|list| list.iter().find(|definition| definition.key == key))
               .is_some_and(|definition| matches!(definition.kind, Kind::Notice { .. }))
         });
         // A notice carries no value, so a generic setter must not persist one
         // or run its callback.
         if notice {
            return false;
         }
         let change = ctx.userdata::<Registry<'_>>().and_then(|registry| {
            // onChange sees the value as the setting's getter reads it, so a
            // stale or reordered pick reaches the plugin the same way.
            let change = registry
               .defined
               .borrow()
               .get(plugin)
               .and_then(|list| list.iter().find(|definition| definition.key == key))
               .and_then(|definition| {
                  Some((definition.on_change.clone()?, definition.kind.current(Some(&value))))
               });
            registry
               .chosen
               .borrow_mut()
               .entry(plugin.to_owned())
               .or_default()
               .insert(key.to_owned(), value);
            redact_secrets(&registry);
            change
         });
         if let Some((callback, control)) = change
            && let Err(err) = callback.call::<_, Value<'_>>((control,)).catch(&ctx)
         {
            log::error!("[{plugin}] {key} onChange: {err}");
         }
         true
      });
      if saved {
         self.save_choices();
      }
   }

   pub fn press(&self, plugin: &str, key: &str) {
      self.with(|ctx| {
         let handler = ctx.userdata::<Registry<'_>>().and_then(|registry| {
            registry
               .defined
               .borrow()
               .get(plugin)?
               .iter()
               .find(|definition| definition.key == key)
               .and_then(|definition| {
                  match &definition.kind {
                     Kind::Button(handler) => Some(handler.clone()),
                     _ => None,
                  }
               })
         });
         if let Some(handler) = handler
            && let Err(err) = handler.call::<_, ()>(()).catch(&ctx)
         {
            log::error!("[{plugin}] {key}: {err}");
         }
      });
   }
}

/// One setting a plugin defined with `phoenix.settings.define`.
pub struct Definition<'js> {
   pub key:         String,
   pub title:       String,
   pub description: Option<String>,
   pub kind:        Kind<'js>,
   /// A text setting edited over several lines.
   pub multiline:   bool,
   writable_text:   bool,
   on_change:       Option<Function<'js>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WritableKind {
   Switch,
   Select,
   Text,
}

impl Definition<'_> {
   const fn writable_kind(&self) -> Option<WritableKind> {
      match self.kind {
         Kind::Switch(_) => Some(WritableKind::Switch),
         Kind::Select { .. } => Some(WritableKind::Select),
         Kind::Text(_) if self.writable_text => Some(WritableKind::Text),
         _ => None,
      }
   }
}

/// A setting's type with its default, or a button's handler.
pub enum Kind<'js> {
   Switch(bool),
   Text(String),
   Secret(String),
   Select {
      options: Vec<Choice>,
      default: String,
   },
   Multi {
      options: Vec<Choice>,
      default: Vec<String>,
   },
   Number(f64),
   Button(Function<'js>),
   Notice {
      danger: bool,
   },
}

impl Kind<'_> {
   /// The user's choice when it has this kind's type, else the default.
   pub fn current(&self, chosen: Option<&Chosen>) -> Control {
      match (self, chosen) {
         (Self::Switch(_), Some(Chosen::Switch(on))) => Control::Switch(*on),
         (Self::Switch(default), _) => Control::Switch(*default),
         (Self::Text(_), Some(Chosen::Text(text))) => Control::Text(text.clone()),
         (Self::Text(default), _) => Control::Text(default.clone()),
         (Self::Secret(_), Some(Chosen::Text(text))) => Control::Secret(text.clone()),
         (Self::Secret(default), _) => Control::Secret(default.clone()),
         (Self::Select { options, default }, chosen) => {
            let chosen = match chosen {
               Some(Chosen::Text(value)) if options.iter().any(|choice| choice.value == *value) => {
                  value.clone()
               },
               _ => default.clone(),
            };
            Control::Select {
               options: options.clone(),
               chosen,
            }
         },
         (Self::Multi { options, default }, chosen) => {
            let picked = match chosen {
               Some(Chosen::List(values)) => values.as_slice(),
               _ => default.as_slice(),
            };
            Control::Multi {
               chosen:  options
                  .iter()
                  .filter(|choice| picked.contains(&choice.value))
                  .map(|choice| choice.value.clone())
                  .collect(),
               options: options.clone(),
            }
         },
         (Self::Number(_), Some(Chosen::Number(number))) => Control::Number(*number),
         (Self::Number(default), _) => Control::Number(*default),
         (Self::Button(_), _) => Control::Button,
         (Self::Notice { danger }, _) => Control::Notice { danger: *danger },
      }
   }
}

pub fn settings_object<'js>(ctx: &Ctx<'js>, plugin: &str) -> rquickjs::Result<Object<'js>> {
   let settings = Object::new(ctx.clone())?;
   let name = plugin.to_owned();
   settings.set(
      "define",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, schema: Object<'js>| {
         define(&ctx, &name, &schema)
      })?,
   )?;
   let name = plugin.to_owned();
   settings.set(
      "requestRestart",
      Function::new(ctx.clone(), move || crate::request_restart(&name))?,
   )?;
   let name = plugin.to_owned();
   settings.set(
      "cancelRestart",
      Function::new(ctx.clone(), move || crate::cancel_restart(&name))?,
   )?;
   Ok(settings)
}

/// Hands every secret setting's current value to the logger to scrub.
fn redact_secrets(registry: &Registry<'_>) {
   let chosen = registry.chosen.borrow();
   let secrets = registry
      .defined
      .borrow()
      .iter()
      .flat_map(|(plugin, definitions)| {
         let picked = chosen.get(plugin);
         definitions.iter().filter_map(move |definition| {
            match definition
               .kind
               .current(picked.and_then(|values| values.get(&definition.key)))
            {
               Control::Secret(value) => Some(value),
               _ => None,
            }
         })
      })
      .collect::<Vec<String>>();
   crate::console::redact(crate::console::Owner::Js, secrets);
}

/// The kind of setting `key` that `spec` describes.
fn setting_kind<'js>(ctx: &Ctx<'js>, key: &str, spec: &Object<'js>) -> rquickjs::Result<Kind<'js>> {
   Ok(match spec.get::<_, String>("type")?.as_str() {
      "switch" => Kind::Switch(spec.get::<_, Option<bool>>("default")?.unwrap_or_default()),
      "text" => {
         Kind::Text(
            spec
               .get::<_, Option<String>>("default")?
               .unwrap_or_default(),
         )
      },
      "secret" => {
         Kind::Secret(
            spec
               .get::<_, Option<String>>("default")?
               .unwrap_or_default(),
         )
      },
      "select" => {
         let options = choices(spec)?;
         let Some(first) = options.first() else {
            return Err(Exception::throw_type(
               ctx,
               &format!("setting {key}: a select needs at least one option"),
            ));
         };
         let default = spec
            .get::<_, Option<String>>("default")?
            .unwrap_or_else(|| first.value.clone());
         Kind::Select { options, default }
      },
      "multiselect" => {
         Kind::Multi {
            options: choices(spec)?,
            default: spec
               .get::<_, Option<Vec<String>>>("default")?
               .unwrap_or_default(),
         }
      },
      "number" => Kind::Number(spec.get::<_, Option<f64>>("default")?.unwrap_or_default()),
      "button" => Kind::Button(spec.get("onPress")?),
      "notice" => {
         Kind::Notice {
            danger: match spec.get::<_, Option<String>>("variant")?.as_deref() {
               None => false,
               Some("danger") => true,
               Some(other) => {
                  return Err(Exception::throw_type(
                     ctx,
                     &format!("setting {key}: unknown notice variant {other:?}, expected danger"),
                  ));
               },
            },
         }
      },
      other => {
         return Err(Exception::throw_type(
            ctx,
            &format!(
               "setting {key}: unknown type {other:?}, expected switch, text, secret, select, \
                multiselect, number, button or notice"
            ),
         ));
      },
   })
}

/// A select or multiselect's options.
fn choices(spec: &Object<'_>) -> rquickjs::Result<Vec<Choice>> {
   spec
      .get::<_, Vec<Object<'_>>>("options")?
      .into_iter()
      .map(|option| {
         let value: String = option.get("value")?;
         let label = option.get::<_, Option<String>>("label")?;
         Ok(Choice {
            label: label.unwrap_or_else(|| value.clone()),
            value,
         })
      })
      .collect()
}

/// Whether a save of the chosen values is waiting for the engine.
static SAVE_QUEUED: AtomicBool = AtomicBool::new(false);
const MAX_WRITABLE_TEXT_BYTES: usize = 64 * 1024;

/// Saves and redraws a choice assigned by its owning plugin without running `onChange`.
fn choose(
   ctx: &Ctx<'_>,
   plugin: &str,
   key: &str,
   kind: WritableKind,
   value: Chosen,
) -> rquickjs::Result<()> {
   let registry = ctx
      .userdata::<Registry<'_>>()
      .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?;
   {
      let defined = registry.defined.borrow();
      let current = defined
         .get(plugin)
         .and_then(|list| list.iter().find(|definition| definition.key == key))
         .filter(|definition| definition.writable_kind() == Some(kind));
      match (current.map(|definition| &definition.kind), &value) {
         (Some(Kind::Switch(_)), Chosen::Switch(_)) => {},
         (Some(Kind::Select { options, .. }), Chosen::Text(value)) => {
            if !options.iter().any(|choice| choice.value == *value) {
               return Err(Exception::throw_type(
                  ctx,
                  &format!("setting {key}: value is not one of its options"),
               ));
            }
         },
         (Some(Kind::Text(_)), Chosen::Text(value)) => {
            if value.len() > MAX_WRITABLE_TEXT_BYTES {
               return Err(Exception::throw_type(
                  ctx,
                  &format!("setting {key}: text exceeds {MAX_WRITABLE_TEXT_BYTES} UTF-8 bytes"),
               ));
            }
         },
         _ => {
            return Err(Exception::throw_type(
               ctx,
               &format!("setting {key}: no longer writable as declared"),
            ));
         },
      }
   }
   // Saving waits for the engine this call holds. Queue it before publishing
   // the choice so a failure to start the worker leaves the value unchanged.
   // Clear the flag before saving so writes during disk I/O queue a new save.
   if !SAVE_QUEUED.swap(true, Ordering::AcqRel)
      && let Err(err) = std::thread::Builder::new().spawn(|| {
         SAVE_QUEUED.store(false, Ordering::Release);
         if let Some(engine) = crate::engine() {
            engine.save_choices();
         }
         crate::refresh_settings();
      })
   {
      SAVE_QUEUED.store(false, Ordering::Release);
      return Err(Exception::throw_internal(
         ctx,
         &format!("saving setting {key}: {err}"),
      ));
   }
   registry
      .chosen
      .borrow_mut()
      .entry(plugin.to_owned())
      .or_default()
      .insert(key.to_owned(), value);
   Ok(())
}

/// Records `schema` as the plugin's settings and returns an object with one
/// getter per non-button key that reads the user's current choice.
fn define<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   schema: &Object<'js>,
) -> rquickjs::Result<Object<'js>> {
   let mut definitions = Vec::new();
   for entry in schema.props::<String, Object<'js>>() {
      let (key, spec) = entry?;
      let kind = setting_kind(ctx, &key, &spec)?;
      let writable_text = matches!(kind, Kind::Text(_))
         && spec.get::<_, Value<'js>>("writable")?.as_bool() == Some(true);
      definitions.push(Definition {
         title: spec.get("title")?,
         description: spec.get("description")?,
         multiline: spec
            .get::<_, Option<bool>>("multiline")?
            .unwrap_or_default(),
         writable_text,
         on_change: spec.get("onChange")?,
         kind,
         key,
      });
   }

   let values = Object::new(ctx.clone())?;
   for definition in &definitions {
      if matches!(definition.kind, Kind::Button(_) | Kind::Notice { .. }) {
         continue;
      }
      let (owner, key) = (plugin.to_owned(), definition.key.clone());
      let read = move |ctx: Ctx<'js>| -> rquickjs::Result<Value<'js>> {
         let registry = ctx
            .userdata::<Registry<'js>>()
            .ok_or_else(|| Exception::throw_internal(&ctx, "no registry"))?;
         let defined = registry.defined.borrow();
         let chosen = registry.chosen.borrow();
         let Some(definition) = defined
            .get(&owner)
            .and_then(|list| list.iter().find(|definition| definition.key == key))
         else {
            return Ok(Value::new_undefined(ctx.clone()));
         };
         let picked = chosen.get(&owner).and_then(|values| values.get(&key));
         definition.kind.current(picked).into_js(&ctx)
      };
      if let Some(kind) = definition.writable_kind() {
         let (plugin, key) = (plugin.to_owned(), definition.key.clone());
         let write = move |ctx: Ctx<'js>, value: Value<'js>| {
            let value = match kind {
               WritableKind::Switch => Chosen::Switch(bool::from_js(&ctx, value)?),
               WritableKind::Select | WritableKind::Text => {
                  Chosen::Text(String::from_js(&ctx, value)?)
               },
            };
            choose(&ctx, &plugin, &key, kind, value)
         };
         values.prop(
            definition.key.as_str(),
            Accessor::new(read, write).enumerable(),
         )?;
      } else {
         values.prop(
            definition.key.as_str(),
            Accessor::new_get(read).enumerable(),
         )?;
      }
   }
   ctx.userdata::<Registry<'js>>()
      .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?
      .defined
      .borrow_mut()
      .insert(plugin.to_owned(), definitions);
   if let Some(registry) = ctx.userdata::<Registry<'js>>() {
      redact_secrets(&registry);
   }
   Ok(values)
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn switch_assignment_is_typed_and_scoped_to_the_plugin() {
      let engine = Engine::new(&phoenix_sigs::registry::GatewayRegistry::default())
         .expect("engine initializes");
      engine.with(|ctx| {
         let verify = ctx
            .eval::<Function<'_>, _>(
               r#"(settings, other) => {
                  "use strict";
                  let changes = 0;
                  const spec = {type: "switch", title: "Enabled", onChange() { changes++ }};
                  const mode = {
                     type: "select", title: "Mode", options: [{value: "a"}, {value: "b"}],
                     onChange() { changes++ }
                  };
                  const values = settings.define({enabled: spec, mode});
                  const otherValues = other.define({enabled: spec});
                  if (values.enabled !== false) throw new Error("expected the default");
                  values.enabled = true;
                  if (values.enabled !== true || otherValues.enabled !== false || changes !== 0)
                     throw new Error("assignment must update only this setting");
                  let rejected = false;
                  try { values.enabled = "false" } catch (_) { rejected = true }
                  if (!rejected || values.enabled !== true)
                     throw new Error("non-boolean assignment must leave the switch unchanged");
                  values.mode = "b";
                  rejected = false;
                  try { values.mode = "missing" } catch (_) { rejected = true }
                  if (!rejected || values.mode !== "b" || changes !== 0)
                     throw new Error("select assignment should still validate options");
                  if (settings.define({enabled: spec}).enabled !== true)
                     throw new Error("the saved choice must survive redefinition");
                  settings.define({enabled: {type: "text", title: "Label"}});
                  rejected = false;
                  try { values.enabled = false } catch (_) { rejected = true }
                  if (!rejected) throw new Error("a stale accessor must not write a different kind");
               }"#,
            )
            .unwrap();
         verify
            .call::<_, ()>((
               settings_object(&ctx, "switch-fixture").unwrap(),
               settings_object(&ctx, "other-fixture").unwrap(),
            ))
            .catch(&ctx)
            .unwrap();
      });
   }

   #[test]
   fn text_assignment_is_opt_in_bounded_and_scoped_to_its_declared_kind() {
      let engine = Engine::new(&phoenix_sigs::registry::GatewayRegistry::default())
         .expect("engine initializes");
      engine.with(|ctx| {
         let verify = ctx
            .eval::<Function<'_>, _>(
               r#"(settings, other) => {
                  "use strict";
                  let changes = 0;
                  const spec = {type: "text", title: "Rules", default: "[]", onChange() { changes++ }};
                  const writable = {...spec, writable: true};
                  const secret = {...writable, type: "secret", default: "masked"};
                  const select = {type: "select", title: "Mode", options: [{value: "[]"}]};
                  const values = settings.define({
                     rules: writable, ordinary: spec, secret, mode: select,
                     wrongFlag: {...spec, writable: "true"},
                  });
                  const otherValues = other.define({rules: writable});
                  const assign = key => Object.getOwnPropertyDescriptor(values, key).set;
                  if (typeof assign("rules") !== "function" || assign("ordinary") || assign("secret") || assign("wrongFlag"))
                     throw new Error("only opted-in ordinary text should have a setter");

                  const boundary = "\u00e9".repeat(32768);
                  values.rules = boundary;
                  if (values.rules !== boundary || otherValues.rules !== "[]" || changes !== 0)
                     throw new Error("assignment must update only this setting without onChange");
                  function rejects(action, expected) {
                     try {
                        action();
                     } catch (error) {
                        if (!(error instanceof TypeError) || (expected && !error.message.includes(expected))
                            || error.message.includes("private-test-value"))
                           throw new Error("unexpected assignment error");
                        return;
                     }
                     throw new Error("assignment should have been rejected");
                  }
                  rejects(() => { values.rules = boundary + "private-test-value"; }, "65536 UTF-8 bytes");
                  rejects(() => { values.rules = {toString() { return "private-test-value"; }}; });
                  rejects(() => { values.mode = "private-test-value"; }, "not one of its options");
                  if (values.rules !== boundary || values.mode !== "[]")
                     throw new Error("rejected values must leave the settings unchanged");
                  if (settings.define({rules: writable}).rules !== boundary)
                     throw new Error("the saved choice must survive redefinition");

                  const next = settings.define({rules: spec, mode: writable});
                  rejects(() => { values.rules = "[]"; }, "no longer writable");
                  rejects(() => { values.mode = "[]"; }, "no longer writable");
                  if (next.rules !== boundary || typeof Object.getOwnPropertyDescriptor(next, "rules").set !== "undefined")
                     throw new Error("removing the opt-in must remove write access");
                  const choice = settings.define({rules: select});
                  rejects(() => { values.rules = "[]"; }, "no longer writable");
                  if (choice.rules !== "[]") throw new Error("text must not affect a replacement select");
                  const masked = settings.define({rules: secret});
                  rejects(() => { values.rules = "[]"; }, "no longer writable");
                  if (masked.rules !== boundary)
                     throw new Error("the stale accessor must not affect the replacement definition");
               }"#,
            )
            .unwrap();
         verify
            .call::<_, ()>((
               settings_object(&ctx, "text-fixture").unwrap(),
               settings_object(&ctx, "other-text-fixture").unwrap(),
            ))
            .catch(&ctx)
            .unwrap();
      });
   }

   #[test]
   fn assigned_plain_text_reaches_settings_ui_and_reloads_from_choices() {
      use crate::js::{Choices, Loaded, Origin};
      use std::borrow::Cow;

      const PLUGIN: &str = "text-cloud-fixture";
      const RULES: &str = r#"[{"find":"bonjour","replace":"salut"}]"#;
      let events = phoenix_sigs::registry::GatewayRegistry::default();
      let mut engine = Engine::new(&events).expect("engine initializes");
      engine.plugins.insert(PLUGIN.to_owned(), Loaded::new(String::new(), Origin::Installed));

      let serialized = engine.with(|ctx| {
         let set = ctx
            .eval::<Function<'_>, _>(
               r#"(settings, rules) => {
                  const fields = settings.define({
                     textReplaceStringRules: {
                        type: "text", title: "Rules", default: "[]", multiline: true, writable: true,
                        onChange() { throw new Error("assignment must skip onChange"); },
                     },
                  });
                  fields.textReplaceStringRules = rules;
               }"#,
            )
            .unwrap();
         set.call::<_, ()>((settings_object(&ctx, PLUGIN).unwrap(), RULES))
            .catch(&ctx)
            .unwrap();
         let registry = ctx.userdata::<Registry<'_>>().unwrap();
         let chosen = registry.chosen.borrow();
         serde_json::to_string(&Choices { settings: Cow::Borrowed(&chosen), ..Choices::default() })
            .unwrap()
      });
      let plugin = engine.plugins().pop().unwrap();
      assert_eq!(plugin.settings[0].control, Control::Text(RULES.to_owned()));
      assert!(plugin.settings[0].multiline);

      let restored = Engine::new(&events).expect("engine initializes after restart");
      let choices = serde_json::from_str::<Choices<'_>>(&serialized).unwrap().settings.into_owned();
      restored.with(|ctx| {
         *ctx.userdata::<Registry<'_>>().unwrap().chosen.borrow_mut() = choices;
         let read = ctx
            .eval::<Function<'_>, _>(
               r#"settings => settings.define({
                  textReplaceStringRules: {type: "text", title: "Rules", default: "[]"},
               }).textReplaceStringRules"#,
            )
            .unwrap();
         assert_eq!(
            read.call::<_, String>((settings_object(&ctx, PLUGIN).unwrap(),)).unwrap(),
            RULES
         );
      });
   }
}
