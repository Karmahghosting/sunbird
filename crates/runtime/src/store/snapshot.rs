//! Phoenix and the loader link different copies of SQLite. POSIX locks belong
//! to the process, so a second SQLite can reset Phoenix's mapped WAL index
//! (SIGBUS on Linux). Even closing an unrelated descriptor releases the
//! process's locks on that inode.
//!
//! Give each statement an immutable pager over the committed WAL pages and the
//! main file. Read the published WAL index with pread, never mmap (a reset can
//! truncate either file). Discard the result if the writer restarted the WAL
//! or a checkpoint reached past its snapshot meanwhile.

use std::{
   cell::Cell,
   collections::HashMap,
   ffi::{
      c_char,
      c_int,
      c_void,
   },
   fs::{
      self,
      File,
      Metadata,
   },
   io,
   os::unix::fs::{
      FileExt,
      MetadataExt,
   },
   path::Path,
   ptr,
   sync::{
      Arc,
      Mutex,
      OnceLock,
      PoisonError,
   },
   time::Duration,
};

use rusqlite::{
   Connection,
   OpenFlags,
   ffi,
};

use super::{
   Rows,
   StoreError,
};

type Identity = (u64, u64);

fn identity(meta: &Metadata) -> Identity {
   (meta.dev(), meta.ino())
}

// Keep one descriptor per linked main or shm inode. A cache reset unlinks
// the old files, at which point the next open can retire them.
fn pin(path: &Path, id: Identity) -> io::Result<Arc<File>> {
   static FILES: Mutex<Vec<(Identity, Arc<File>)>> = Mutex::new(Vec::new());
   let mut files = FILES.lock().unwrap_or_else(PoisonError::into_inner);
   if let Some((_, file)) = files.iter().find(|(key, _)| *key == id) {
      return Ok(Arc::clone(file));
   }
   let file = Arc::new(File::open(path)?);
   let actual = identity(&file.metadata()?);
   files.retain(|(_, f)| !f.metadata().is_ok_and(|meta| meta.nlink() == 0));
   files.push((actual, Arc::clone(&file)));
   drop(files);
   if actual != id {
      return Err(io::ErrorKind::Interrupted.into());
   }
   Ok(file)
}

fn sidecar(database: &Path, suffix: &str) -> std::path::PathBuf {
   let mut path = database.as_os_str().to_owned();
   path.push(suffix);
   path.into()
}

fn optional(path: &Path) -> io::Result<Option<Metadata>> {
   match fs::metadata(path) {
      Ok(meta) => Ok(Some(meta)),
      Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
      Err(e) => Err(e),
   }
}

#[derive(Clone, PartialEq, Eq)]
struct Version {
   db:     Identity,
   shm:    Option<Identity>,
   wal:    Option<Identity>,
   header: [u8; 48],
   main:   [u8; 32],
   // nBackfillAttempted, set before a checkpoint copies any frame into the main file.
   copied: u32,
}

impl Version {
   const fn frames(&self) -> u32 {
      let h = &self.header;
      u32::from_ne_bytes([h[16], h[17], h[18], h[19]])
   }

   // Appended commits leave every page `before` read in place: frames up to its
   // mxFrame are rewritten only after a restart, which changes the salts, and
   // the main file only takes frames up to `copied`. SQLite opens its own
   // snapshots on the same condition.
   fn keeps(&self, before: &Self) -> bool {
      (self.db, self.shm, self.wal, self.main) == (before.db, before.shm, before.wal, before.main)
         && self.header[32..40] == before.header[32..40]
         && self.frames() >= before.frames()
         && self.copied <= before.frames()
   }

