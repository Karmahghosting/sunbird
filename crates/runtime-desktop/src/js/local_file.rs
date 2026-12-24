//! Windows file dialogs whose bytes belong to one plugin and foreground account.

mod official_player;

use std::{
   ffi::{OsStr, OsString, c_void},
   fs::{File, Metadata, OpenOptions, symlink_metadata},
   io::{ErrorKind, Read, Write},
   os::windows::{
      ffi::{OsStrExt, OsStringExt},
      fs::{MetadataExt, OpenOptionsExt},
      io::AsRawHandle,
   },
   path::{Component, Path, PathBuf, Prefix},
   sync::{
      Arc,
      atomic::{AtomicBool, Ordering},
   },
};

use phoenix_runtime::{
   js::{
      background::{LocalFileScope, NamedFileBytes, ScopedFileBytes, Settlement, in_background},
      granted,
   },
   permissions::Permissions,
};
use phoenix_ui_desktop::{Pick, pick_open_paths, pick_path, pick_save_path};
use rquickjs::{Ctx, Exception, Function, Object, Promise, TypedArray, Value};

const MAX_BYTES: u32 = 8 * 1024 * 1024;
const MAX_PICKED_FILES: u32 = 16;
const MAX_SUGGESTION: usize = 128;
const MAX_FILE_COMPONENT: usize = 255;
const REPARSE_POINT: u32 = 0x400;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const SHARE_READ: u32 = 1;
const SHARE_WRITE: u32 = 2;
const LIST_DIRECTORY: u32 = 1;
const READ_ATTRIBUTES: u32 = 0x80;
const GENERIC_WRITE: u32 = 0x4000_0000;
const DELETE: u32 = 0x0001_0000;
const FILE_RENAME_INFO: u32 = 3;
const FILE_DISPOSITION_INFO: u32 = 4;
const FILE_TYPE_DISK: u32 = 1;
const FILE_NAME_NORMALIZED: u32 = 0;
const FILE_NAME_OPENED: u32 = 8;

const LOCAL_FILE: Pick = Pick {
   title: "Choose a Local File",
   label: "Local Files",
   extensions: &[],
};

const NOT_LOCAL_FILE: &str = "Choose a regular file on a local drive";
const UNREADABLE: &str = "Could not read the selected file";
const TOO_LARGE: &str = "The selected file exceeds the requested size limit";

#[link(name = "kernel32")]
unsafe extern "system" {
   fn GetDriveTypeW(root: *const u16) -> u32;
   fn GetFileType(handle: *mut c_void) -> u32;
   fn GetFinalPathNameByHandleW(handle: *mut c_void, path: *mut u16, len: u32, flags: u32) -> u32;
   fn SetFileInformationByHandle(file: *mut c_void, class: u32, data: *const c_void, len: u32) -> i32;
   fn CompareStringOrdinal(
      first: *const u16,
      first_len: i32,
      second: *const u16,
      second_len: i32,
      ignore_case: i32,
   ) -> i32;
}

static PICKING: AtomicBool = AtomicBool::new(false);

// Keep one native dialog open, even when unloading drops its pending JS result.
pub(super) struct OpenDialog;

impl OpenDialog {
   pub(super) fn acquire() -> Option<Self> {
      PICKING
         .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
         .ok()
         .map(|_| Self)
   }
}

impl Drop for OpenDialog {
   fn drop(&mut self) {
      PICKING.store(false, Ordering::Release);
   }
}

pub(super) fn live_scope(scope: &LocalFileScope) -> bool {
   phoenix_runtime::engine().is_some_and(|engine| engine.with(|ctx| scope.is_current(&ctx)))
}

pub(super) fn bind<'js>(ctx: &Ctx<'js>, ui: &Object<'js>, plugin: &str) -> rquickjs::Result<()> {
   official_player::bind(ctx, ui, plugin)?;
   let Some(grant) = granted(ctx, plugin) else {
      return Ok(());
   };
   bind_open(ctx, ui, plugin.to_owned(), Arc::clone(&grant))?;
   let batch_owner = plugin.to_owned();
   let batch_grant = Arc::clone(&grant);
   ui.set(
      "chooseLocalFiles",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         choose_batch(&ctx, &batch_owner, &batch_grant, &options)
      })?,
   )?;
   ui.set(
      "offerFileDownload",
      Function::new(ctx.clone(), {
         let owner = plugin.to_owned();
         move |ctx: Ctx<'js>, options: Object<'js>| offer_save(&ctx, &owner, &grant, &options)
      })?,
   )
}

