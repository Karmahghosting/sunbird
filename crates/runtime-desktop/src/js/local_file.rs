//! Windows file selection whose bytes belong to one plugin and foreground account.

use std::{
   ffi::{OsStr, OsString, c_void},
   fs::{File, Metadata, OpenOptions, symlink_metadata},
   io::{ErrorKind, Read},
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
   account::ForegroundSelection,
   js::{
      background::{ScopedFileBytes, Settlement, in_background},
      granted,
   },
   permissions::Permissions,
};
use phoenix_ui_desktop::{Pick, pick_path};
use rquickjs::{Ctx, Exception, Function, Object, Promise, Value};

const MAX_BYTES: usize = 8 * 1024 * 1024;
const REPARSE_POINT: u32 = 0x400;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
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
struct OpenDialog;

impl OpenDialog {
   fn acquire() -> Option<Self> {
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

fn owns(ctx: &Ctx<'_>, owner: &str, grant: &Arc<Permissions>) -> bool {
   granted(ctx, owner).is_some_and(|current| Arc::ptr_eq(&current, grant))
}

pub(super) fn bind<'js>(ctx: &Ctx<'js>, ui: &Object<'js>, plugin: &str) -> rquickjs::Result<()> {
   let owner = plugin.to_owned();
   let Some(grant) = granted(ctx, plugin) else {
      return Ok(());
   };
   ui.set(
      "chooseLocalFile",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         let limit = options
            .get::<_, Value<'js>>("maxBytes")?
            .as_number()
            .and_then(max_bytes)
            .ok_or_else(|| Exception::throw_type(&ctx, "maxBytes must be an integer from 1 to 8388608"))?;
         let foreground = ForegroundSelection::capture().filter(|_| owns(&ctx, &owner, &grant));
         let Some(foreground) = foreground else {
            return absent(&ctx);
         };
         let dialog = OpenDialog::acquire()
            .ok_or_else(|| Exception::throw_message(&ctx, "A local file dialog is already open"))?;
         let plugin = owner.clone();
         let grant = Arc::clone(&grant);
         in_background(&ctx, &owner, move || {
            let _dialog = dialog;
            let live = || {
               phoenix_runtime::engine().is_some_and(|engine| {
                  engine.with(|ctx| owns(&ctx, &plugin, &grant))
               }) && foreground.is_current()
            };
            let result = choose_and_read(limit, live, || pick_path(&LOCAL_FILE)).map_err(str::to_owned);
            Settlement::LocalFile { foreground, result }
         })
      })?,
   )
}

fn absent<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Promise<'js>> {
   let (promise, resolve, _) = ctx.promise()?;
   resolve.call::<_, ()>((Value::new_null(ctx.clone()),))?;
   Ok(promise)
}

fn max_bytes(value: f64) -> Option<usize> {
   #[expect(clippy::cast_precision_loss, reason = "MAX_BYTES is exactly representable")]
   let valid = (1.0..=MAX_BYTES as f64).contains(&value) && value.fract() == 0.0;
   #[expect(
      clippy::cast_possible_truncation,
      clippy::cast_sign_loss,
      reason = "only positive whole numbers up to MAX_BYTES pass"
   )]
   valid.then_some(value as usize)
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
   // SAFETY: the open File keeps this handle live for GetFileType.
   let disk = unsafe { GetFileType(file.as_raw_handle()) } == FILE_TYPE_DISK;
   if !disk || !same_local_path(&file, drive, &parts) {
      return Err(NOT_LOCAL_FILE);
   }
   let metadata = file.metadata().map_err(|_| UNREADABLE)?;
   if !metadata.is_file() || reparse(&metadata) {
      return Err(NOT_LOCAL_FILE);
   }
   Ok(file)
}

fn drive_path(path: &Path) -> Option<(u8, PathBuf, Vec<&OsStr>)> {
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
   if parts.is_empty() {
      return None;
   }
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

fn same_local_path(file: &File, expected: u8, parts: &[&OsStr]) -> bool {
   // A normalized name can query paths on remote volumes. Prove the opened drive first.
   let Some(opened) = handle_path(file, FILE_NAME_OPENED) else {
      return false;
   };
   if !drive_path(Path::new(&opened))
      .is_some_and(|(drive, _, _)| drive.eq_ignore_ascii_case(&expected) && local_drive(drive))
   {
      return false;
   }
   let Some(normalized) = handle_path(file, FILE_NAME_NORMALIZED) else {
      return false;
   };
   drive_path(Path::new(&normalized)).is_some_and(|(drive, _, resolved)| {
      drive.eq_ignore_ascii_case(&expected)
         && parts.len() == resolved.len()
         && parts.iter().zip(resolved).all(|(left, right)| same_component(left, right))
   })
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
   use super::*;
   use std::cell::Cell;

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
      assert_eq!(max_bytes(8_388_608.0), Some(MAX_BYTES));
      for bad in [0.0, -1.0, 1.5, 8_388_609.0, f64::NAN, f64::INFINITY] {
         assert_eq!(max_bytes(bad), None);
      }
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
}
