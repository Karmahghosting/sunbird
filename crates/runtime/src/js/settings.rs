//! `phoenix.settings`, the settings a plugin defines and what the user chose.

use std::sync::{
   Arc,
   atomic::{AtomicBool, Ordering},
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
   object::{Accessor, Filter},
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
         Self::Text(text)
         | Self::Color(text)
         | Self::Secret(text)
         | Self::Shortcut { keys: text, .. } => text.into_js(ctx),
         Self::Select { chosen, .. } => chosen.into_js(ctx),
         Self::Multi { chosen, .. } => chosen.into_js(ctx),
         Self::Number(number) | Self::Slider { value: number, .. } => number.into_js(ctx),
         Self::Button | Self::Notice { .. } => Ok(Value::new_undefined(ctx.clone())),
      }
   }
}

impl Engine {
   pub fn set_setting(&self, plugin: &str, key: &str, value: Chosen) {
      if self.apply_user_choice(plugin, key, value) {
         self.save_choices();
      }
   }

   fn apply_user_choice(&self, plugin: &str, key: &str, value: Chosen) -> bool {
      self.with(|ctx| {
         let Some(registry) = ctx.userdata::<Registry<'_>>() else {
            return false;
         };
         let change = {
            let defined = registry.defined.borrow();
            let Some(definition) = defined
               .get(plugin)
               .and_then(|list| list.iter().find(|d| d.key == key))
            else {
               return false;
            };
            let Some(value) = definition.accept(value) else {
               return false;
            };
            let change = definition
               .on_change
               .clone()
               .map(|callback| (callback, definition.current(Some(&value))));
            registry
               .chosen
               .borrow_mut()
               .entry(plugin.to_owned())
               .or_default()
               .insert(key.to_owned(), value);
            change
         };
         redact_secrets(&registry);
         if let Some((callback, control)) = change
            && let Err(err) = callback.call::<_, Value<'_>>((control,)).catch(&ctx)
         {
            log::error!("[{plugin}] {key} onChange: {err}");
         }
         true
      })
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
               .and_then(|definition| definition.on_press.clone())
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
   pub kind:        Control,
   on_press:        Option<Function<'js>>,
   /// A text setting edited over several lines.
   pub multiline:   bool,
   writable_text:   bool,
   number_bounds:   Option<Arc<NumberBounds>>,
   on_change:       Option<Function<'js>>,
}

enum WritableKind {
   Switch,
   Color,
   Slider,
   Select,
   Text,
   Number(Arc<NumberBounds>),
}

impl Definition<'_> {
   fn writable_kind(&self) -> Option<WritableKind> {
      match &self.kind {
         Control::Switch(_) => Some(WritableKind::Switch),
         Control::Select { .. } => Some(WritableKind::Select),
         Control::Text(_) if self.writable_text => Some(WritableKind::Text),
         Control::Number(_) => self.number_bounds.clone().map(WritableKind::Number),
         Control::Slider { .. } => Some(WritableKind::Slider),
         Control::Color(_) => Some(WritableKind::Color),
         _ => None,
      }
   }

   fn in_bounds(&self, value: &Chosen) -> bool {
      self.number_bounds.as_ref().is_none_or(|bounds| {
         matches!(value, Chosen::Number(number) if bounds.contains(*number))
      })
   }

   fn accept(&self, value: Chosen) -> Option<Chosen> {
      if !self.in_bounds(&value) {
         return None;
      }
      self.kind.accept(value)
   }

   pub(super) fn current(&self, value: Option<&Chosen>) -> Control {
      self.kind.current(value.filter(|chosen| self.in_bounds(chosen)))
   }
}

pub struct NumberBounds {
   min: f64,
   max: f64,
}

