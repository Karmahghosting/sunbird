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
}

struct BetterFolders;

#[sunbird_sdk::plugin(
   platform: "desktop",
   settings: Options,
   grants: [],
   description: "Shows open server folders in a column beside the server list and opens or closes folders as you move between servers (Desktop)",
   version: "0.1.1",
   author: "bilgi42",
   min_sunbird: "2026.12.13.2208",
   enabled: false,
)]
impl Plugin for BetterFolders {}
