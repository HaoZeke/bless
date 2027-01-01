//! Creates and opens files without following a trailing symlink.
//!
//! New files use [`OpenOptions::create_new`] (`O_CREAT | O_EXCL`). On Unix every
//! open also sets `O_NOFOLLOW`, so a symlink at the final path component is an
//! error instead of a write or read of the target.

use std::fs::{self, File, OpenOptions};
#[cfg(any(feature = "serve", test))]
use std::io::Write;
use std::io::{self, Read};
use std::path::Path;
use tempfile::NamedTempFile;

pub(crate) fn create_exclusive(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    nofollow(&mut opts);
    opts.open(path)
}

pub(crate) fn open_read_nofollow(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Opening a FIFO must not wait for a writer before the type check.
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    Ok(file)
}

#[cfg(feature = "serve")]
pub(crate) fn open_append_nofollow(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular index file",
        ));
    }
    Ok(file)
}

pub(crate) fn copy_to_new_file(src: &Path, dest: &Path) -> io::Result<u64> {
    let mut input = open_read_nofollow(src)?;
    let mut output = create_exclusive(dest)?;
    let copied = io::copy(&mut input, &mut output)?;
    Ok(copied)
}

#[cfg(feature = "serve")]
pub(crate) fn append_bytes_nofollow(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = open_append_nofollow(path)?;
    file.write_all(bytes)?;
    file.sync_data()
}

/// Read up to `max_bytes` from `path` without following a trailing symlink.
///
/// Fails with [`io::ErrorKind::InvalidData`] if the file contains more than
/// `max_bytes` bytes, preventing unbounded allocation on untrusted inputs.
pub(crate) fn read_bounded_nofollow(path: &Path, max_bytes: usize) -> io::Result<Vec<u8>> {
    let file = open_read_nofollow(path)?;
    let limit = (max_bytes as u64).saturating_add(1);
    let mut buf = Vec::new();
    file.take(limit).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum allowed size of {max_bytes} bytes"),
        ));
    }
    Ok(buf)
}

/// Reject a conflicting destination before starting a child. Publication also
/// uses a no-replace operation in case the name changes during the run.
pub(crate) fn require_new(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("destination already exists: {}", path.display()),
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// Write privately, sync, then publish in the same directory. The temporary
/// disappears on write errors and when another writer claims the filename.
pub(crate) fn publish_new(
    dest: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    require_new(dest)?;
    publish_file(dest, false, write)
}

fn publish_file(
    dest: &Path,
    replace: bool,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let parent = parent_dir(dest);
    let mut tmp = NamedTempFile::new_in(parent)?;
    write(tmp.as_file_mut())?;
    tmp.as_file().sync_all()?;
    if replace {
        reject_symlink_or_dir(dest)?;
        tmp.persist(dest).map_err(|e| e.error)?;
    } else {
        tmp.persist_noclobber(dest).map_err(|e| e.error)?;
    }
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok(())
}

/// Exercise the replacement variant independently of create-only captures.
#[cfg(test)]
fn write_atomic_nofollow(dest: &Path, bytes: &[u8]) -> io::Result<()> {
    publish_file(dest, true, |file| file.write_all(bytes))
}

fn reject_symlink_or_dir(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing to follow symlink at {}", path.display()),
                ))
            } else if meta.is_dir() {
                Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("destination is a directory: {}", path.display()),
                ))
            } else {
                Ok(())
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(unix)]
fn nofollow(opts: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;
    opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_atomic_creates_and_replaces_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("receipt.capnp.bin");
        write_atomic_nofollow(&path, b"first").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"first");
        write_atomic_nofollow(&path, b"second-bytes").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second-bytes");
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_refuses_symlink_and_preserves_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("secret");
        fs::write(&target, b"keep").unwrap();
        let link = dir.path().join("receipt.capnp.bin");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = write_atomic_nofollow(&link, b"overwrite").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read(&target).unwrap(), b"keep");
    }

    #[test]
    fn write_atomic_refuses_directory() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("subdir");
        fs::create_dir(&sub).unwrap();
        let err = write_atomic_nofollow(&sub, b"data").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn read_bounded_accepts_exact_limit_and_rejects_oversize() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("buf.bin");
        fs::write(&path, vec![0xABu8; 16]).unwrap();
        assert_eq!(read_bounded_nofollow(&path, 16).unwrap().len(), 16);
        let err = read_bounded_nofollow(&path, 15).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
