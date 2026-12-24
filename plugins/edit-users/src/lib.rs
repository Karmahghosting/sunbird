use std::{
   cell::RefCell,
   collections::BTreeMap,
};

use exports::sunbird::plugin::{
   rewrite_handler::Verdict,
   ui_handler::Event,
};
use sunbird::plugin::{
   commands::{
      Argument,
      Command,
      Outcome,
      Parameter,
      ParameterKind,
      Value as Given,
      declare,
   },
   discord::{
      Interceptor,
      Request,
      Response,
      Route,
   },
   discord_write::intercept_responses,
   entities::Body,
   gateway::{
      Filter,
      Payload,
      Subscription,
      subscribe,
   },
   host::{
      current_user,
      defer,
   },
   json::{
      Kind,
      Value,
   },
   log::{
      Level,
      write,
   },
   rewrite::{
      enqueue_update,
      intercept,
   },
   storage,
   stores::{
      Cell,
      Rows,
      find_message,
      sql,
   },
   types::{
      Icon,
      Place,
   },
   ui::{
      Action,
      Align,
      Button,
      ButtonStyle,
      Choice,
      Component,
      Dialog,
      DialogSize,
      Input,
      InputStyle,
      MenuAction,
      MenuTarget,
      Mounted,
      Node,
      Space,
      Stack,
      UiError,
      add_menu_action,
      open_dialog,
   },
};
use sunbird_sdk::{
   Api,
   Event as Gateway,
};

#[derive(Clone, Copy, PartialEq, Eq, sunbird_sdk::Tag)]
enum Hook {
   Message,
   Other,
   Response,
   Connected,
   Refresh,
   Menu,
   Dialog,
   Name,
   Save,
   Reset,
   EditCommand,
   ResetCommand,
}

const STORE_KEY: &str = "edits";
/// Discord's own limit on display names.
const NAME_MAX: usize = 32;
/// Deep enough for a member list update's `ops[].items[].member.user`.
const DEPTH_MAX: u8 = 8;

/// Read on every object walked: its id, whether it is a user, and the keys
/// under which Discord nests people in the payloads hooked below.
const KEYS: [&str; 20] = [
   "id",
   "username",
   "author",
   "user",
   "users",
   "mentions",
   "referenced_message",
   "message_snapshots",
   "message",
   "messages",
   "members",
   "member",
   "guild_member",
   "recipients",
   "relationships",
   "private_channels",
   "ops",
   "items",
   "item",
   "added_members",
];

/// Where people's user objects reach the client, as no-profile-themes found.
const EVENTS: [(Hook, &str); 15] = [
   (Hook::Message, Gateway::MessageCreate.name()),
   (Hook::Message, Gateway::MessageUpdate.name()),
   (Hook::Other, Gateway::Ready.name()),
   (Hook::Other, "INITIAL_GUILD"),
   (Hook::Other, Gateway::GuildCreate.name()),
   (Hook::Other, "GUILD_MEMBER_ADD"),
   (Hook::Other, Gateway::GuildMemberUpdate.name()),
   (Hook::Other, "GUILD_MEMBERS_CHUNK"),
   (Hook::Other, "GUILD_MEMBER_LIST_UPDATE"),
   (Hook::Other, "PRESENCE_UPDATE"),
   (Hook::Other, "THREAD_MEMBERS_UPDATE"),
   (Hook::Other, Gateway::ChannelCreate.name()),
   (Hook::Other, Gateway::RelationshipAdd.name()),
   (Hook::Other, Gateway::RelationshipUpdate.name()),
   (Hook::Connected, Gateway::ReadySupplemental.name()),
];

const RESPONSES: [Api; 6] = [
   Api::Messages,
   Api::Message,
   Api::Search,
   Api::Pins,
   Api::Profile,
   Api::Relationships,
];

#[derive(Clone, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct Edit {
   name:     String,
   /// The display name Discord last sent, kept because the client's cache
   /// holds the edited one from the first rewrite on.
   original: Option<String>,
}

#[derive(Default)]
struct Edits(BTreeMap<u64, Edit>);

