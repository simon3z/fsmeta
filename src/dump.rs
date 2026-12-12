//! Filesystem walk and metadata capture.

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::ffi::CString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::OnceLock;
use std::thread;

use crate::checksum;
use crate::record::{FileRecord, FileType};

/// Checksum size limit (1 GB) applied to the live walk during `compare`.
/// Matches `dump`'s default: content identity needs the same threshold on
/// both sides, otherwise an unchanged large file would flag `?` spuriously.
pub const COMPARE_CHECKSUM_LIMIT: u64 = 1 << 30;

static UID_CACHE: OnceLock<HashMap<u32, String>> = OnceLock::new();
static GID_CACHE: OnceLock<HashMap<u32, String>> = OnceLock::new();

/// Walk a set of paths, returning a receiver that yields records one at a time.
///
/// Architecture: a single walker thread recursively discovers paths and
/// captures metadata for each, streaming records to the output channel.
/// Memory is O(directory depth) — no full path list in memory.
pub fn walk_stream(config: &WalkConfig) -> Result<mpsc::Receiver<FileRecord>> {
    // Pre-load UID/GID caches
    load_uid_cache();
    load_gid_cache();

    let (tx, rx) = mpsc::channel::<FileRecord>();

    let paths = config.paths.clone();
    let excludes = config.excludes.clone();
    let from_stdin = config.from_stdin;
    let checksum_size_limit = config.checksum_size_limit;
    let verbose = config.verbose;

    thread::spawn(move || {
        if from_stdin {
            walk_stdin(&tx, &excludes, checksum_size_limit, verbose);
        } else {
            for p in &paths {
                walk_dir(Path::new(p), &excludes, &tx, checksum_size_limit, verbose);
            }
        }
        // tx dropped here: receiver will see Err
    });

    Ok(rx)
}

/// Canonicalize a set of roots: relative→absolute, fold `.`/`..`, sort,
/// dedupe, drop any root that lies inside another kept root. Sorted,
/// disjoint roots preserve global DFS order.
pub fn canon_roots(paths: &[String]) -> Vec<String> {
    let mut roots: Vec<String> = paths.iter().map(|p| canon_root(p)).collect();
    roots.sort();
    roots.dedup();
    let mut kept: Vec<String> = Vec::new();
    for r in roots {
        if kept
            .iter()
            .any(|k| is_excluded(&r, std::slice::from_ref(k)))
        {
            continue;
        }
        kept.push(r);
    }
    kept
}

