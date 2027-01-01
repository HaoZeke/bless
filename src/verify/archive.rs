//! Check the single tar stream written by pack. Archive names never
//! become paths to open, even for the first member.

use std::io::{BufRead, BufReader, Read};

use flate2::bufread::GzDecoder;
use tar::{Entries, Entry, EntryType};

use super::{check_log, drain, inventory, local_name, Inventory};
use crate::cli::ReceiptFiles;
use crate::error::BlessError;
use crate::{receipt, safe_fs};

fn invalid(reason: &str) -> BlessError {
    BlessError::Config(format!("invalid packed run: {reason}"))
}

fn next<'a, R: Read>(entries: &mut Entries<'a, R>) -> Result<Entry<'a, R>, BlessError> {
    entries
        .next()
        .transpose()?
        .ok_or_else(|| invalid("missing member"))
}

fn member<'a, R: Read>(entries: &mut Entries<'a, R>) -> Result<(String, Entry<'a, R>), BlessError> {
    let mut file = next(entries)?;
    // Raw iteration lets us bound the only extension the packer writes
    // before reading its contents. The regular GNU name field is 100 bytes.
    let mut name = file.path_bytes().into_owned();
    if file.header().entry_type().is_gnu_longname() {
        let size = file.size();
        if name != b"././@LongLink" || !(102..=4097).contains(&size) {
            return Err(invalid("bad long name header"));
        }
        name.resize(size as usize, 0);
        file.read_exact(&mut name)?;
        if name.pop() != Some(0) {
            return Err(invalid("unterminated long name"));
        }
        file = next(entries)?;
        let prefix = file.path_bytes();
        if prefix.is_empty() || !name.starts_with(&prefix) {
            return Err(invalid("long name disagrees with file header"));
        }
    }
    if file.header().entry_type() != EntryType::Regular {
        return Err(invalid("expected a regular file"));
    }
    let name = String::from_utf8(name).map_err(|_| invalid("non-UTF-8 name"))?;
    if local_name(&name)? != name {
        return Err(invalid("expected a single filename"));
    }
    Ok((name, file))
}

pub(super) fn verify(input: &ReceiptFiles) -> Result<Inventory, BlessError> {
    let file = safe_fs::open_read_nofollow(&input.path)?;
    let mut archive = tar::Archive::new(GzDecoder::new(BufReader::new(file)));
    let mut entries = archive.entries()?.raw(true);
    let (name, run) = {
        let (name, mut first) = member(&mut entries)?;
        if first.size() > receipt::MAX_RECEIPT_BYTES as u64 {
            return Err(invalid("oversized receipt"));
        }
        let mut bytes = vec![0; first.size() as usize];
        first.read_exact(&mut bytes)?;
        (name, inventory(input, bytes)?)
    };
    for log in &run.receipt.logs {
        let (path, entry) = member(&mut entries)?;
        if path != log.path || path == name {
            return Err(invalid("unexpected log filename or order"));
        }
        check_log(log, entry.size(), entry, drain)?;
    }
    if entries.next().transpose()?.is_some() {
        return Err(invalid("extra member"));
    }
    // tar consumes the first zero block. Require the packer's second block,
    // read through the gzip trailer and reject even a valid second member.
    let mut gzip = archive.into_inner();
    let mut end = [0; 512];
    gzip.read_exact(&mut end)?;
    if end != [0; 512] || gzip.read(&mut [0])? != 0 || !gzip.into_inner().fill_buf()?.is_empty() {
        return Err(invalid("unexpected data after end of archive"));
    }
    Ok(run)
}