impl NumberBounds {
   fn contains(&self, value: f64) -> bool {
      value.is_finite() && (self.min..=self.max).contains(&value)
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
fn setting_kind<'js>(ctx: &Ctx<'js>, key: &str, spec: &Object<'js>) -> rquickjs::Result<(Control, Option<Arc<NumberBounds>>)> {
   let kind = spec.get::<_, String>("type")?;
   let invalid = || {
      Exception::throw_type(
         ctx,
         &format!("setting {key}: invalid {kind} default or range"),
      )
   };
   let control = match kind.as_str() {
      "switch" => Control::Switch(spec.get::<_, Option<bool>>("default")?.unwrap_or_default()),
      "text" => {
         Control::Text(
            spec
               .get::<_, Option<String>>("default")?
               .unwrap_or_default(),
         )
      },
      "secret" => {
         Control::Secret(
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
         Control::Select {
            options,
            chosen: default,
         }
      },
      "multiselect" => {
         let options = choices(spec)?;
         let default = spec
            .get::<_, Option<Vec<String>>>("default")?
            .unwrap_or_default();
         Control::multiselect(options, &default)
      },
      // Explicit writable numbers use strict bounds and never clamp. The upstream
      // min/max shorthand without a writable flag remains a slider.
      "number" if spec.contains_key("writable")? => return number_kind(ctx, key, spec),
      "number" | "slider" => {
         let default = spec.get::<_, Option<f64>>("default")?.unwrap_or_default();
         let min = spec.get::<_, Option<f64>>("min")?;
         let max = spec.get::<_, Option<f64>>("max")?;
         let step = spec.get::<_, Option<f64>>("step")?;
         match (min, max, step) {
            (None, None, None) if kind == "number" && default.is_finite() => {
               Control::Number(default)
            },
            (Some(min), Some(max), step) => {
               Control::slider(default, min, max, step.unwrap_or((max - min) / 100.0))
                  .ok_or_else(invalid)?
            },
            _ => return Err(invalid()),
         }
      },
      "color" => {
         let text = spec.get::<_, String>("default")?;
         Control::Color(crate::settings::color(&text).ok_or_else(invalid)?)
      },
      "button" => Control::Button,
      "notice" => {
         Control::Notice {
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
                multiselect, number, slider, color, button or notice"
            ),
         ));
      },
   };
   Ok((control, None))
}

