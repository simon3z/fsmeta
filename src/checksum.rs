//! SHA1 checksum computation.

use anyhow::Result;
use sha1::{Digest, Sha1};
use std::fs::File;
use std::io::Read;

/// Compute SHA1 of a file's content.
pub fn sha1_checksum(path: &std::path::Path) -> Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let mut hasher = Sha1::new();
    // 64 KiB: fewer read syscalls per file than the previous 8 KiB, which
    // matters on real (non-page-cache) disks where checksumming large files
    // is the dominant cost of a dump.
    let mut buf = [0u8; 65_536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }

    Ok(hasher.finalize().to_vec())
}