   fn read(database: &Path) -> io::Result<Self> {
      let db = identity(&fs::metadata(database)?);
      let shm_path = sidecar(database, "-shm");
      let shm = optional(&shm_path)?.as_ref().map(identity);
      let wal = optional(&sidecar(database, "-wal"))?
         .filter(|m| m.len() > 0)
         .as_ref()
         .map(identity);
      let mut header = [0; 48];
      let mut main = [0; 32];
      let mut copied = 0;
      if let Some(id) = shm {
         // SQLite publishes the second copy first. A mismatch means a commit
         // or recovery is still publishing its header (sqlite.org/walformat.html).
         let mut pair = [0; 136];
         pin(&shm_path, id)?.read_exact_at(&mut pair, 0)?;
         header.copy_from_slice(&pair[..48]);
         copied = u32::from_ne_bytes([pair[128], pair[129], pair[130], pair[131]]);
         // WalIndexHdr uses the native-endian SQLite rolling checksum.
         let mut a = 0_u32;
         let mut b = 0_u32;
         for &[w, x, y, z, i, j, k, l] in header[..40].as_chunks::<8>().0 {
            a = a
               .wrapping_add(u32::from_ne_bytes([w, x, y, z]))
               .wrapping_add(b);
            b = b
               .wrapping_add(u32::from_ne_bytes([i, j, k, l]))
               .wrapping_add(a);
         }
         if header != pair[48..96]
            || header[..4] != 3_007_000_u32.to_ne_bytes()
            || header[12] != 1
            || header[40..44] != a.to_ne_bytes()
            || header[44..] != b.to_ne_bytes()
         {
            return Err(io::ErrorKind::Interrupted.into());
         }
      } else if wal.is_some()
         || optional(&sidecar(database, "-journal"))?.is_some_and(|m| m.len() > 0)
      {
         // No published commit boundary. Never guess from WAL length or mtime.
         return Err(io::ErrorKind::WouldBlock.into());
      } else {
         // A checkpointed, closed cache or the harness's rollback-mode database.
         // Includes SQLite's change counter and page count.
         pin(database, db)?.read_exact_at(&mut main, 0)?;
      }
      Ok(Self {
         db,
         shm,
         wal,
         header,
         main,
         copied,
      })
   }
}

struct View {
   db:        Arc<File>,
   wal:       Option<File>,
   pages:     HashMap<u64, u64>,
   page_size: u64,
   len:       u64,
}

impl View {
   // Share only page offsets, never SQLite session state or result rows.
   fn get(database: &Path, version: &Version) -> io::Result<Arc<Self>> {
      static LAST: Mutex<Option<(Version, Arc<View>)>> = Mutex::new(None);
      let cached = LAST
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .as_ref()
         .filter(|(v, _)| v == version)
         .map(|(_, view)| Arc::clone(view));
      if let Some(view) = cached {
         return Ok(view);
      }
      // A view built across a restart is never used: query's check rejects it
      // and no later version matches its key.
      let view = Arc::new(Self::new(database, version)?);
      *LAST.lock().unwrap_or_else(PoisonError::into_inner) =
         Some((version.clone(), Arc::clone(&view)));
      Ok(view)
   }

   fn new(database: &Path, version: &Version) -> io::Result<Self> {
      let db = pin(database, version.db)?;
      let mut view = Self {
         len: db.metadata()?.len(),
         db,
         wal: None,
         pages: HashMap::new(),
         page_size: 4096,
      };
      let Some(id) = version.shm else {
         return Ok(view);
      };
      let h = &version.header;
      let frames = version.frames();
      if frames == 0 {
         return Ok(view);
      }
      let size = u16::from_ne_bytes([h[14], h[15]]);
      if size != 1 && (size < 512 || !size.is_power_of_two()) {
         return Err(io::ErrorKind::InvalidData.into());
      }
      view.page_size = if size == 1 { 65536 } else { u64::from(size) };
      let db_size = u32::from_ne_bytes([h[20], h[21], h[22], h[23]]);
      view.len = u64::from(db_size) * view.page_size;
      let wal = File::open(sidecar(database, "-wal"))?;
      let meta = wal.metadata()?;
      let frame_size = 24 + view.page_size;
      if Some(identity(&meta)) != version.wal || meta.len() < 32 + u64::from(frames) * frame_size {
         return Err(io::ErrorKind::Interrupted.into());
      }
      let mut last = [0; 24];
      wal.read_exact_at(&mut last, 32 + (u64::from(frames) - 1) * frame_size)?;
      if last[8..16] != h[32..40] || db_size == 0 || last[4..8] != db_size.to_be_bytes() {
         return Err(io::ErrorKind::Interrupted.into());
      }
      view.wal = Some(wal);
      // Each 32 KiB index block starts with 4096 native page numbers, except
      // the first where the header takes 136 bytes. Later frames win.
      let shm = pin(&sidecar(database, "-shm"), id)?;
      let mut block = [0; 16384];
      let mut offset = 0;
      let mut frame = 0;
      while frame < frames {
         let skip = if frame == 0 { 136 } else { 0 };
         let count = (frames - frame).min(4096) as usize;
         let bytes = &mut block[skip..(skip + 4 * count).min(16384)];
         shm.read_exact_at(bytes, offset + skip as u64)?;
         for page in bytes.as_chunks::<4>().0 {
            let number = u64::from(u32::from_ne_bytes(*page));
            if number == 0 {
               return Err(io::ErrorKind::InvalidData.into());
            }
            view
               .pages
               .insert(number - 1, 32 + u64::from(frame) * frame_size + 24);
            frame += 1;
         }
         offset += 32768;
      }
      Ok(view)
   }