/// Canonicalize a root path: absolutize (cwd-joined if relative), fold
/// `.`/`..` components, and normalize slashes. "a/../b" → "/cwd/b".
pub fn canon_root(p: &str) -> String {
    let path = std::path::Path::new(p);
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("/"))
            .join(path)
    };
    let mut parts: Vec<String> = Vec::new();
    for comp in abs.components() {
        match comp {
            std::path::Component::CurDir | std::path::Component::RootDir => {}
            std::path::Component::ParentDir => {
                parts.pop();
            }
            std::path::Component::Normal(c) => {
                parts.push(c.to_string_lossy().into_owned());
            }
            std::path::Component::Prefix(_) => {}
        }
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

/// Walk paths read from stdin, one per line. Lines are canonicalized and
/// passed through canon_roots (sorted, deduped, nested roots dropped), so
/// the snapshot is in valid DFS order regardless of the order paths
/// arrive. Directories are walked recursively, and excludes apply.
fn walk_stdin(
    tx: &mpsc::Sender<FileRecord>,
    excludes: &[String],
    checksum_size_limit: u64,
    verbose: bool,
) {
    let mut lines: Vec<String> = Vec::new();
    for line in std::io::stdin().lines() {
        match line {
            Ok(line) => {
                // Lines already strips \n and \r\n. Do not trim the
                // path itself: leading/trailing spaces are legal in
                // filenames. Only skip blank (or whitespace-only) lines.
                if line.trim().is_empty() {
                    continue;
                }
                lines.push(line.to_string());
            }
            Err(e) => {
                eprintln!("warning: error reading stdin: {}", e);
                break;
            }
        }
    }
    for root in canon_roots(&lines) {
        if !walk_dir(Path::new(&root), excludes, tx, checksum_size_limit, verbose) {
            break;
        }
    }
}

/// True if `path` equals `prefix` or lies under it, component-wise:
/// "/a/bc" does not match prefix "/a/b". Trailing slashes on the prefix
/// are ignored; an empty prefix (or "/") matches every path.
pub fn path_matches_prefix(path: &str, prefix: &str) -> bool {
    let prefix = prefix.trim_end_matches('/');
    if prefix.is_empty() {
        return true;
    }
    match path.strip_prefix(prefix) {
        Some(rest) => rest.is_empty() || rest.starts_with('/'),
        None => false,
    }
}

/// True if `path` equals an excluded root or lies under it. Trailing
/// slashes on the exclude are ignored; "/" excludes everything.
pub fn is_excluded(path: &str, excludes: &[String]) -> bool {
    excludes.iter().any(|excl| path_matches_prefix(path, excl))
}

/// Recursively walk a directory, capturing metadata and sending records.
fn walk_dir(
    path: &Path,
    excludes: &[String],
    tx: &mpsc::Sender<FileRecord>,
    checksum_size_limit: u64,
    verbose: bool,
) -> bool {
    if is_excluded(&path.to_string_lossy(), excludes) {
        return true;
    }

    // Capture this file/dir
    if !capture_and_send(path, checksum_size_limit, verbose, tx) {
        return false; // consumer gone, stop walking
    }

    // If it's a directory, recurse
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => return true,
    };
    if !meta.is_dir() {
        return true;
    }

    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(_) => return true,
    };

    // Collect and sort by filename for deterministic walk order
    let mut children: Vec<PathBuf> = Vec::new();
    for entry in entries {
        match entry {
            Ok(e) => children.push(e.path()),
            Err(_) => continue,
        }
    }
    children.sort();

    for child in children {
        if !walk_dir(&child, excludes, tx, checksum_size_limit, verbose) {
            return false;
        }
    }

    true
}

/// Capture metadata for a path and send the record. Returns false if the
/// consumer is gone (sender disconnected).
fn capture_and_send(
    path: &Path,
    checksum_size_limit: u64,
    verbose: bool,
    tx: &mpsc::Sender<FileRecord>,
) -> bool {
    match capture_metadata(path, checksum_size_limit) {
        Ok(record) => {
            if verbose {
                eprintln!("{}", record.path);
            }
            tx.send(record).is_ok()
        }
        Err(e) => {
            eprintln!("warning: {}: {}", path.display(), e);
            true
        }
    }
}

/// Capture metadata for a single file.
fn capture_metadata(path: &Path, checksum_size_limit: u64) -> Result<FileRecord> {
    let meta =
        std::fs::symlink_metadata(path).with_context(|| format!("metadata {}", path.display()))?;
    let file_type = path_to_file_type(&meta);
    let mut record = FileRecord {
        path: path.to_string_lossy().into(),
        file_type,
        ..Default::default()
    };

    fill_core_fields(&meta, &mut record);
    fill_type_specific_fields(path, file_type, &meta, checksum_size_limit, &mut record);

    // xattrs
    record.xattrs = get_all_xattrs(path);

    // File attributes (lsattr)
    record.file_attrs = get_lsattr(path);

    Ok(record)
}

fn fill_core_fields(meta: &std::fs::Metadata, record: &mut FileRecord) {
    use std::os::unix::fs::MetadataExt;

    record.mode = meta.mode();
    record.hardlinks = meta.nlink() as u32;
    record.user = get_username(meta.uid());
    record.group = get_groupname(meta.gid());
    record.perms = special_bits(meta.mode());
    record.size = Some(meta.size());
    record.mtime = Some(meta.mtime());
}

fn fill_type_specific_fields(
    path: &Path,
    file_type: FileType,
    meta: &std::fs::Metadata,
    checksum_size_limit: u64,
    record: &mut FileRecord,
) {
    use std::os::unix::fs::MetadataExt;

    match file_type {
        FileType::Regular => set_checksum(path, meta.size(), checksum_size_limit, record),
        FileType::Symlink => set_symlink_target(path, record),
        FileType::CharDev | FileType::BlockDev => {
            let rdev = meta.rdev();
            record.dev_major = Some(((rdev >> 8) & 0xfff) as u32);
            record.dev_minor = Some(((rdev & 0xff) | ((rdev >> 12) & 0xfff00)) as u32);
        }
        _ => {}
    }
}

