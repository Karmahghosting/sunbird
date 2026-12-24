mod custom;

use custom::Hook;
use sunbird::plugin::{
   gateway::Payload,
   settings::Value,
};

#[derive(sunbird_sdk::Settings)]
#[expect(dead_code, reason = "the host reads these switches itself")]
struct Options {
   #[setting(
      key = "sidebar",
      title = "Folder sidebar",
      description = "Show open folders in a column beside the server list",
      default = true,
      tweak = FolderColumn
   )]
   sidebar:             bool,
   #[setting(
      key = "closeAllFolders",
      title = "Close all folders when leaving them",
      description = "Selecting a server outside every folder, Home or a DM closes all folders",
      default = false,
      tweak = FolderCloseOutside
   )]
   close_all_folders:   bool,
   #[setting(
      key = "closeAllHomeButton",
      title = "Close all folders on Home",
      description = "Pressing the Home button closes all folders",
      default = false,
      tweak = FolderCloseHome
   )]
   close_all_home:      bool,
   #[setting(
      key = "closeOthers",
      title = "Close other folders",
      description = "Opening a folder closes the ones already open",
      default = false,
      tweak = FolderCloseOthers
   )]
   close_others:        bool,
   #[setting(
      key = "closeServerFolder",
      title = "Close a folder when selecting its server",
      description = "Selecting a server in an open folder closes that folder",
      default = false,
      tweak = FolderCloseSelected
   )]
   close_server_folder: bool,
   #[setting(
      key = "forceOpen",
      title = "Open a folder when switching to its server",
      description = "Switching to a server in a closed folder opens that folder",
      default = false,
      tweak = FolderForceOpen
   )]
   force_open:          bool,
   #[setting(
      key = "plainFolderIcons",
      title = "Plain folder icons",
      description = "Show a plain icon on collapsed folders without a custom picture",
      default = false,
      tweak = PlainFolderIcons
   )]
   plain_folder_icons:  bool,
}

struct BetterFolders;

#[sunbird_sdk::plugin(
   platform: "desktop",
   tags: Hook,
   grants: [gateway, http],
   description: "Shows open folders in a sidebar, opens or closes them as you switch servers, and offers plain or custom folder icons (Desktop)",
   version: "0.2.0",
   author: "bilgi42",
   min_sunbird: "2026.12.13.2208",
   enabled: false,
)]
impl Plugin for BetterFolders {
   async fn init() -> Result<(), String> {
      custom::init().await;
      Ok(())
   }

   async fn gateway_event(_tag: Hook, _payload: &Payload) {
      custom::refresh().await;
   }

   async fn setting_changed(key: String, _value: Value) {
      if key.starts_with("folder-") {
         custom::refresh().await;
      }
   }
}