fn number_kind<'js>(ctx: &Ctx<'js>, key: &str, spec: &Object<'js>) -> rquickjs::Result<(Control, Option<Arc<NumberBounds>>)> {
   let fields = spec.own_keys::<String>(Filter::new().string()).collect::<rquickjs::Result<Vec<_>>>()?;
   let owns = |name: &str| fields.iter().any(|field| field == name);
   if owns("writable") && spec.get::<_, Value<'js>>("writable")?.as_bool() == Some(true) {
      let number = |name: &str| -> rquickjs::Result<Option<f64>> {
         if !owns(name) {
            return Ok(None);
         }
         Ok(spec.get::<_, Value<'js>>(name)?.as_number().filter(|value| value.is_finite()))
      };
      if let (Some(min), Some(max), Some(default)) = (number("min")?, number("max")?, number("default")?) {
         let bounds = NumberBounds { min, max };
         if bounds.contains(default) {
            return Ok((Control::Number(default), Some(Arc::new(bounds))));
         }
      }
      return Err(Exception::throw_type(
         ctx,
         &format!("setting {key}: writable numbers need finite min, max and default with min <= default <= max"),
      ));
   }

   let default = spec.get::<_, Option<f64>>("default")?.unwrap_or_default();
   if !default.is_finite() {
      return Err(Exception::throw_type(ctx, &format!("setting {key}: invalid number default")));
   }
   Ok((Control::Number(default), None))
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
   kind: &WritableKind,
   value: Chosen,
) -> rquickjs::Result<()> {
   let registry = ctx
      .userdata::<Registry<'_>>()
      .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?;
   let value = {
      let defined = registry.defined.borrow();
      let current = defined
         .get(plugin)
         .and_then(|list| list.iter().find(|definition| definition.key == key));
      match (current, kind, &value) {
         (Some(Definition { kind: Control::Switch(_), .. }), WritableKind::Switch, Chosen::Switch(_))
         | (Some(Definition { kind: Control::Color(_), .. }), WritableKind::Color, Chosen::Text(_))
         | (Some(Definition { kind: Control::Slider { .. }, .. }), WritableKind::Slider, Chosen::Number(_)) => {},
         (Some(Definition { kind: Control::Select { options, .. }, .. }), WritableKind::Select, Chosen::Text(value)) => {
            if !options.iter().any(|choice| choice.value == *value) {
               return Err(Exception::throw_type(
                  ctx,
                  &format!("setting {key}: value is not one of its options"),
               ));
            }
         },
         (Some(Definition { kind: Control::Text(_), writable_text: true, .. }), WritableKind::Text, Chosen::Text(value)) => {
            if value.len() > MAX_WRITABLE_TEXT_BYTES {
               return Err(Exception::throw_type(
                  ctx,
                  &format!("setting {key}: text exceeds {MAX_WRITABLE_TEXT_BYTES} UTF-8 bytes"),
               ));
            }
         },
         (
            Some(Definition { kind: Control::Number(_), number_bounds: Some(current), .. }),
            WritableKind::Number(expected),
            Chosen::Number(value),
         ) if Arc::ptr_eq(current, expected) => {
            if !current.contains(*value) {
               return Err(Exception::throw_type(
                  ctx,
                  &format!("setting {key}: expected a finite number within its declared bounds"),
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
      current.and_then(|definition| definition.accept(value))
         .ok_or_else(|| Exception::throw_type(ctx, &format!("setting {key}: invalid assignment")))?
   };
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
      let (kind, number_bounds) = setting_kind(ctx, &key, &spec)?;
      let writable_text = matches!(kind, Control::Text(_))
         && spec.get::<_, Value<'js>>("writable")?.as_bool() == Some(true);
      definitions.push(Definition {
         title: spec.get("title")?,
         description: spec.get("description")?,
         multiline: spec
            .get::<_, Option<bool>>("multiline")?
            .unwrap_or_default(),
         writable_text,
         number_bounds,
         on_change: spec.get("onChange")?,
         on_press: if matches!(kind, Control::Button) {
            Some(spec.get("onPress")?)
         } else {
            None
         },
         kind,
         key,
      });
   }

   let values = Object::new(ctx.clone())?;
   for definition in &definitions {
      if matches!(definition.kind, Control::Button | Control::Notice { .. }) {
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
         definition.current(picked).into_js(&ctx)
      };
      if let Some(kind) = definition.writable_kind() {
         let (plugin, key) = (plugin.to_owned(), definition.key.clone());
         let write = move |ctx: Ctx<'js>, value: Value<'js>| {
            let value = match &kind {
               WritableKind::Switch => Chosen::Switch(bool::from_js(&ctx, value)?),
               WritableKind::Number(_) | WritableKind::Slider => Chosen::Number(
                  value.as_number().ok_or_else(|| Exception::throw_type(
                     &ctx, &format!("setting {key}: expected a number"),
                  ))?,
               ),
               WritableKind::Select | WritableKind::Text | WritableKind::Color => {
                  Chosen::Text(String::from_js(&ctx, value)?)
               },
            };
            choose(&ctx, &plugin, &key, &kind, value)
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
   let registry = ctx
      .userdata::<Registry<'js>>()
      .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?;
   registry
      .defined
      .borrow_mut()
      .insert(plugin.to_owned(), definitions);
   redact_secrets(&registry);
   Ok(values)
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn validates_settings_before_changing_the_page_or_saving() {
      let engine = Engine::new(&phoenix_sigs::registry::GatewayRegistry::default()).unwrap();
      engine.with(|ctx| {
         let verify = ctx.eval::<Function<'_>, _>(r##"settings => {
            function rejects(f) {
               try { f() } catch (error) { if (error instanceof TypeError) return; throw error }
               throw Error("expected TypeError")
            }
            const values = settings.define({
               zoom: {type: "slider", title: "Zoom", min: 1, max: 50, step: .5},
               tint: {type: "color", title: "Tint", default: "#FFab01"}
            });
            if (values.zoom !== 1 || values.tint !== "#ffab01") throw Error("bad defaults");
            for (const spec of [{type: "unknown"}, {type: "slider", min: 1}, {type: "number", default: NaN},
                  {type: "number", min: 1, max: 1}, {type: "color", default: "#fake00"}])
               rejects(() => settings.define({x: {...spec, title: "Invalid"}}));
            values.zoom = 100;
            values.tint = "#aBc987";
            rejects(() => values.zoom = NaN);
            rejects(() => values.zoom = Infinity);
            rejects(() => values.tint = "#abc");
            if (values.zoom !== 50 || values.tint !== "#abc987") throw Error("bad write");
            const smaller = settings.define({zoom: {type: "number", title: "Zoom", min: 1, max: 3}});
            if (smaller.zoom !== 3) throw Error("bad restore");
         }"##).unwrap();
         verify.call::<_, ()>((settings_object(&ctx, "controls").unwrap(),)).catch(&ctx).unwrap();
      });
   }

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
   fn bounded_number_assignment_is_strict_and_scoped_to_its_definition() {
      let engine = Engine::new(&phoenix_sigs::registry::GatewayRegistry::default())
         .expect("engine initializes");
      engine.with(|ctx| {
         let verify = ctx.eval::<Function<'_>, _>(
            r#"(settings, other) => {
               "use strict";
               let changes = 0;
               const spec = {
                  type: "number", title: "Volume", writable: true, min: 0, max: 100, default: 21.5,
                  onChange() { changes++; },
               };
               function rejects(action) {
                  try { action(); } catch (error) {
                     if (error instanceof TypeError) return;
                     throw error;
                  }
                  throw new Error("expected a TypeError");
               }
               const values = settings.define({
                  volume: spec,
                  ordinary: {type: "number", title: "Ordinary", default: 16},
                  wrongFlag: {...spec, writable: "true"},
                  inheritedFlag: Object.assign(Object.create({writable: true}), {type: "number", title: "Inherited"}),
                  fixed: {...spec, min: 30, default: 30, max: 30},
               });
               const otherValues = other.define({volume: spec});
               for (const key of ["ordinary", "wrongFlag", "inheritedFlag"]) {
                  if (Object.getOwnPropertyDescriptor(values, key).set !== undefined)
                     throw new Error("expected a read-only property");
               }

               values.fixed = 30;
               rejects(() => { values.fixed = 30.5; });
               values.volume = 0;
               if (values.volume !== 0) throw new Error("expected inclusive lower bound");
               values.volume = 100;
               if (values.volume !== 100) throw new Error("expected inclusive upper bound");
               values.volume = 40.25;
               for (const bad of [NaN, Infinity, -Infinity, -0.5, 100.5, "41", true, null, 41n, new Number(41),
                  {valueOf() { throw new Error("should not coerce") }}]) {
                  rejects(() => { values.volume = bad; });
               }
               if (values.volume !== 40.25 || otherValues.volume !== 21.5 || changes !== 0)
                  throw new Error("assignment must update only this setting and skip onChange");
               for (const bad of [
                  {...spec, min: undefined}, {...spec, max: undefined}, {...spec, default: undefined},
                  {...spec, min: -Infinity}, {...spec, max: NaN}, {...spec, default: Infinity},
                  {...spec, max: "100"}, {...spec, default: new Number(40)},
                  {...spec, min: 101}, {...spec, min: 22}, {...spec, max: 20},
               ]) {
                  rejects(() => { settings.define({volume: bad}); });
               }
               for (const key of ["min", "max", "default"]) {
                  const inherited = Object.assign(Object.create({[key]: spec[key]}), spec);
                  delete inherited[key];
                  rejects(() => { settings.define({volume: inherited}); });
               }
               if (values.volume !== 40.25) throw new Error("invalid schema changed the live setting");
               values.volume = 44.25;
               const redefined = settings.define({volume: spec});
               rejects(() => { values.volume = 22; });
               if (redefined.volume !== 44.25) throw new Error("stale setters must be revoked");

               const narrowed = settings.define({volume: {...spec, min: 0, max: 30}});
               if (narrowed.volume !== 21.5) throw new Error("out-of-range saved value must read as the new default");
               rejects(() => { redefined.volume = 22; });
               if (settings.define({volume: spec}).volume !== 44.25)
                  throw new Error("matching saved choices should remain available");
            }"#,
         ).unwrap();
         verify.call::<_, ()>((
            settings_object(&ctx, "number-fixture").unwrap(),
            settings_object(&ctx, "other-number-fixture").unwrap(),
         )).catch(&ctx).unwrap();
      });
   }

   #[test]
   fn native_bounded_numbers_keep_the_existing_callback_and_persistence_rules() {
      use crate::js::{Choices, Loaded, Origin};
      use std::{borrow::Cow, sync::Mutex};

      const PLUGIN: &str = "native-number-fixture";
      let events = phoenix_sigs::registry::GatewayRegistry::default();
      let mut engine = Engine::new(&events).expect("engine initializes");
      engine.plugins.insert(PLUGIN.to_owned(), Loaded::new(String::new(), Origin::Installed));

      let native_choices = Arc::new(Mutex::new(Vec::new()));
      let schema = r#"(onChange => ({
         ratio: {
            type: "number", title: "Ratio", writable: true, min: -1, max: 1, default: 0,
            onChange,
         },
         ordinary: {type: "number", title: "Ordinary", default: 2},
      }))"#;
      engine.with(|ctx| {
         let callbacks = Arc::clone(&native_choices);
         let callback = Function::new(ctx.clone(), move |value: f64| callbacks.lock().unwrap().push(value)).unwrap();
         let make = ctx.eval::<Function<'_>, _>(schema).unwrap();
         let spec = make.call::<_, Object<'_>>((callback,)).unwrap();
         let values = define(&ctx, PLUGIN, &spec).unwrap();
         values.set("ratio", -0.25).unwrap();
      });
      assert!(native_choices.lock().unwrap().is_empty());
      assert_eq!(engine.plugins()[0].settings[0].control, Control::Number(-0.25));
      assert!(engine.apply_user_choice(PLUGIN, "ratio", Chosen::Number(0.75)));
      assert!(engine.apply_user_choice(PLUGIN, "ordinary", Chosen::Number(10.0)));
      for bad in [Chosen::Number(1.1), Chosen::Number(f64::NAN), Chosen::Text("0".to_owned())] {
         assert!(!engine.apply_user_choice(PLUGIN, "ratio", bad));
      }
      assert_eq!(*native_choices.lock().unwrap(), vec![0.75]);
      let serialized = engine.with(|ctx| {
         let registry = ctx.userdata::<Registry<'_>>().unwrap();
         let chosen = registry.chosen.borrow();
         serde_json::to_string(&Choices { settings: Cow::Borrowed(&chosen), ..Choices::default() }).unwrap()
      });
      let restored = Engine::new(&events).expect("engine initializes after restart");
      let choices = serde_json::from_str::<Choices<'_>>(&serialized).unwrap().settings.into_owned();
      restored.with(|ctx| {
         *ctx.userdata::<Registry<'_>>().unwrap().chosen.borrow_mut() = choices;
         let make = ctx.eval::<Function<'_>, _>(schema).unwrap();
         let spec = make.call::<_, Object<'_>>((Value::new_undefined(ctx.clone()),)).unwrap();
         let values = define(&ctx, PLUGIN, &spec).unwrap();
         assert_eq!(values.get::<_, f64>("ratio").unwrap(), 0.75);
         assert_eq!(values.get::<_, f64>("ordinary").unwrap(), 10.0);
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