fn bind_open<'js>(
   ctx: &Ctx<'js>, ui: &Object<'js>, owner: String, grant: Arc<Permissions>,
) -> rquickjs::Result<()> {
   ui.set(
      "chooseLocalFile",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         let limit = file_budget(&ctx, &options)?;
         let Some(scope) = LocalFileScope::capture(&ctx, &owner, &grant) else {
            return absent(&ctx);
         };
         let dialog = OpenDialog::acquire()
            .ok_or_else(|| Exception::throw_message(&ctx, "A local file dialog is already open"))?;
         in_background(&ctx, &owner, move || {
            let _dialog = dialog;
            let result = choose_and_read(limit, || live_scope(&scope), || pick_path(&LOCAL_FILE))
               .map_err(str::to_owned);
            Settlement::LocalFile { scope, result }
         })
      })?,
   )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SaveResult {
   Saved,
   Cancelled,
   Exists,
   InvalidLocation,
   Unavailable,
   Failed,
}

impl SaveResult {
   const fn name(self) -> &'static str {
      match self {
         Self::Saved => "saved",
         Self::Cancelled => "cancelled",
         Self::Exists => "exists",
         Self::InvalidLocation => "invalid-location",
         Self::Unavailable => "unavailable",
         Self::Failed => "failed",
      }
   }
}

fn settled_save<'js>(ctx: &Ctx<'js>, status: SaveResult) -> rquickjs::Result<Promise<'js>> {
   let (promise, resolve, _) = ctx.promise()?;
   resolve.call::<_, ()>((status.name(),))?;
   Ok(promise)
}

fn offer_save<'js>(
   ctx: &Ctx<'js>, owner: &str, grant: &Arc<Permissions>, options: &Object<'js>,
) -> rquickjs::Result<Promise<'js>> {
   let filename = options.get::<_, String>("filename")?;
   if !valid_file_name(&filename, MAX_SUGGESTION) {
      return Err(Exception::throw_type(ctx, "offerFileDownload requires a plain file name"));
   }
   let data = options.get::<_, TypedArray<'js, u8>>("data")?;
   let Some(scope) = LocalFileScope::capture(ctx, owner, grant) else {
      return settled_save(ctx, SaveResult::Unavailable);
   };
   let Some(dialog) = OpenDialog::acquire() else {
      return settled_save(ctx, SaveResult::Unavailable);
   };
   // SAFETY: the QuickJS context is held and no JS runs between borrowing and copying.
   let bytes = unsafe { data.as_bytes() }
      .filter(|bytes| bytes.len() <= MAX_BYTES as usize)
      .ok_or_else(|| Exception::throw_type(ctx, "offerFileDownload requires live data of at most 8 MiB"))?;
   let file = ScopedFileBytes { bytes: bytes.to_vec() };
   let title = format!("Sunbird - Save a new file from {}", plugin_label(owner));
   in_background(ctx, owner, move || {
      let _dialog = dialog;
      let status = choose_and_save(&file.bytes, || live_scope(&scope), || {
         pick_save_path(&title, &filename).map_err(|_| SaveResult::Failed)
      });
      Settlement::LocalFileSave { scope, status: status.name() }
   })
}

fn absent<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Promise<'js>> {
   let (promise, resolve, _) = ctx.promise()?;
   resolve.call::<_, ()>((Value::new_null(ctx.clone()),))?;
   Ok(promise)
}

fn file_budget(ctx: &Ctx<'_>, options: &Object<'_>) -> rquickjs::Result<usize> {
   options.get::<_, Value>("maxBytes")?
      .as_number()
      .and_then(max_bytes)
      .ok_or_else(|| Exception::throw_type(ctx, "maxBytes must be an integer from 1 to 8388608"))
}

fn max_bytes(value: f64) -> Option<usize> {
   bounded_integer(value, MAX_BYTES)
}

fn bounded_integer(value: f64, maximum: u32) -> Option<usize> {
   let valid = (1.0..=f64::from(maximum)).contains(&value) && value.fract() == 0.0;
   #[expect(
      clippy::cast_possible_truncation,
      clippy::cast_sign_loss,
      reason = "only positive whole numbers up to MAX_BYTES pass"
   )]
   valid.then_some(value as usize)
}

fn choose_batch<'js>(
   ctx: &Ctx<'js>, owner: &str, grant: &Arc<Permissions>, options: &Object<'js>,
) -> rquickjs::Result<Promise<'js>> {
   let limit = file_budget(ctx, options)?;
   let count = options.get::<_, Value>("maxFiles")?
      .as_number()
      .and_then(|value| bounded_integer(value, MAX_PICKED_FILES))
      .ok_or_else(|| Exception::throw_type(ctx, "maxFiles must be an integer from 1 to 16"))?;
   let Some(scope) = LocalFileScope::capture(ctx, owner, grant) else {
      return absent(ctx);
   };
   let dialog = OpenDialog::acquire()
      .ok_or_else(|| Exception::throw_message(ctx, "A local file dialog is already open"))?;
   let title = format!("Sunbird - Choose local files for {}", plugin_label(owner));
   in_background(ctx, owner, move || {
      let _dialog = dialog;
      let result = choose_and_read_batch(limit, || live_scope(&scope), || {
         pick_open_paths(&title, count).map_err(|_| "Could not choose the requested group of files")
      })
      .map_err(str::to_owned);
      Settlement::LocalFiles { scope, result }
   })
}