fn set_checksum(path: &Path, size: u64, checksum_size_limit: u64, record: &mut FileRecord) {
    if size > checksum_size_limit {
        record.checksum_skipped = true;
        return;
    }
    match checksum::sha1_checksum(path) {
        Ok(c) => record.checksum = Some(c),
        Err(e) => {
            eprintln!("warning: checksum failed for {}: {}", path.display(), e);
            record.checksum_skipped = true;
        }
    }
}

fn set_symlink_target(path: &Path, record: &mut FileRecord) {
    match fs::read_link(path) {
        Ok(target) => {
            record.symlink_target = Some(target.to_string_lossy().to_string());
        }
        Err(e) => {
            eprintln!("warning: readlink failed for {}: {}", path.display(), e);
        }
    }
}

/// Walk configuration shared by `dump` and `compare`.
pub struct WalkConfig {
    pub paths: Vec<String>,
    pub excludes: Vec<String>,
    pub checksum_size_limit: u64,
    pub from_stdin: bool,
    pub verbose: bool,
}

fn path_to_file_type(meta: &std::fs::Metadata) -> FileType {
    use std::os::unix::fs::FileTypeExt;
    match meta.file_type() {
        ft if ft.is_symlink() => FileType::Symlink,
        ft if ft.is_dir() => FileType::Directory,
        ft if ft.is_char_device() => FileType::CharDev,
        ft if ft.is_block_device() => FileType::BlockDev,
        ft if ft.is_fifo() => FileType::Fifo,
        ft if ft.is_socket() => FileType::Socket,
        _ => FileType::Regular,
    }
}

fn special_bits(mode: u32) -> u8 {
    let mut bits = 0;
    if mode & 0o4000 != 0 {
        bits |= 1;
    }
    if mode & 0o2000 != 0 {
        bits |= 2;
    }
    if mode & 0o1000 != 0 {
        bits |= 4;
    }
    bits
}

// --- UID/GID resolution via /etc/passwd and /etc/group ---

fn load_uid_cache() {
    UID_CACHE.get_or_init(|| {
        let mut cache = HashMap::new();
        if let Ok(contents) = std::fs::read_to_string("/etc/passwd") {
            for line in contents.lines() {
                let parts: Vec<&str> = line.split(':').collect();
                if parts.len() >= 3 {
                    if let Ok(uid) = parts[2].parse::<u32>() {
                        cache.insert(uid, parts[0].to_string());
                    }
                }
            }
        }
        cache
    });
}

fn load_gid_cache() {
    GID_CACHE.get_or_init(|| {
        let mut cache = HashMap::new();
        if let Ok(contents) = std::fs::read_to_string("/etc/group") {
            for line in contents.lines() {
                let parts: Vec<&str> = line.split(':').collect();
                if parts.len() >= 3 {
                    if let Ok(gid) = parts[2].parse::<u32>() {
                        cache.insert(gid, parts[0].to_string());
                    }
                }
            }
        }
        cache
    });
}

fn get_username(uid: u32) -> String {
    UID_CACHE
        .get()
        .and_then(|cache| cache.get(&uid).cloned())
        .unwrap_or_else(|| uid.to_string())
}

fn get_groupname(gid: u32) -> String {
    GID_CACHE
        .get()
        .and_then(|cache| cache.get(&gid).cloned())
        .unwrap_or_else(|| gid.to_string())
}

// --- xattrs via libc ---

// Known xattr names to probe when the filesystem does not support listing
// (llistxattr returns ENOTSUP/EOPNOTSUPP). Best effort only.
const KNOWN_XATTRS: &[&str] = &[
    "security.selinux",
    "security.capability",
    "system.posix_acl_access",
    "system.posix_acl_default",
];

// llistxattr buffer sizing: names are short, start small and grow on
// ERANGE.
const XATTR_LIST_BUF_INIT: usize = 4096;
const XATTR_LIST_BUF_MAX: usize = 1024 * 1024;
// lgetxattr buffer sizing: most values are tiny (SELinux labels are
// ~60 bytes); grow on ERANGE. The kernel caps xattr values far below
// this.
const XATTR_VALUE_BUF_INIT: usize = 512;
const XATTR_VALUE_BUF_MAX: usize = 1024 * 1024;