impl Edits {
   fn load() -> Self {
      let stored = storage::get(STORE_KEY)
         .and_then(|text| BTreeMap::<String, Edit>::parse(&text))
         .unwrap_or_default();
      Self(
         stored
            .into_iter()
            .filter_map(|(id, edit)| {
               let name = clean(&edit.name)?;
               Some((id.parse().ok()?, Edit { name, ..edit }))
            })
            .collect(),
      )
   }

   fn save(&self) {
      let stored = self
         .0
         .iter()
         .map(|(id, edit)| (id.to_string(), edit))
         .collect::<BTreeMap<_, _>>();
      if let Err(err) = storage::set(STORE_KEY, &stored.to_json()) {
         write(Level::Warn, &format!("saving names: {err:?}"));
      }
   }

   /// Notes the display names Discord sent for edited people, so a reset
   /// restores what they are called now.
   fn learn(&mut self, seen: Vec<(u64, Option<String>)>) {
      let mut changed = false;
      for (id, real) in seen {
         if let Some(edit) = self.0.get_mut(&id)
            && edit.original != real
         {
            edit.original = real;
            changed = true;
         }
      }
      if changed {
         self.save();
      }
   }
}

/// Puts each edited person's name on every user object in `value`, following
/// only the keys that hold people, and collects the names Discord sent.
fn walk(
   edits: &Edits,
   value: &Value,
   me: Option<u64>,
   depth: u8,
   seen: &mut Vec<(u64, Option<String>)>,
) {
   if depth > DEPTH_MAX {
      return;
   }
   match value.kind() {
      Kind::Array => {
         for item in value.items() {
            walk(edits, &item, me, depth + 1, seen);
         }
      },
      Kind::Object => {
         let mut fields = value.fields(&KEYS.map(str::to_owned)).into_iter();
         let id = fields.next().flatten();
         let user = fields.next().flatten().is_some();
         if user
            && let Some(id) = id.and_then(|id| id.unsigned())
            && me != Some(id)
            && let Some(edit) = edits.0.get(&id)
         {
            seen.push((id, value.get("global_name").and_then(|name| name.text())));
            value.set("global_name", &edit.name.to_json());
         }
         for child in fields.flatten() {
            walk(edits, &child, me, depth + 1, seen);
         }
      },
      _ => {},
   }
}

/// Whether a message event names anyone edited as its author, in its mentions
/// or as the author it replies to, read before walking it.
fn involves(edits: &Edits, payload: &Payload) -> bool {
   if payload.author().is_some_and(|id| edits.0.contains_key(&id)) {
      return true;
   }
   let mut fields = payload
      .json()
      .fields(&["mentions".to_owned(), "referenced_message".to_owned()])
      .into_iter();
   let mentions = fields
      .next()
      .flatten()
      .map(|list| list.items())
      .unwrap_or_default();
   let quoted = fields
      .next()
      .flatten()
      .and_then(|message| message.get("author")?.get("id")?.unsigned());
   mentions
      .iter()
      .filter_map(|user| user.get("id")?.unsigned())
      .chain(quoted)
      .any(|id| edits.0.contains_key(&id))
}

/// Trims `text` to a name Discord would take, None when nothing is left.
fn clean(text: &str) -> Option<String> {
   let name = text
      .trim()
      .chars()
      .filter(|char| !char.is_control())
      .take(NAME_MAX)
      .collect::<String>();
   let name = name.trim_end();
   (!name.is_empty()).then(|| name.to_owned())
}

struct Editing {
   user:   u64,
   draft:  String,
   dialog: Mounted,
}

#[derive(Default)]
struct State {
   edits:        Edits,
   hooks:        Vec<Subscription>,
   interceptors: Vec<Interceptor>,
   _action:      Option<Action>,
   _commands:    Vec<Command>,
   editing:      Option<Editing>,
}

thread_local! {
   static STATE: RefCell<State> = RefCell::default();
}