fn choose_and_read_batch(
   limit: usize,
   live: impl Fn() -> bool,
   pick: impl FnOnce() -> Result<Option<Vec<PathBuf>>, &'static str>,
) -> Result<Option<Vec<NamedFileBytes>>, &'static str> {
   if !live() {
      return Ok(None);
   }
   let selected = pick();
   if !live() {
      return Ok(None);
   }
   let Some(paths) = selected? else {
      return Ok(None);
   };
   let mut files = Vec::with_capacity(paths.len());
   let mut remaining = limit;
   // Reuse a scrubbed buffer instead of retaining one full budget allocation per file.
   let mut scratch = ScopedFileBytes { bytes: Vec::with_capacity(limit + 1) };
   for path in paths {
      if !live() {
         return Ok(None);
      }
      let filename = path.file_name().and_then(OsStr::to_str)
         .filter(|name| valid_file_name(name, MAX_FILE_COMPONENT)).ok_or(NOT_LOCAL_FILE)?;
      let file = open_local_file(&path);
      if !live() {
         return Ok(None);
      }
      let read = read_bounded(file?, remaining, &mut scratch.bytes);
      if !live() {
         return Ok(None);
      }
      read?;
      remaining -= scratch.bytes.len();
      files.push(NamedFileBytes {
         filename: filename.to_owned(),
         data: ScopedFileBytes { bytes: scratch.bytes.to_vec() },
      });
      scratch.clear();
   }
   Ok(live().then_some(files))
}

fn choose_and_read(
   limit: usize,
   live: impl Fn() -> bool,
   pick: impl FnOnce() -> Option<PathBuf>,
) -> Result<Option<ScopedFileBytes>, &'static str> {
   if !live() {
      return Ok(None);
   }
   let Some(path) = pick() else {
      return Ok(None);
   };
   if !live() {
      return Ok(None);
   }

   let file = open_local_file(&path);
   if !live() {
      return Ok(None);
   }
   let mut selection = ScopedFileBytes { bytes: Vec::new() };
   let result = read_bounded(file?, limit, &mut selection.bytes);
   if !live() {
      return Ok(None);
   }
   result.map(|()| Some(selection))
}

pub(super) fn choose_and_save(
   bytes: &[u8],
   live: impl Fn() -> bool,
   select: impl FnOnce() -> Result<Option<PathBuf>, SaveResult>,
) -> SaveResult {
   if bytes.len() > MAX_BYTES as usize {
      return SaveResult::Failed;
   }
   if !live() {
      return SaveResult::Cancelled;
   }
   let selection = select();
   if !live() {
      return SaveResult::Cancelled;
   }
   match selection {
      Ok(Some(path)) => write_new_file(&path, bytes, live),
      Ok(None) => SaveResult::Cancelled,
      Err(status) => status,
   }
}

fn plugin_label(plugin: &str) -> String {
   plugin.chars().filter(|ch| !unsafe_label(*ch)).take(100).collect()
}