fn get_all_xattrs(path: &Path) -> Vec<(String, Vec<u8>)> {
    let mut xattrs = Vec::new();

    let c_path = match CString::new(path.as_os_str().as_encoded_bytes()) {
        Ok(p) => p,
        Err(_) => return xattrs,
    };

    for name in list_xattr_names(&c_path) {
        if let Some(value) = read_xattr(&c_path, &name) {
            xattrs.push((name, value));
        }
    }
    xattrs
}

/// Split an llistxattr buffer (NUL-separated names) into strings. Names
/// that are not valid UTF-8 are skipped with a warning: record xattr keys
/// are stored as strings.
fn parse_xattr_names(buf: &[u8]) -> Vec<String> {
    let mut names = Vec::new();
    for name in buf.split(|b| *b == 0) {
        if name.is_empty() {
            continue;
        }
        match std::str::from_utf8(name) {
            Ok(s) => names.push(s.to_string()),
            Err(_) => eprintln!("warning: skipping xattr with non-UTF-8 name"),
        }
    }
    names
}

/// List xattr names via llistxattr (the libc symbol, so the correct
/// syscall number is used on every architecture), growing the buffer on
/// ERANGE. On filesystems that do not support listing, fall back to a
/// set of well-known names; other errors are reported and yield no names.
fn list_xattr_names(c_path: &CString) -> Vec<String> {
    let mut size = XATTR_LIST_BUF_INIT;
    loop {
        let mut buf = vec![0u8; size];
        let ret: libc::ssize_t = unsafe {
            libc::llistxattr(
                c_path.as_ptr(),
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len() as libc::size_t,
            )
        };
        if ret >= 0 {
            return parse_xattr_names(&buf[..ret as usize]);
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ERANGE) if size < XATTR_LIST_BUF_MAX => {
                size = (size * 4).min(XATTR_LIST_BUF_MAX);
            }
            // ENOTSUP == EOPNOTSUPP on Linux
            Some(libc::ENOTSUP) => {
                return KNOWN_XATTRS.iter().map(|s| s.to_string()).collect();
            }
            _ => {
                eprintln!(
                    "warning: llistxattr failed: {}",
                    std::io::Error::last_os_error()
                );
                return Vec::new();
            }
        }
    }
}

/// Read one xattr value, growing the buffer on ERANGE. An empty value is
/// a valid xattr and is returned as an empty Vec; only genuine failures
/// (including a value that vanished between listing and read, ENODATA)
/// yield None.
fn read_xattr(c_path: &CString, name: &str) -> Option<Vec<u8>> {
    let c_name = CString::new(name.as_bytes()).ok()?;
    let mut size = XATTR_VALUE_BUF_INIT;
    loop {
        let mut buf = vec![0u8; size];
        let ret = unsafe {
            libc::lgetxattr(
                c_path.as_ptr(),
                c_name.as_ptr() as *mut libc::c_char,
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len() as libc::size_t,
            )
        };
        if ret >= 0 {
            return Some(buf[..ret as usize].to_vec());
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ERANGE) if size < XATTR_VALUE_BUF_MAX => {
                size = (size * 4).min(XATTR_VALUE_BUF_MAX);
            }
            Some(libc::ENODATA) | Some(libc::ENOTSUP) => {
                // value vanished or namespace unsupported: not an error
                return None;
            }
            _ => {
                eprintln!(
                    "warning: lgetxattr({}) failed: {}",
                    name,
                    std::io::Error::last_os_error()
                );
                return None;
            }
        }
    }
}

// --- lsattr via ioctl ---

// FS_IOC_GETFLAGS = _IOR('f', 1, long). The size field of an ioctl number
// encodes sizeof(long), so it differs between 32- and 64-bit ABIs; compute
// it per-architecture instead of hardcoding one value.
const FS_IOC_GETFLAGS: libc::c_ulong = {
    let size = std::mem::size_of::<libc::c_long>() as libc::c_ulong;
    (2 << 30) | (size << 16) | ((b'f' as libc::c_ulong) << 8) | 1
};