impl State {
   /// Hooks payloads only while someone is edited, so the plugin costs nothing
   /// otherwise.
   fn arm(&mut self) {
      if self.edits.0.is_empty() {
         self.hooks.clear();
         self.interceptors.clear();
         return;
      }
      if !self.hooks.is_empty() {
         return;
      }
      let all = Filter {
         channel: None,
         guild:   None,
         author:  None,
      };
      for (hook, event) in EVENTS {
         let hooked = if hook == Hook::Connected {
            subscribe(hook.into(), event, all)
         } else {
            intercept(hook.into(), event, all)
         };
         match hooked {
            Ok(subscription) => self.hooks.push(subscription),
            Err(err) => write(Level::Warn, &format!("{event} keeps real names: {err:?}")),
         }
      }
      self.interceptors = RESPONSES
         .into_iter()
         .map(|api| {
            intercept_responses(Hook::Response.into(), &Route {
               method:   None,
               endpoint: api.into(),
            })
         })
         .collect();
   }

   fn rewrite(&mut self, value: &Value) {
      let mut seen = Vec::new();
      walk(&self.edits, value, current_user(), 0, &mut seen);
      self.edits.learn(seen);
   }
}

fn text(rows: &Rows, column: usize) -> Option<String> {
   match rows.rows.first()?.get(column)? {
      Cell::Text(text) => Some(text.clone()),
      Cell::Blob(bytes) => String::from_utf8(bytes.clone()).ok(),
      _ => None,
   }
}

/// `(username, global_name)` as the cache holds them.
async fn cached(user: u64) -> Option<(String, Option<String>)> {
   let rows = sql(
      "SELECT json_extract(CAST(v AS TEXT), '$.username'), json_extract(CAST(v AS TEXT), \
       '$.global_name') FROM users WHERE k = ? LIMIT 1"
         .to_owned(),
      vec![format!("{user:020}")],
   )
   .await
   .ok()?;
   Some((text(&rows, 0)?, text(&rows, 1)))
}

/// Hands the client one of `user`'s newest cached messages again with `name`
/// on its author, which its stores take the name from, so it redraws them now
/// instead of on their next event. The host refuses a message holding a link
/// off Discord, so the next newest is tried.
async fn refresh(user: u64, name: Option<String>) {
   let rows = sql(
      "SELECT substr(k, -20) FROM messages WHERE json_extract(CAST(v AS TEXT), '$.author.id') = ? \
       ORDER BY substr(k, -20) DESC LIMIT 8"
         .to_owned(),
      vec![user.to_string()],
   )
   .await;
   let rows = match rows {
      Ok(rows) => rows,
      Err(err) => {
         write(Level::Warn, &format!("finding a message to redraw: {err}"));
         return;
      },
   };
   for row in rows.rows {
      let Some(Cell::Text(id)) = row.into_iter().next() else {
         continue;
      };
      let Ok(id) = id.parse() else {
         continue;
      };
      let Some(copy) = find_message(id)
         .await
         .and_then(|message| message.detach().ok())
      else {
         continue;
      };
      let Some(author) = copy.json().get("author") else {
         continue;
      };
      author.set("global_name", &name.to_json());
      if enqueue_update(&copy).is_ok() {
         return;
      }
   }
}

async fn refresh_all() {
   let edited = STATE.with_borrow(|state| {
      state
         .edits
         .0
         .iter()
         .map(|(id, edit)| (*id, edit.name.clone()))
         .collect::<Vec<_>>()
   });
   for (user, name) in edited {
      refresh(user, Some(name)).await;
   }
}

/// Shows `user` as `name` from now on, or as themselves again when `name` is
/// blank.
async fn save(user: u64, name: &str) -> Option<String> {
   let Some(name) = clean(name) else {
      reset(user).await;
      return None;
   };
   let known =
      STATE.with_borrow(|state| state.edits.0.get(&user).map(|edit| edit.original.clone()));
   let original = match known {
      Some(original) => original,
      None => cached(user).await.and_then(|(_, global)| global),
   };
   STATE.with_borrow_mut(|state| {
      state.edits.0.insert(user, Edit {
         name: name.clone(),
         original,
      });
      state.edits.save();
      state.arm();
   });
   refresh(user, Some(name.clone())).await;
   Some(name)
}

