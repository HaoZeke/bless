//! Creates and opens files without following a trailing symlink.
//!
//! New files use [`OpenOptions::create_new`] (`O_CREAT | O_EXCL`). On Unix every
//! open also sets `O_NOFOLLOW`, so a symlink at the final path component is an
//! error instead of a write or read of the target.

use std::fs::{File, OpenOptions};
use std::io;
#[cfg(feature = "serve")]
use std::io::Write;
use std::path::Path;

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
    nofollow(&mut opts);
    opts.open(path)
}

#[cfg(feature = "serve")]
pub(crate) fn open_append_nofollow(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    nofollow(&mut opts);
    opts.open(path)
}

pub(crate) fn copy_to_new_file(src: &Path, dest: &Path) -> io::Result<u64> {
    let mut input = open_read_nofollow(src)?;
    let perms = input.metadata()?.permissions();
    let mut output = create_exclusive(dest)?;
    let copied = io::copy(&mut input, &mut output)?;
    output.set_permissions(perms)?;
    Ok(copied)
}

#[cfg(feature = "serve")]
pub(crate) fn append_bytes_nofollow(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = open_append_nofollow(path)?;
    file.write_all(bytes)?;
    Ok(())
}

#[cfg(unix)]
fn nofollow(opts: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;
    opts.custom_flags(libc::O_NOFOLLOW);
}