   fn read(&self, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
      while !buf.is_empty() {
         let within = offset % self.page_size;
         let n = buf
            .len()
            .min(usize::try_from(self.page_size - within).unwrap_or(usize::MAX));
         let (chunk, rest) = buf.split_at_mut(n);
         if let Some(base) = self.pages.get(&(offset / self.page_size))
            && let Some(wal) = &self.wal
         {
            wal.read_exact_at(chunk, base + within)?;
         } else {
            self.db.read_exact_at(chunk, offset)?;
         }
         buf = rest;
         offset += n as u64;
      }
      Ok(())
   }
}

pub(super) fn query(
   database: &Path,
   flags: OpenFlags,
   mut run: impl FnMut(&Connection) -> Result<Rows, StoreError>,
) -> Result<Rows, StoreError> {
   for delay in [0, 1, 2, 4, 8, 16] {
      if delay != 0 {
         std::thread::sleep(Duration::from_millis(delay));
      }
      let Ok(before) = Version::read(database) else {
         continue;
      };
      let Ok(view) = View::get(database, &before) else {
         continue;
      };
      let conn = open(view, flags)?;
      let result = run(&conn);
      if Version::read(database).is_ok_and(|after| after.keeps(&before)) {
         return result;
      }
   }
   Err(StoreError::Sql {
      message: "cache changed or has no readable snapshot".to_owned(),
   })
}

#[repr(C)]
struct Handle {
   base: ffi::sqlite3_file,
   view: Arc<View>,
}

thread_local! {
   #[cfg_attr(
      target_os = "android",
      allow(
         clippy::missing_const_for_thread_local,
         reason = "Android Clippy flags this already-const initializer"
      )
   )]
   static OPENING: Cell<Option<Arc<View>>> = const { Cell::new(None) };
}

fn open(view: Arc<View>, flags: OpenFlags) -> Result<Connection, StoreError> {
   static REGISTERED: OnceLock<bool> = OnceLock::new();
   let registered = REGISTERED.get_or_init(|| {
      // SAFETY: unix-none is a static VFS that lives for the process. The copy
      // is leaked and its name is static, so both outlive every lookup.
      unsafe {
         let Some(base) = ffi::sqlite3_vfs_find(c"unix-none".as_ptr()).as_ref() else {
            return false;
         };
         let vfs = Box::new(ffi::sqlite3_vfs {
            zName: c"sunbird-cache".as_ptr(),
            szOsFile: base
               .szOsFile
               .max(c_int::try_from(size_of::<Handle>()).unwrap_or(c_int::MAX)),
            xOpen: Some(open_file),
            pNext: ptr::null_mut(),
            ..*base
         });
         ffi::sqlite3_vfs_register(Box::into_raw(vfs), 0) == ffi::SQLITE_OK
      }
   });
   if !registered {
      return Err(StoreError::Sql {
         message: "cache VFS unavailable".to_owned(),
      });
   }
   OPENING.set(Some(view));
   let conn = Connection::open_with_flags_and_vfs("/sunbird-cache", flags, "sunbird-cache");
   OPENING.take();
   Ok(conn?)
}