async fn reset(user: u64) -> bool {
   let removed = STATE.with_borrow_mut(|state| {
      let removed = state.edits.0.remove(&user)?;
      state.edits.save();
      state.arm();
      Some(removed)
   });
   let Some(removed) = removed else {
      return false;
   };
   refresh(user, removed.original).await;
   true
}

fn node(tag: Hook, component: &Component) -> Result<Node, UiError> {
   Node::create(tag.into(), component)
}

fn open_editor(user: u64, current: &str, real: &str) -> Result<Editing, UiError> {
   let stack = |align| {
      Component::Column(Stack {
         gap: Space::Sm,
         align,
         wrap: false,
      })
   };
   let root = node(Hook::Dialog, &stack(Align::Stretch))?;
   root.insert(
      &node(
         Hook::Name,
         &Component::Input(Input {
            initial:     current.to_owned(),
            placeholder: real.to_owned(),
            style:       InputStyle::Plain,
            multiline:   false,
         }),
      )?,
      None,
   );
   let footer = node(
      Hook::Dialog,
      &Component::Row(Stack {
         gap:   Space::Sm,
         align: Align::Center,
         wrap:  false,
      }),
   )?;
   for (tag, label, style) in [
      (Hook::Reset, "Reset", ButtonStyle::Secondary),
      (Hook::Save, "Save", ButtonStyle::Primary),
   ] {
      footer.insert(
         &node(
            tag,
            &Component::Button(Button {
               label: label.to_owned(),
               icon: None,
               style,
               active: false,
               disabled: false,
            }),
         )?,
         None,
      );
   }
   let dialog = open_dialog(
      &Dialog {
         title:    "Edit Name".to_owned(),
         subtitle: Some("Only you see this name. Leave it empty to show their own.".to_owned()),
         size:     DialogSize::Small,
      },
      &root,
      Some(&footer),
   )?;
   Ok(Editing {
      user,
      draft: current.to_owned(),
      dialog,
   })
}

fn user_of(arguments: &[Argument]) -> Option<u64> {
   arguments.iter().find_map(|argument| {
      match argument.value {
         Given::User(id) => Some(id),
         _ => None,
      }
   })
}

fn parameter(name: &str, description: &str, kind: ParameterKind) -> Parameter {
   Parameter {
      name: name.to_owned(),
      description: description.to_owned(),
      kind,
      required: true,
   }
}

struct EditUsers;

#[sunbird_sdk::plugin(
   grants: [rewrite, discord_write],
   description: "Gives people a name only you see, from the menu on them or /editname",
   version: "0.1.0",
   author: "Bilgi, based on Vencord's EditUsers by V",
   tags: Hook,
)]
impl Plugin for EditUsers {
   async fn init() -> Result<(), String> {
      let row = MenuAction {
         row:         Choice {
            label:  "Edit Name".to_owned(),
            icon:   Some(Icon::Mana("Pencil".to_owned())),
            danger: false,
         },
         priority:    0,
         conditional: true,
         children:    Vec::new(),
      };
      let action = add_menu_action(Hook::Menu.into(), MenuTarget::User, &row)
         .inspect_err(|err| {
            write(
               Level::Info,
               &format!("no menu row on people: {}", err.name()),
            )
         })
         .ok();
      let user = || parameter("user", "Who to rename", ParameterKind::User);
      let commands = [
         declare(
            Hook::EditCommand.into(),
            "editname",
            "Sets the name you see for someone, on this device only",
            None,
            &[
               user(),
               parameter("name", "The name to show", ParameterKind::Text),
            ],
         ),
         declare(
            Hook::ResetCommand.into(),
            "resetname",
            "Shows someone under their own name again",
            None,
            &[user()],
         ),
      ];
      let commands = commands
         .into_iter()
         .filter_map(|command| {
            command
               .inspect_err(|err| write(Level::Warn, &format!("no name command: {err:?}")))
               .ok()
         })
         .collect();
      STATE.with_borrow_mut(|state| {
         state.edits = Edits::load();
         state._action = action;
         state._commands = commands;
         state.arm();
      });
      defer(Hook::Refresh.into(), 0);
      Ok(())
   }