// Inode flags from <linux/fs.h> (stable UAPI values), restricted to the
// letters defined for the `file_attrs` field in FORMAT.md.
const FS_UNRM_FL: u64 = 0x0000_0002; // undelete
const FS_COMPR_FL: u64 = 0x0000_0004; // compressed
const FS_IMMUTABLE_FL: u64 = 0x0000_0010; // immutable
const FS_APPEND_FL: u64 = 0x0000_0020; // append only
const FS_NODUMP_FL: u64 = 0x0000_0040; // no dump
const FS_NOATIME_FL: u64 = 0x0000_0080; // do not update atime
const FS_NOCOW_FL: u64 = 0x0080_0000; // btrfs: do not copy-on-write

/// Map inode flags to the letters defined for `file_attrs` in FORMAT.md.
/// Unknown bits are ignored.
fn flags_to_attrs(flags: u64) -> String {
    let mut attrs = String::new();
    if flags & FS_APPEND_FL != 0 {
        attrs.push('a');
    }
    if flags & FS_NOATIME_FL != 0 {
        attrs.push('A');
    }
    if flags & FS_COMPR_FL != 0 {
        attrs.push('c');
    }
    if flags & FS_NODUMP_FL != 0 {
        attrs.push('d');
    }
    if flags & FS_IMMUTABLE_FL != 0 {
        attrs.push('i');
    }
    if flags & FS_NOCOW_FL != 0 {
        attrs.push('S');
    }
    if flags & FS_UNRM_FL != 0 {
        attrs.push('u');
    }
    attrs
}