unsafe extern "C" fn open_file(
   _: *mut ffi::sqlite3_vfs,
   name: *const c_char,
   file: *mut ffi::sqlite3_file,
   flags: c_int,
   out: *mut c_int,
) -> c_int {
   // SQLite may spill a large sort to a private temporary file.
   if name.is_null() {
      // SAFETY: szOsFile includes the original VFS's file size. Forward only
      // unnamed temporaries, never Phoenix's database or its sidecars.
      unsafe {
         let base = ffi::sqlite3_vfs_find(c"unix-none".as_ptr());
         if let Some(open) = base.as_ref().and_then(|vfs| vfs.xOpen) {
            return open(base, name, file, flags, out);
         }
      }
      return ffi::SQLITE_CANTOPEN;
   }
   if flags & ffi::SQLITE_OPEN_MAIN_DB == 0 {
      return ffi::SQLITE_CANTOPEN;
   }
   let Some(view) = OPENING.take() else {
      return ffi::SQLITE_CANTOPEN;
   };
   // SAFETY: SQLite allocated szOsFile bytes and may request the open flags.
   unsafe {
      file.cast::<Handle>().write(Handle {
         base: ffi::sqlite3_file {
            pMethods: &raw const METHODS,
         },
         view,
      });
      if !out.is_null() {
         *out = ffi::SQLITE_OPEN_READONLY;
      }
   }
   ffi::SQLITE_OK
}

unsafe extern "C" fn close(file: *mut ffi::sqlite3_file) -> c_int {
   // SAFETY: SQLite calls xClose once after a successful xOpen and owns the
   // allocation.
   unsafe { ptr::drop_in_place(file.cast::<Handle>()) };
   ffi::SQLITE_OK
}

unsafe extern "C" fn read(
   file: *mut ffi::sqlite3_file,
   data: *mut c_void,
   size: c_int,
   offset: i64,
) -> c_int {
   let (Ok(size), Ok(offset)) = (usize::try_from(size), u64::try_from(offset)) else {
      return ffi::SQLITE_IOERR_READ;
   };
   // SAFETY: SQLite passes a live Handle and writable storage for size bytes.
   // Initialize it before borrowing it as a byte slice.
   let (view, buf) = unsafe {
      ptr::write_bytes(data.cast::<u8>(), 0, size);
      (
         &(*file.cast::<Handle>()).view,
         std::slice::from_raw_parts_mut(data.cast::<u8>(), size),
      )
   };
   let available = usize::try_from(view.len.saturating_sub(offset)).unwrap_or(usize::MAX);
   if view.read(&mut buf[..available.min(size)], offset).is_err() {
      ffi::SQLITE_IOERR_READ
   } else if available < size {
      ffi::SQLITE_IOERR_SHORT_READ
   } else {
      ffi::SQLITE_OK
   }
}

unsafe extern "C" fn size(file: *mut ffi::sqlite3_file, out: *mut i64) -> c_int {
   // SAFETY: SQLite passes a live Handle and writable output.
   unsafe { *out = (&*file.cast::<Handle>()).view.len.cast_signed() };
   ffi::SQLITE_OK
}

const extern "C" fn immutable(_: *mut ffi::sqlite3_file) -> c_int {
   ffi::SQLITE_IOCAP_IMMUTABLE
}
const extern "C" fn control(_: *mut ffi::sqlite3_file, _: c_int, _: *mut c_void) -> c_int {
   ffi::SQLITE_NOTFOUND
}
const extern "C" fn noop(_: *mut ffi::sqlite3_file, _: c_int) -> c_int {
   ffi::SQLITE_OK
}

const extern "C" fn write(_: *mut ffi::sqlite3_file, _: *const c_void, _: c_int, _: i64) -> c_int {
   ffi::SQLITE_READONLY
}
const extern "C" fn truncate(_: *mut ffi::sqlite3_file, _: i64) -> c_int {
   ffi::SQLITE_READONLY
}
const extern "C" fn reserved(_: *mut ffi::sqlite3_file, _: *mut c_int) -> c_int {
   ffi::SQLITE_IOERR_CHECKRESERVEDLOCK
}
const extern "C" fn sector(_: *mut ffi::sqlite3_file) -> c_int {
   4096
}

