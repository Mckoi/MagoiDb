//! The names of files, and making them durable (`docs/directory-sync-plan.md`).
//!
//! Syncing a file keeps its contents. Its name is in its directory, and a power loss
//! may undo a file's creation or rename until the directory is synced too. So whoever
//! goes on to rely on a name, by deleting another copy or by answering, calls
//! [`sync_dir`] first.
//!
//! In tests every name made here is noted in `test_support::names` until its directory
//! is synced, whether or not syncing is on, and a simulated power loss undoes those
//! still noted. A name nothing relies on (a temporary file's, a `.corrupt` file's, the
//! cut-off file's) is made with `std::fs` instead.

#[cfg(unix)]
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

/// The directory that holds the name of `path`.
pub(crate) fn dir_of(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// Renames `from` to `to`, a name in the same directory. Not durable until
/// [`sync_dir`].
pub(crate) fn rename(from: &Path, to: &Path) -> io::Result<()> {
    debug_assert_eq!(dir_of(from), dir_of(to));
    #[cfg(test)]
    let replaced = std::fs::read(to).ok();
    std::fs::rename(from, to)?;
    #[cfg(test)]
    crate::test_support::names::renamed(from, to, replaced);
    Ok(())
}

/// Notes that `path` was created. Does nothing outside tests.
pub(crate) fn created(path: &Path) {
    #[cfg(test)]
    crate::test_support::names::created(path);
    #[cfg(not(test))]
    let _ = path;
}

/// Makes `dir` and every missing directory above it, and returns those it made, the
/// outermost first. Their names are not durable until the directory above each is
/// synced.
pub(crate) fn create_dirs(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut made: Vec<PathBuf> = dir
        .ancestors()
        .take_while(|d| !d.as_os_str().is_empty() && !d.exists())
        .map(Path::to_path_buf)
        .collect();
    made.reverse();
    std::fs::create_dir_all(dir)?;
    for dir in &made {
        created(dir);
    }
    Ok(made)
}

/// [`create_dirs`], with the name of each directory it made durable. The parent of a
/// directory that was there already is not opened: this user may not be able to read
/// it.
pub(crate) fn create_dirs_synced(dir: &Path) -> io::Result<()> {
    for made in create_dirs(dir)? {
        sync_dir(dir_of(&made), true)?;
    }
    Ok(())
}

/// Makes every name in `dir`, a directory, durable, on Unix and with `sync` on.
/// Windows has no such call.
///
/// Call it with syncing off too: the tests' record of names follows it. One that
/// failed is never tried again: a later one can succeed although the name was lost.
pub(crate) fn sync_dir(dir: &Path, sync: bool) -> io::Result<()> {
    #[cfg(test)]
    {
        if crate::test_support::switches::skip_dir_sync() {
            // Broken on purpose: the names stay as a power loss may undo them.
            return Ok(());
        }
        if crate::test_support::failing_syncs::contains(dir) {
            return Err(io::Error::other("a sync made to fail by a test"));
        }
    }
    #[cfg(unix)]
    if sync {
        File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = (dir, sync);
    #[cfg(test)]
    crate::test_support::names::synced(dir);
    Ok(())
}

#[cfg(test)]
mod tests;