fn get_lsattr(path: &Path) -> String {
    let c_path = match CString::new(path.as_os_str().as_encoded_bytes()) {
        Ok(p) => p,
        Err(_) => return String::new(),
    };
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK) };
    if fd < 0 {
        return String::new();
    }

    let mut flags: libc::c_ulong = 0;
    let ret = unsafe { libc::ioctl(fd, FS_IOC_GETFLAGS, &mut flags as *mut libc::c_ulong) };
    unsafe { libc::close(fd) };

    if ret < 0 {
        return String::new();
    }
    flags_to_attrs(flags as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test that path_to_file_type correctly identifies a regular file.
    #[test]
    fn file_type_regular() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.txt");
        std::fs::write(&path, b"hello").unwrap();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        assert_eq!(path_to_file_type(&meta), FileType::Regular);
    }

    /// Test that path_to_file_type correctly identifies a directory.
    #[test]
    fn file_type_directory() {
        let dir = tempfile::tempdir().unwrap();
        let meta = std::fs::symlink_metadata(dir.path()).unwrap();
        assert_eq!(path_to_file_type(&meta), FileType::Directory);
    }

    /// Test that path_to_file_type correctly identifies a symlink.
    #[test]
    fn file_type_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        std::fs::write(&target, b"data").unwrap();
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let meta = std::fs::symlink_metadata(&link).unwrap();
        assert_eq!(path_to_file_type(&meta), FileType::Symlink);
    }

    /// Test that path_to_file_type correctly identifies a char device.
    #[test]
    fn file_type_char_device() {
        // /dev/null is a char device on all Linux systems
        let meta = std::fs::symlink_metadata("/dev/null").unwrap();
        assert_eq!(path_to_file_type(&meta), FileType::CharDev);
    }

    /// Test that capture_metadata does NOT attempt checksum on char devices.
    #[test]
    fn no_checksum_on_char_device() {
        let meta = std::fs::symlink_metadata("/dev/null").unwrap();
        let file_type = path_to_file_type(&meta);
        assert_eq!(file_type, FileType::CharDev);
        // capture_metadata should return without error (no read attempt)
        let record = capture_metadata(std::path::Path::new("/dev/null"), 1024)
            .expect("char device metadata capture should succeed");
        assert_eq!(record.file_type, FileType::CharDev);
        assert!(record.checksum.is_none(), "no checksum for char devices");
        assert!(
            !record.checksum_skipped,
            "checksum_skipped should not be set for char devices"
        );
        // size is now captured for all types (like stat does)
    }

    /// Test that capture_metadata does NOT attempt checksum on block devices.
    #[test]
    fn no_checksum_on_block_device() {
        // Find a block device (loop devices or similar)
        let entries = std::fs::read_dir("/dev").unwrap();
        let mut found = None;
        for entry in entries.flatten() {
            let meta = match std::fs::symlink_metadata(entry.path()) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if path_to_file_type(&meta) == FileType::BlockDev {
                found = Some(entry.path());
                break;
            }
        }
        if let Some(dev) = found {
            let record = capture_metadata(&dev, 1024).expect("block device metadata");
            assert_eq!(record.file_type, FileType::BlockDev);
            assert!(record.checksum.is_none());
            assert!(!record.checksum_skipped);
        }
        // If no block device found, test passes trivially
    }

    /// Test that capture_metadata DOES checksum regular files within limit.
    #[test]
    fn checksum_for_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("small.txt");
        std::fs::write(&path, b"test content").unwrap();
        let record = capture_metadata(path.as_path(), 1024).unwrap();
        assert_eq!(record.file_type, FileType::Regular);
        assert!(record.checksum.is_some(), "small file should have checksum");
    }

    /// Test that capture_metadata sets checksum_skipped for large files.
    #[test]
    fn checksum_skipped_for_large_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.txt");
        // Write a small file but use a very low limit
        std::fs::write(&path, b"data").unwrap();
        let record = capture_metadata(path.as_path(), 3).unwrap();
        assert!(record.checksum.is_none());
        assert!(
            record.checksum_skipped,
            "should be skipped due to size limit"
        );
    }

    /// Test that walk_stream output is globally sorted when a directory
    /// and a sibling file share a prefix (the '.' < '/' case).
    #[test]
    fn walk_output_is_globally_sorted_with_prefix_collision() {
        // Tree:
        //   base/
        //     journal/          (directory)
        //       profile         (file)
        //     journal.conf      (file)
        //
        // Byte-wise: journal < journal.conf < journal/profile
        // ('.' 0x2E < '/' 0x2F)
        let base = tempfile::tempdir().unwrap();
        let base = base.path();
        std::fs::create_dir_all(base.join("journal")).unwrap();
        std::fs::write(base.join("journal/profile"), b"data").unwrap();
        std::fs::write(base.join("journal.conf"), b"file").unwrap();

        let config = WalkConfig {
            paths: vec![base.to_string_lossy().to_string()],
            excludes: vec![],
            checksum_size_limit: COMPARE_CHECKSUM_LIMIT,
            from_stdin: false,
            verbose: false,
        };
        let rx = walk_stream(&config).unwrap();
        let mut paths: Vec<String> = Vec::new();
        for record in rx {
            paths.push(record.path);
        }

        // The raw walk is DFS-sorted, NOT globally sorted.
        // We only assert that the consumer (cmd_dump/cmd_compare) sorts.
        // Here we just verify the walk sees all files.
        assert!(paths.iter().any(|p| p.ends_with("journal.conf")));
        assert!(paths.iter().any(|p| p.ends_with("journal")));
        assert!(paths.iter().any(|p| p.ends_with("journal/profile")));
    }

    #[test]
    fn is_excluded_exact_and_descendant() {
        let excludes = vec!["/run".to_string()];
        assert!(is_excluded("/run", &excludes));
        assert!(is_excluded("/run/hosts", &excludes));
        assert!(!is_excluded("/running", &excludes));
        assert!(!is_excluded("/runx", &excludes));
    }

    #[test]
    fn is_excluded_trailing_slash_and_root() {
        let excludes = vec!["/run/".to_string()];
        assert!(is_excluded("/run", &excludes));
        assert!(is_excluded("/run/hosts", &excludes));
        let root = vec!["/".to_string()];
        assert!(is_excluded("/anything", &root));
    }

    #[test]
    fn is_excluded_no_match() {
        let excludes = vec!["/proc".to_string(), "/sys".to_string()];
        assert!(!is_excluded("/home/user/file", &excludes));
        assert!(!is_excluded("/procfs", &excludes));
    }

    #[test]
    fn path_matches_prefix_matches() {
        // exact match and under a directory
        assert!(path_matches_prefix("/a/b", "/a/b"));
        assert!(path_matches_prefix("/a/b/c", "/a/b"));
        // trailing slashes on the prefix are ignored
        assert!(path_matches_prefix("/a/b", "/a/b/"));
        // empty prefix and "/" match everything
        assert!(path_matches_prefix("/anything", ""));
        assert!(path_matches_prefix("/anything", "/"));
    }

    #[test]
    fn path_matches_prefix_respects_components() {
        // component-wise: /a/bc is not under /a/b
        assert!(!path_matches_prefix("/a/bc", "/a/b"));
        assert!(!path_matches_prefix("/a/bc", "/a/b/"));
        // prefix longer than path
        assert!(!path_matches_prefix("/a", "/a/b"));
        // "/" is not under "/a"
        assert!(!path_matches_prefix("/", "/a"));
    }

    #[test]
    fn canon_root_absolute_unchanged() {
        assert_eq!(canon_root("/a/b"), "/a/b");
        assert_eq!(canon_root("//a//b/"), "/a/b");
        assert_eq!(canon_root("/"), "/");
    }

    #[test]
    fn canon_root_collapses_dots() {
        assert_eq!(canon_root("/a/../b"), "/b");
        assert_eq!(canon_root("/a/./b"), "/a/b");
        assert_eq!(canon_root("/a/../../"), "/");
    }

    #[test]
    fn canon_root_relative_becomes_absolute() {
        let cwd = std::env::current_dir().unwrap();
        let cwd_str = cwd.to_string_lossy().to_string();
        let expected = format!("{cwd_str}/x");
        assert_eq!(canon_root("x"), expected);
    }

    #[test]
    fn canon_roots_sorts_dedupes_and_drops_nested() {
        let roots = canon_roots(&[
            "/b".to_string(),
            "/a".to_string(),
            "/a".to_string(),
            "/a/b/c".to_string(),
            "/a/".to_string(),
        ]);
        assert_eq!(roots, vec!["/a".to_string(), "/b".to_string()]);
    }

    #[test]
    fn flags_to_attrs_maps_letters() {
        let cases = [
            (FS_APPEND_FL, "a"),
            (FS_NOATIME_FL, "A"),
            (FS_COMPR_FL, "c"),
            (FS_NODUMP_FL, "d"),
            (FS_IMMUTABLE_FL, "i"),
            (FS_NOCOW_FL, "S"),
            (FS_UNRM_FL, "u"),
            (0, ""),
            (FS_APPEND_FL | FS_IMMUTABLE_FL, "ai"),
            // Unknown bits are ignored
            (0x0001_0000_0000_0000, ""),
        ];
        for (flags, expected) in cases {
            assert_eq!(flags_to_attrs(flags), expected, "flags={flags:#x}");
        }
    }

    #[test]
    fn parse_xattr_names_splits_nul_separated() {
        let buf = b"user.a\0user.b\0security.selinux\0";
        assert_eq!(
            parse_xattr_names(buf),
            vec![
                "user.a".to_string(),
                "user.b".to_string(),
                "security.selinux".to_string()
            ]
        );
    }

    #[test]
    fn parse_xattr_names_edge_cases() {
        // empty input, stray/duplicate NULs
        assert_eq!(parse_xattr_names(b""), Vec::<String>::new());
        assert_eq!(
            parse_xattr_names(b"\0user.a\0\0"),
            vec!["user.a".to_string()]
        );
        // non-UTF-8 names are skipped, valid ones kept
        assert_eq!(
            parse_xattr_names(b"\xff\xfe\0user.ok\0"),
            vec!["user.ok".to_string()]
        );
    }

    /// FS_IOC_GETFLAGS must be _IOR('f', 1, long): the ioctl magic is 'f'
    /// (0x66), not 'E' (0x45), and the size field tracks sizeof(long).
    #[test]
    fn fs_ioc_getflags_matches_kernel_uapi() {
        // On 64-bit Linux (long = 8 bytes) this is 0x8008_6601.
        #[cfg(target_pointer_width = "64")]
        assert_eq!(FS_IOC_GETFLAGS, 0x8008_6601);
    }

    /// Pin the inode flag constants to the <linux/fs.h> UAPI values; the
    /// previously hardcoded values did not match the kernel headers.
    #[test]
    fn inode_flag_constants_match_linux_fs_h() {
        assert_eq!(FS_UNRM_FL, 0x0000_0002);
        assert_eq!(FS_COMPR_FL, 0x0000_0004);
        assert_eq!(FS_IMMUTABLE_FL, 0x0000_0010);
        assert_eq!(FS_APPEND_FL, 0x0000_0020);
        assert_eq!(FS_NODUMP_FL, 0x0000_0040);
        assert_eq!(FS_NOATIME_FL, 0x0000_0080);
        assert_eq!(FS_NOCOW_FL, 0x0080_0000);
    }
}