static METHODS: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
   iVersion:               1,
   xClose:                 Some(close),
   xRead:                  Some(read),
   xWrite:                 Some(write),
   xTruncate:              Some(truncate),
   xSync:                  Some(noop),
   xCheckReservedLock:     Some(reserved),
   xSectorSize:            Some(sector),
   xFileSize:              Some(size),
   xDeviceCharacteristics: Some(immutable),
   xFileControl:           Some(control),
   xLock:                  Some(noop),
   xUnlock:                Some(noop),
   xShmMap:                None,
   xShmLock:               None,
   xShmBarrier:            None,
   xShmUnmap:              None,
   xFetch:                 None,
   xUnfetch:               None,
};

#[cfg(test)]
mod tests {
   use super::*;
   use crate::store::{
      Cell,
      execute,
      sqlite,
   };

   fn fixture(name: &str, test: impl FnOnce(&Path, &Connection)) {
      let dir = std::env::temp_dir().join(format!("sunbird-{name}-{}", std::process::id()));
      fs::create_dir(&dir).unwrap();
      let database = dir.join("cache.sqlite");
      let writer = Connection::open(&database).unwrap();
      test(&database, &writer);
      drop(writer);
      fs::remove_dir_all(dir).unwrap();
   }

   #[test]
   fn committed_pages_and_fresh_sessions() {
      fixture("wal", |db, writer| {
         writer
            .execute_batch(
               "PRAGMA page_size=1024;
                PRAGMA journal_mode=WAL;
                PRAGMA wal_autocheckpoint=0;
                CREATE TABLE data(v);
                INSERT INTO data VALUES ('a');
                CREATE TABLE padding(v);
                INSERT INTO padding VALUES (zeroblob(5100000));
                UPDATE data SET v='b';",
            )
            .unwrap();
         let read = |expected: &str| {
            let rows = sqlite(db, "SELECT v FROM data /* temp */", &[]).unwrap();
            assert_eq!(rows.first("v").and_then(Cell::text), Some(expected));
         };
         // More than 4062 frames, including a later version of a page from block one.
         read("b");
         writer
            .execute_batch("BEGIN; UPDATE data SET v='in flight';")
            .unwrap();
         read("b");
         writer
            .execute_batch("ROLLBACK; PRAGMA wal_checkpoint(RESTART); UPDATE data SET v='c';")
            .unwrap();
         read("c");
         let wal = db.with_file_name("cache.sqlite-wal");
         let before = fs::metadata(&wal).unwrap();
         writer.execute_batch("UPDATE data SET v='d';").unwrap();
         fs::File::options()
            .write(true)
            .open(&wal)
            .unwrap()
            .set_modified(before.modified().unwrap())
            .unwrap();
         assert_eq!(before.len(), fs::metadata(&wal).unwrap().len());
         read("d");
         writer
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
         read("d");
         writer.execute_batch("UPDATE data SET v='e';").unwrap();
         sqlite(db, "BEGIN", &[]).unwrap();
         sqlite(db, "PRAGMA reverse_unordered_selects=ON", &[]).unwrap();
         let pragma = sqlite(db, "PRAGMA reverse_unordered_selects", &[]).unwrap();
         assert!(matches!(
            pragma.first("reverse_unordered_selects"),
            Some(Cell::Integer(0))
         ));
         assert!(sqlite(db, "UPDATE data SET v='bad'", &[]).is_err());
         read("e");
      });
   }

   #[test]
   fn unpublished_wal_never_falls_back_to_the_main_file() {
      fixture("unpublished", |db, writer| {
         writer
            .execute_batch(
               "PRAGMA journal_mode=WAL;
                CREATE TABLE data(v);
                INSERT INTO data VALUES ('old');
                PRAGMA wal_checkpoint(TRUNCATE);
                UPDATE data SET v='new';",
            )
            .unwrap();
         let copy = db.with_file_name("copy.sqlite");
         fs::copy(db, &copy).unwrap();
         fs::copy(sidecar(db, "-wal"), sidecar(&copy, "-wal")).unwrap();
         let read = || sqlite(&copy, "SELECT v FROM data", &[]);
         assert!(read().is_err());
         fs::write(sidecar(&copy, "-shm"), [0; 136]).unwrap();
         assert!(read().is_err());
      });
   }

