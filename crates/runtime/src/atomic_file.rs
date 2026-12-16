//! Same-directory replacement for runtime JSON files.

use std::{
   fs::{
      self,
      OpenOptions,
   },
   io::{
      self,
      ErrorKind,
      Write as _,
   },
   path::{
      Path,
      PathBuf,
   },
   sync::atomic::{
      AtomicU64,
      Ordering,
   },
};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// Keep the old file until a complete replacement has been written and synced.
pub fn write_if_changed(path: &Path, bytes: &[u8]) -> io::Result<()> {
   match fs::read(path) {
      Ok(old) if old == bytes => return Ok(()),
      Ok(_) => {},
      Err(err) if err.kind() == ErrorKind::NotFound => {},
      Err(err) => return Err(err),
   }
   replace(path, bytes)
}

pub fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
   Replacement::prepare(path, bytes)?.publish()
}

/// A synced same-directory replacement awaiting its final authorization.
pub(crate) struct Replacement {
   path:      PathBuf,
   temporary: Option<PathBuf>,
}

impl Replacement {
   pub(crate) fn prepare(path: &Path, bytes: &[u8]) -> io::Result<Self> {
      if let Some(parent) = path.parent() {
         fs::create_dir_all(parent)?;
      }
      let (tmp, mut file) = loop {
         let id = NEXT.fetch_add(1, Ordering::Relaxed);
         let tmp = path.with_file_name(format!(".sunbird-{}-{id}.tmp", std::process::id()));
         let mut options = OpenOptions::new();
         options.write(true).create_new(true);
         #[cfg(unix)]
         {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
         }
         match options.open(&tmp) {
            Ok(file) => break (tmp, file),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {},
            Err(err) => return Err(err),
         }
      };
      let replacement = Self { path: path.to_owned(), temporary: Some(tmp) };
      let result = file.write_all(bytes).and_then(|()| file.sync_all());
      drop(file);
      result?;
      Ok(replacement)
   }

   pub(crate) fn publish(mut self) -> io::Result<()> {
      // Keep the temporary file owned by self until rename succeeds.
      let temporary = self.temporary.as_ref().expect("unpublished replacement");
      fs::rename(temporary, &self.path)?;
      self.temporary.take();
      Ok(())
   }
}

impl Drop for Replacement {
   fn drop(&mut self) {
      if let Some(temporary) = self.temporary.take() {
         let _ = fs::remove_file(temporary);
      }
   }
}