const fn unsafe_label(character: char) -> bool {
   character.is_control()
      || matches!(character, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

pub(super) fn valid_file_name(name: &str, max_length: usize) -> bool {
   !name.is_empty()
      && name.trim() == name
      && !name.ends_with('.')
      && name.encode_utf16().count() <= max_length
      && !name.chars().any(|ch| unsafe_label(ch) || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
      && local_part(OsStr::new(name))
}

fn pin_directory(path: &Path, share: u32) -> Result<File, SaveResult> {
   let directory = OpenOptions::new()
      .access_mode(LIST_DIRECTORY | READ_ATTRIBUTES)
      .share_mode(share)
      .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
      .open(path)
      .map_err(|_| SaveResult::InvalidLocation)?;
   let metadata = directory.metadata().map_err(|_| SaveResult::InvalidLocation)?;
   if !disk_handle(&directory) || !metadata.is_dir() || reparse(&metadata) {
      return Err(SaveResult::InvalidLocation);
   }
   Ok(directory)
}

fn locked_local_directory(path: &Path, share_leaf: u32) -> Result<(PathBuf, Vec<File>), SaveResult> {
   let (drive, mut parent, directories) =
      split_drive_path(path).ok_or(SaveResult::InvalidLocation)?;
   if !local_drive(drive) {
      return Err(SaveResult::InvalidLocation);
   }
   // Keep the traversed directories open without delete sharing until the
   // file is closed, so another process cannot replace them during the save.
   let root_share = if directories.is_empty() { share_leaf } else { SHARE_READ };
   let mut handles = vec![pin_directory(&parent, root_share)?];
   for (index, directory) in directories.iter().enumerate() {
      parent.push(directory);
      let share = if index + 1 == directories.len() { share_leaf } else { SHARE_READ };
      handles.push(pin_directory(&parent, share)?);
   }
   let current = handles.last().ok_or(SaveResult::InvalidLocation)?;
   let normalized =
      normalized_local_path(current, drive, &directories).ok_or(SaveResult::InvalidLocation)?;
   Ok((normalized, handles))
}

fn locked_save_target(path: &Path, share_leaf: u32) -> Result<(PathBuf, Vec<File>), SaveResult> {
   let leaf = path.file_name().and_then(OsStr::to_str).ok_or(SaveResult::InvalidLocation)?;
   if !valid_file_name(leaf, MAX_FILE_COMPONENT) {
      return Err(SaveResult::InvalidLocation);
   }
   // Validate all original segments before splitting off the leaf.
   drive_path(path).ok_or(SaveResult::InvalidLocation)?;
   let parent = path.parent().ok_or(SaveResult::InvalidLocation)?;
   let (directory, handles) = locked_local_directory(parent, share_leaf)?;
   Ok((directory.join(leaf), handles))
}

/// Atomically publishes a synced new file under the application-managed themes
/// directory. The caller supplies the last scope check at publication.
pub(super) fn install_theme_file(
   path: &Path,
   bytes: &[u8],
   live: impl Fn() -> bool,
   selected: impl Fn() -> Option<String>,
) -> SaveResult {
   let result = (|| {
      if !live() {
         return Err(SaveResult::Cancelled);
      }
      let (_, _, parts) = drive_path(path).ok_or(SaveResult::InvalidLocation)?;
      let leaf = parts.last().and_then(|leaf| leaf.to_str()).ok_or(SaveResult::InvalidLocation)?;
      if !valid_file_name(leaf, MAX_FILE_COMPONENT) {
         return Err(SaveResult::InvalidLocation);
      }
      let parent = path.parent().ok_or(SaveResult::InvalidLocation)?;
      let directory = parent.file_name().ok_or(SaveResult::InvalidLocation)?;
      if directory != OsStr::new("themes") {
         return Err(SaveResult::InvalidLocation);
      }
      let home = parent.parent().ok_or(SaveResult::InvalidLocation)?;
      let (home, _home_handles) = locked_local_directory(home, SHARE_READ)?;
      if !live() {
         return Err(SaveResult::Cancelled);
      }
      match std::fs::create_dir(home.join(directory)) {
         Ok(()) => (),
         Err(err) if err.kind() == ErrorKind::AlreadyExists => (),
         Err(_) => return Err(SaveResult::Failed),
      }
      // Renaming by handle needs write sharing on the destination directory.
      // No visited directory permits deletion or renaming.
      let (target, _directory_handles) = locked_save_target(path, SHARE_READ | SHARE_WRITE)?;
      let leaf = target.file_name().ok_or(SaveResult::InvalidLocation)?;
      let parent = target.parent().ok_or(SaveResult::InvalidLocation)?;
      if !live() {
         return Err(SaveResult::Cancelled);
      }
      if let Some(status) = existing_destination(&target) {
         return Err(status);
      }
      let (mut tmp, stage) = open_theme_staging(parent).map_err(|_| SaveResult::Failed)?;
      let published = if !regular_local_handle(&tmp, &stage) {
         SaveResult::InvalidLocation
      } else if tmp.write_all(bytes).and_then(|()| tmp.sync_all()).is_err() {
         SaveResult::Failed
      } else if selected().is_some_and(|id| same_component(leaf, OsStr::new(&id))) {
         // A missing file still selected in themes.json could otherwise turn
         // back on at the next start, without the user applying it.
         SaveResult::Failed
      } else if !live() {
         SaveResult::Cancelled
      } else if rename_new_theme(&tmp, &target) {
         SaveResult::Saved
      } else {
         existing_destination(&target).unwrap_or(SaveResult::Failed)
      };
      if published != SaveResult::Saved && !discard_file(&tmp) {
         return Err(SaveResult::Failed);
      }
      Ok(published)
   })();
   result.unwrap_or_else(|status| status)
}

fn existing_destination(target: &Path) -> Option<SaveResult> {
   match symlink_metadata(target) {
      Ok(metadata) if metadata.is_file() && !reparse(&metadata) => Some(SaveResult::Exists),
      Ok(_) => Some(SaveResult::InvalidLocation),
      Err(err) if err.kind() == ErrorKind::NotFound => None,
      Err(_) => Some(SaveResult::Failed),
   }
}

fn open_theme_staging(parent: &Path) -> std::io::Result<(File, PathBuf)> {
   use std::sync::atomic::AtomicU64;
   static NEXT_STAGE: AtomicU64 = AtomicU64::new(0);

   for _ in 0..16 {
      let sequence = NEXT_STAGE.fetch_add(1, Ordering::Relaxed);
      let stage = parent.join(format!(".sunbird-theme-{}-{sequence}.tmp", std::process::id()));
      match OpenOptions::new()
         .write(true)
         .create_new(true)
         .access_mode(GENERIC_WRITE | DELETE | READ_ATTRIBUTES)
         .share_mode(0)
         .custom_flags(OPEN_REPARSE_POINT)
         .open(&stage)
      {
         Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
         result => return result.map(|file| (file, stage)),
      }
   }
   Err(std::io::Error::from(ErrorKind::AlreadyExists))
}

fn rename_new_theme(file: &File, target: &Path) -> bool {
   use std::mem::offset_of;

   // Mirrors FileRenameInfo with a trailing WCHAR array for the absolute name.
   #[repr(C)]
   struct FileRenameInformation {
      replace:   u32,
      directory: *mut c_void,
      name_size: u32,
      name:      [u16; 32_768],
   }
   let mut info = FileRenameInformation {
      replace: 0,
      directory: std::ptr::null_mut(),
      name_size: 0,
      name: [0; 32_768],
   };
   let name = target.as_os_str().encode_wide().collect::<Vec<_>>();
   let Some(output) = info.name.get_mut(..name.len()) else {
      return false;
   };
   output.copy_from_slice(&name);
   let Ok(name_size) = u32::try_from(std::mem::size_of_val(output)) else {
      return false;
   };
   info.name_size = name_size;
   let Ok(size) = u32::try_from(offset_of!(FileRenameInformation, name) + name_size as usize) else {
      return false;
   };
   // SAFETY: the live file handle has DELETE access, and info contains size
   // readable bytes with the layout required by FileRenameInfo. ReplaceIfExists
   // is false, so a concurrent file creation cannot be overwritten.
   (unsafe {
      SetFileInformationByHandle(file.as_raw_handle(), FILE_RENAME_INFO, (&raw const info).cast(), size)
   }) != 0
}

fn write_new_file(path: &Path, bytes: &[u8], live: impl Fn() -> bool) -> SaveResult {
   let (target, _directory_handles) = match locked_save_target(path, SHARE_READ) {
      Ok(target) => target,
      Err(status) => return status,
   };
   if !live() {
      return SaveResult::Cancelled;
   }
   let open = OpenOptions::new()
      .write(true)
      .create_new(true)
      .access_mode(GENERIC_WRITE | DELETE | READ_ATTRIBUTES)
      .share_mode(0)
      .custom_flags(OPEN_REPARSE_POINT)
      .open(&target);
   let mut file = match open {
      Ok(file) => file,
      Err(error) if error.kind() == ErrorKind::AlreadyExists => return SaveResult::Exists,
      Err(_) => return SaveResult::Failed,
   };
   let result = if regular_local_handle(&file, &target) {
      write_verified(&mut file, bytes, live)
   } else {
      SaveResult::InvalidLocation
   };
   if result != SaveResult::Saved && !discard_file(&file) {
      return SaveResult::Failed;
   }
   result
}

fn regular_local_handle(file: &File, expected: &Path) -> bool {
   let Some((drive, _, parts)) = drive_path(expected) else {
      return false;
   };
   disk_handle(file)
      && file.metadata().is_ok_and(|metadata| metadata.is_file() && !reparse(&metadata))
      && normalized_local_path(file, drive, &parts).as_deref() == Some(expected)
}

fn write_verified(file: &mut File, bytes: &[u8], live: impl Fn() -> bool) -> SaveResult {
   if !live() {
      return SaveResult::Cancelled;
   }
   if file.write_all(bytes).and_then(|()| file.sync_all()).is_err() {
      return SaveResult::Failed;
   }
   if live() {
      SaveResult::Saved
   } else {
      SaveResult::Cancelled
   }
}

fn discard_file(file: &File) -> bool {
   let _ = file.set_len(0);
   let delete: u8 = 1;
   // SAFETY: this live handle has DELETE access. FILE_DISPOSITION_INFO is one BOOLEAN.
   let marked = unsafe {
      SetFileInformationByHandle(file.as_raw_handle(), FILE_DISPOSITION_INFO, (&raw const delete).cast(), 1)
   };
   marked != 0
}

fn open_local_file(path: &Path) -> Result<File, &'static str> {
   let (drive, root, parts) = drive_path(path).ok_or(NOT_LOCAL_FILE)?;
   if !local_drive(drive) {
      return Err(NOT_LOCAL_FILE);
   }
   let mut checked = root;
   let mut segments = parts.iter().copied().peekable();
   while let Some(part) = segments.next() {
      checked.push(part);
      // Check each component before traversing it, including junctions.
      let metadata = symlink_metadata(&checked).map_err(|_| UNREADABLE)?;
      let matched_type = if segments.peek().is_some() {
         metadata.is_dir()
      } else {
         metadata.is_file()
      };
      if reparse(&metadata) || !matched_type {
         return Err(NOT_LOCAL_FILE);
      }
   }

   let file = OpenOptions::new()
      .read(true)
      .custom_flags(OPEN_REPARSE_POINT)
      .open(checked)
      .map_err(|_| UNREADABLE)?;
   if !disk_handle(&file) || normalized_local_path(&file, drive, &parts).is_none() {
      return Err(NOT_LOCAL_FILE);
   }
   let metadata = file.metadata().map_err(|_| UNREADABLE)?;
   if !metadata.is_file() || reparse(&metadata) {
      return Err(NOT_LOCAL_FILE);
   }
   Ok(file)
}

fn drive_path(path: &Path) -> Option<(u8, PathBuf, Vec<&OsStr>)> {
   split_drive_path(path).filter(|(_, _, parts)| !parts.is_empty())
}

fn split_drive_path(path: &Path) -> Option<(u8, PathBuf, Vec<&OsStr>)> {
   let mut components = path.components();
   let Some(Component::Prefix(prefix)) = components.next() else {
      return None;
   };
   let (letter, root) = match prefix.kind() {
      Prefix::Disk(letter) => (letter, format!(r"{}:\", char::from(letter))),
      Prefix::VerbatimDisk(letter) => (letter, format!(r"\\?\{}:\", char::from(letter))),
      _ => return None,
   };
   if components.next() != Some(Component::RootDir) {
      return None;
   }
   let parts = components
      .map(|part| match part {
         Component::Normal(name) if local_part(name) => Some(name),
         _ => None,
      })
      .collect::<Option<Vec<_>>>()?;
   Some((letter, PathBuf::from(root), parts))
}

fn local_part(part: &OsStr) -> bool {
   if part.encode_wide().any(|unit| unit == u16::from(b':')) {
      return false;
   }
   let name = part.to_string_lossy();
   let stem = name.split('.').next().unwrap_or_default().trim_end();
   let stem = stem.to_ascii_uppercase();
   !matches!(stem.as_str(), "AUX" | "CON" | "CONIN$" | "CONOUT$" | "NUL" | "PRN")
      && !["COM", "LPT"].into_iter().any(|prefix| {
         matches!(stem.strip_prefix(prefix), Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"))
      })
}

fn local_drive(letter: u8) -> bool {
   let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
   // SAFETY: root is a terminated drive root and outlives the call.
   matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3 | 5 | 6)
}

fn handle_path(file: &File, flags: u32) -> Option<OsString> {
   const PATH_UNITS: u32 = 32_768;
   let mut buffer = vec![0_u16; PATH_UNITS as usize];
   // SAFETY: file holds an open handle and buffer holds PATH_UNITS writable u16s.
   let written = unsafe {
      GetFinalPathNameByHandleW(file.as_raw_handle(), buffer.as_mut_ptr(), PATH_UNITS, flags)
   };
   (written != 0 && written < PATH_UNITS)
      .then(|| OsString::from_wide(&buffer[..written as usize]))
}

fn disk_handle(file: &File) -> bool {
   // SAFETY: the File keeps its open handle live for the duration of this call.
   (unsafe { GetFileType(file.as_raw_handle()) }) == FILE_TYPE_DISK
}

fn normalized_local_path(file: &File, expected: u8, parts: &[&OsStr]) -> Option<PathBuf> {
   // A normalized name can query paths on remote volumes. Prove the opened drive first.
   let opened = handle_path(file, FILE_NAME_OPENED)?;
   if !split_drive_path(Path::new(&opened))
      .is_some_and(|(drive, _, _)| drive.eq_ignore_ascii_case(&expected) && local_drive(drive))
   {
      return None;
   }
   let normalized = handle_path(file, FILE_NAME_NORMALIZED)?;
   let matches = split_drive_path(Path::new(&normalized)).is_some_and(|(drive, _, resolved)| {
      drive.eq_ignore_ascii_case(&expected)
         && parts.len() == resolved.len()
         && parts.iter().zip(resolved).all(|(left, right)| same_component(left, right))
   });
   matches.then(|| PathBuf::from(normalized))
}

fn same_component(left: &OsStr, right: &OsStr) -> bool {
   let left = left.encode_wide().collect::<Vec<_>>();
   let right = right.encode_wide().collect::<Vec<_>>();
   let (Ok(left_len), Ok(right_len)) = (i32::try_from(left.len()), i32::try_from(right.len())) else {
      return false;
   };
   // SAFETY: both UTF-16 buffers contain the lengths given to CompareStringOrdinal.
   let result = unsafe {
      CompareStringOrdinal(left.as_ptr(), left_len, right.as_ptr(), right_len, 1)
   };
   result == 2
}

fn reparse(metadata: &Metadata) -> bool {
   metadata.file_attributes() & REPARSE_POINT != 0
}

fn read_bounded(mut file: impl Read, limit: usize, bytes: &mut Vec<u8>) -> Result<(), &'static str> {
   // Size once so growing a buffer cannot leave a previous copy of the file behind.
   bytes.resize(limit.checked_add(1).ok_or(TOO_LARGE)?, 0);
   let mut filled = 0;
   while filled < bytes.len() {
      match file.read(&mut bytes[filled..]) {
         Ok(0) => {
            bytes.truncate(filled);
            return Ok(());
         },
         Ok(n) => filled += n,
         Err(error) if error.kind() == ErrorKind::Interrupted => {},
         Err(_) => return Err(UNREADABLE),
      }
   }
   Err(TOO_LARGE)
}

#[cfg(test)]
mod tests {
   use std::{cell::Cell, fs, sync::atomic::AtomicU64};

   use super::*;

   struct Folder(PathBuf);

   impl Folder {
      fn new() -> Self {
         static NEXT: AtomicU64 = AtomicU64::new(0);
         loop {
            let path = std::env::temp_dir().join(format!(
               "sunbird-save-test-{}-{}",
               std::process::id(),
               NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            match fs::create_dir(&path) {
               Ok(()) => return Self(path),
               Err(err) if err.kind() == ErrorKind::AlreadyExists => {},
               Err(err) => panic!("could not create fixture folder: {err}"),
            }
         }
      }
   }

   impl Drop for Folder {
      fn drop(&mut self) {
         let _ = fs::remove_file(self.0.join("result.bin"));
         let _ = fs::remove_file(self.0.join("second.dat"));
         let _ = fs::remove_dir(&self.0);
      }
   }

   #[test]
   fn invalidated_selections_never_open_the_file() {
      assert!(choose_and_read(64, || false, || panic!("picker should stay closed"))
         .unwrap()
         .is_none());
      let active = Cell::new(true);
      let selected = choose_and_read(64, || active.get(), || {
         active.set(false);
         Some(PathBuf::from("unused-fixture-path.txt"))
      });
      assert!(selected.unwrap().is_none());
   }

   #[test]
   fn accepts_only_whole_bounded_limits() {
      assert_eq!(max_bytes(1.0), Some(1));
      assert_eq!(max_bytes(64.0), Some(64));
      assert_eq!(max_bytes(8_388_608.0), Some(MAX_BYTES as usize));
      for bad in [0.0, -1.0, 1.5, 8_388_609.0, f64::NAN, f64::INFINITY] {
         assert_eq!(max_bytes(bad), None);
      }
      assert_eq!(bounded_integer(16.0, MAX_PICKED_FILES), Some(16));
      assert_eq!(bounded_integer(17.0, MAX_PICKED_FILES), None);
   }

   #[test]
   fn rejects_remote_device_relative_and_stream_paths() {
      assert!(drive_path(Path::new(r"C:\Folder\file.txt")).is_some());
      assert!(drive_path(Path::new(r"\\?\C:\Folder\file.txt")).is_some());
      for path in [
         r"\\server\share\file.txt",
         r"\\?\UNC\server\share\file.txt",
         r"\\.\NUL",
         r"C:\Folder\NUL.txt",
         r"C:\Folder\LPT¹",
         r"C:\Folder\file.txt:secret",
         r"C:relative.txt",
         r"C:\Folder\..\file.txt",
         r"C:\",
      ] {
         assert!(drive_path(Path::new(path)).is_none());
      }
   }

   #[test]
   fn compares_windows_component_spelling_without_replacing_characters() {
      assert!(same_component(OsStr::new("DéjàVu.txt"), OsStr::new("DÉJÀVU.TXT")));
      assert!(!same_component(OsStr::new("dossier"), OsStr::new("ailleurs")));
      let unpaired = OsString::from_wide(&[0xD800]);
      let replacement = OsString::from_wide(&[0xFFFD]);
      assert!(!same_component(&unpaired, &replacement));
   }

   #[test]
   fn opens_ordinary_files_and_rejects_directories() {
      let path = std::env::temp_dir().join(format!("sunbird-local-file-test-{}", std::process::id()));
      std::fs::create_dir(&path).unwrap();
      assert!(open_local_file(&path).is_err());
      let fixture = path.join("fixture.txt");
      std::fs::write(&fixture, b"data").unwrap();
      let mut bytes = Vec::new();
      let file = open_local_file(&fixture).unwrap();
      assert!(read_bounded(file, 64, &mut bytes).is_ok());
      assert_eq!(bytes, b"data");
      std::fs::remove_file(fixture).unwrap();
      std::fs::remove_dir(path).unwrap();
   }

   #[test]
   fn reads_the_limit_plus_only_one_byte_to_detect_excess() {
      let mut exact = Vec::new();
      assert_eq!(read_bounded(&b"data"[..], 4, &mut exact), Ok(()));
      assert_eq!(exact, b"data");
      let mut excess = Vec::new();
      assert_eq!(read_bounded(std::io::repeat(7), 64, &mut excess), Err(TOO_LARGE));
      assert_eq!(excess.len(), 65);
   }

   #[test]
   fn reads_a_group_as_base_names_with_one_shared_byte_budget() {
      let folder = Folder::new();
      let first = folder.0.join("result.bin");
      let second = folder.0.join("second.dat");
      fs::write(&first, [0, 3, 10]).unwrap();
      fs::write(&second, [9, 21]).unwrap();
      let choose = || Ok(Some(vec![first.clone(), second.clone()]));
      let output = choose_and_read_batch(5, || true, choose).unwrap().unwrap();
      assert_eq!(output[0].filename, "result.bin");
      assert_eq!(output[0].data.bytes, [0, 3, 10]);
      assert_eq!(output[1].filename, "second.dat");
      assert_eq!(output[1].data.bytes, [9, 21]);
      assert!(matches!(choose_and_read_batch(4, || true, choose), Err(TOO_LARGE)));
   }

   #[test]
   fn losing_the_scope_discards_the_group_and_skips_any_later_reads() {
      let folder = Folder::new();
      let first = folder.0.join("result.bin");
      fs::write(&first, [0, 3, 10]).unwrap();
      let checks = Cell::new(0);
      let live = || {
         checks.set(checks.get() + 1);
         checks.get() <= 5
      };
      let result = choose_and_read_batch(5, live, || Ok(Some(vec![first, folder.0.join("second.dat")])));
      assert!(matches!(result, Ok(None)));
   }

   #[test]
   fn save_suggestions_are_plain_bounded_windows_names() {
      for name in [
         "", "C:\\file.txt", "../file.txt", "foo:bar", "file\0.txt", "two\nlines",
         "x\u{202e}.txt", "foo?.png", "CONOUT$", "COM1.txt", "COM¹.txt", "NUL .txt",
         "LPT9.txt", ".", "..", "folder.", "trailing ", " leading",
      ] {
         assert!(!valid_file_name(name, MAX_SUGGESTION), "{name:?}");
      }
      assert!(valid_file_name("Favoris chiffrés 🗂.json", MAX_SUGGESTION));
      assert!(valid_file_name(&"a".repeat(MAX_SUGGESTION), MAX_SUGGESTION));
      assert!(!valid_file_name(&"🗂".repeat(MAX_SUGGESTION), MAX_SUGGESTION));
   }

   #[test]
   fn saves_exact_bytes_without_overwriting_an_existing_file() {
      let folder = Folder::new();
      let file = folder.0.join("result.bin");
      let bytes = b"\0\xff\xfe\r\n";
      let select = || Ok(Some(file.clone()));
      assert_eq!(choose_and_save(bytes, || true, select), SaveResult::Saved);
      assert_eq!(choose_and_save(b"replacement", || true, select), SaveResult::Exists);
      assert_eq!(fs::read(&file).unwrap(), bytes);
   }

   #[test]
   fn picker_cancellation_and_invalid_destinations_make_no_changes() {
      let folder = Folder::new();
      let file = folder.0.join("result.bin");
      assert_eq!(choose_and_save(b"", || false, || panic!("picker")), SaveResult::Cancelled);
      assert_eq!(choose_and_save(b"", || true, || Ok(None)), SaveResult::Cancelled);
      assert_eq!(
         choose_and_save(&vec![0; MAX_BYTES as usize + 1], || true, || panic!("picker")),
         SaveResult::Failed,
      );
      for invalid in [PathBuf::from(r"\\server\share\file.txt"), file.with_file_name("result.bin:stream")] {
         assert_eq!(
            choose_and_save(b"payload", || true, || Ok(Some(invalid))),
            SaveResult::InvalidLocation,
         );
      }
      assert!(!file.exists());
   }

   #[test]
   fn revocation_after_selection_creation_or_write_removes_the_new_file() {
      let folder = Folder::new();
      let file = folder.0.join("result.bin");
      for revoke_on_check in [2, 4, 5] {
         let checks = Cell::new(0);
         let live = || {
            checks.set(checks.get() + 1);
            checks.get() < revoke_on_check
         };
         assert_eq!(
            choose_and_save(b"synthetic file", live, || Ok(Some(file.clone()))),
            SaveResult::Cancelled,
         );
         assert_eq!(checks.get(), revoke_on_check);
         assert!(!file.exists());
      }
   }

   #[test]
   fn keeps_directory_handles_open_for_the_duration_of_save() {
      let folder = Folder::new();
      let file = folder.0.join("result.bin");
      let replacement = folder.0.with_extension("renamed");
      let checks = Cell::new(0);
      let live = || {
         checks.set(checks.get() + 1);
         if checks.get() == 3 && fs::rename(&folder.0, &replacement).is_ok() {
            fs::remove_dir(&replacement).unwrap();
            panic!("opened parent directory was renamed");
         }
         true
      };
      assert_eq!(choose_and_save(b"safe", live, || Ok(Some(file.clone()))), SaveResult::Saved);
      assert!(!replacement.exists());
   }
}