   #[test]
   fn corrupt_index_or_log_fails_closed() {
      fixture("corrupt", |db, writer| {
         writer
            .execute_batch(
               "PRAGMA journal_mode=WAL;
                PRAGMA wal_autocheckpoint=0;
                CREATE TABLE data(v);
                INSERT INTO data VALUES ('a');",
            )
            .unwrap();
         let shm = fs::read(sidecar(db, "-shm")).unwrap();
         let wal = fs::read(sidecar(db, "-wal")).unwrap();
         let copy = db.with_file_name("copy.sqlite");
         fs::copy(db, &copy).unwrap();
         let read = |shm: &[u8], wal: &[u8]| {
            fs::write(sidecar(&copy, "-shm"), shm).unwrap();
            fs::write(sidecar(&copy, "-wal"), wal).unwrap();
            sqlite(&copy, "SELECT v FROM data", &[])
         };
         let mut unnumbered = shm.clone();
         unnumbered[136..140].fill(0);
         // A valid header over a cut index, a cut log, and a frame with no page.
         assert!(read(&shm[..140], &wal).is_err());
         assert!(read(&shm, &wal[..wal.len() - 1]).is_err());
         assert!(read(&unnumbered, &wal).is_err());
         let rows = read(&shm, &wal).unwrap();
         assert_eq!(rows.first("v").and_then(Cell::text), Some("a"));
      });
   }

   #[test]
   fn account_cache_replaced_at_the_same_path() {
      fixture("replace", |db, writer| {
         let sql = "SELECT v FROM data";
         writer
            .execute_batch("CREATE TABLE data(v); INSERT INTO data VALUES('old');")
            .unwrap();
         assert_eq!(
            sqlite(db, sql, &[])
               .unwrap()
               .first("v")
               .and_then(Cell::text),
            Some("old")
         );
         let new = db.with_file_name("replacement.sqlite");
         Connection::open(&new)
            .unwrap()
            .execute_batch("CREATE TABLE data(v); INSERT INTO data VALUES('new');")
            .unwrap();
         fs::rename(new, db).unwrap();
         assert_eq!(
            sqlite(db, sql, &[])
               .unwrap()
               .first("v")
               .and_then(Cell::text),
            Some("new")
         );
      });
   }

   #[test]
   fn overlapping_writes_keep_only_untouched_snapshots() {
      fixture("concurrent", |db, writer| {
         writer
            .execute_batch(
               "PRAGMA journal_mode=WAL;
                PRAGMA wal_autocheckpoint=0;
                CREATE TABLE t(v);
                INSERT INTO t VALUES ('0');",
            )
            .unwrap();
         let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
         // An appended commit keeps the first result, a checkpoint past it or a
         // restart discards it.
         for (step, checkpoint, attempts) in [(1, "", 1), (2, "PASSIVE", 2), (3, "TRUNCATE", 2)] {
            let mut tries = 0;
            let rows = query(db, flags, |conn| {
               tries += 1;
               let result = execute(conn, "SELECT v FROM t", &[])?;
               if tries == 1 {
                  writer
                     .execute(&format!("UPDATE t SET v='{step}'"), [])
                     .unwrap();
                  if !checkpoint.is_empty() {
                     let busy: i32 = writer
                        .query_row(&format!("PRAGMA wal_checkpoint({checkpoint})"), [], |r| {
                           r.get(0)
                        })
                        .unwrap();
                     assert_eq!(busy, 0);
                  }
               }
               Ok(result)
            })
            .unwrap();
            let expected = (step - 2 + attempts).to_string();
            assert_eq!(
               (tries, rows.first("v").and_then(Cell::text)),
               (attempts, Some(&*expected))
            );
         }
      });
   }
}