   fn rewrite(tag: Hook, payload: &Payload) -> Verdict {
      STATE.with_borrow_mut(|state| {
         if tag != Hook::Message || involves(&state.edits, payload) {
            state.rewrite(&payload.json());
         }
      });
      Verdict::Keep
   }

   async fn gateway_event(_tag: Hook, _payload: &Payload) {
      // A READY too large for the host to rewrite hands the client real names.
      refresh_all().await;
   }

   async fn deferred(_tag: Hook, _id: u64) {
      refresh_all().await;
   }

   async fn discord_rewrite_response(
      _tag: Hook,
      _request: Request,
      status: u16,
      body: &Body,
   ) -> Option<Response> {
      if !(200..300).contains(&status) {
         return None;
      }
      let text = body.text()?;
      STATE.with_borrow_mut(|state| {
         let named = state
            .edits
            .0
            .keys()
            .any(|id| text.contains(&format!("\"{id}\"")));
         if named && let Some(json) = body.json() {
            state.rewrite(&json);
         }
      });
      None
   }

   fn menu_action_visible(_tag: Hook, target: MenuTarget, id: u64) -> bool {
      // Discord's own name editors could save a name filled in from the cache.
      target == MenuTarget::User && current_user() != Some(id)
   }

   async fn menu_action(_tag: Hook, _child: Option<u32>, _target: MenuTarget, id: u64) {
      let edit = STATE.with_borrow(|state| state.edits.0.get(&id).cloned());
      let (current, real) = match edit {
         Some(edit) => (edit.name, edit.original),
         None => {
            let real = cached(id)
               .await
               .map(|(username, global)| global.unwrap_or(username));
            (String::new(), real)
         },
      };
      let real = real.unwrap_or_else(|| "Their own name".to_owned());
      match open_editor(id, &current, &real) {
         Ok(editing) => STATE.with_borrow_mut(|state| state.editing = Some(editing)),
         Err(err) => {
            write(
               Level::Warn,
               &format!("the name dialog did not open: {}", err.name()),
            )
         },
      }
   }

   async fn ui_event(tag: Hook, event: Event, _place: Place) {
      // Some(true) saves, Some(false) resets, None only closes.
      let closed = STATE.with_borrow_mut(|state| {
         let editing = state.editing.as_mut()?;
         let then = match (tag, event) {
            (Hook::Name, Event::Input(text)) => {
               editing.draft = text;
               return None;
            },
            (Hook::Name, Event::Submit(text)) => {
               editing.draft = text;
               Some(true)
            },
            (Hook::Save, Event::Press) => Some(true),
            (Hook::Reset, Event::Press) => Some(false),
            (Hook::Dialog, Event::Dismissed) => None,
            _ => return None,
         };
         Some((state.editing.take()?, then))
      });
      let Some((
         Editing {
            user,
            draft,
            dialog,
         },
         then,
      )) = closed
      else {
         return;
      };
      drop(dialog);
      match then {
         Some(true) => {
            save(user, &draft).await;
         },
         Some(false) => {
            reset(user).await;
         },
         None => {},
      }
   }

   async fn command_with(tag: Hook, arguments: Vec<Argument>, _place: Place) -> Outcome {
      let Some(user) = user_of(&arguments) else {
         return Outcome::Reply("Pick someone to rename".to_owned());
      };
      if current_user() == Some(user) {
         return Outcome::Reply("Your own name can't be changed here".to_owned());
      }
      if tag == Hook::ResetCommand {
         let reply = if reset(user).await {
            "They show under their own name again"
         } else {
            "They had no name of yours"
         };
         return Outcome::Reply(reply.to_owned());
      }
      let name = arguments
         .iter()
         .find_map(|argument| {
            match &argument.value {
               Given::Text(text) => Some(text.as_str()),
               _ => None,
            }
         })
         .unwrap_or_default();
      match save(user, name).await {
         Some(name) => Outcome::Reply(format!("You now see them as {name}")),
         None => Outcome::Reply("They show under their own name again".to_owned()),
      }
   }
}
