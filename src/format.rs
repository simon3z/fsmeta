//! Binary snapshot format: read and write.
//!
//! v1: version + records (streamed) + trailer (file count for verification).
//!
//! The format is designed for streaming: the writer does NOT need to know
//! the file count upfront. The trailer at the end provides post-hoc
//! verification that all records were written.

use anyhow::{anyhow, bail, Context, Result};
use std::io::{BufReader, Read, Write};

use crate::record::{FileRecord, FileType};

const TAG_END: u16 = 0xFFFF;
const TAG_PATH: u16 = 0x0001;
const TAG_TYPE: u16 = 0x0002;
const TAG_MODE: u16 = 0x0003;
const TAG_USER: u16 = 0x0004;
const TAG_GROUP: u16 = 0x0005;
const TAG_PERMS: u16 = 0x0006;
const TAG_HARDLINKS: u16 = 0x0007;
const TAG_SIZE: u16 = 0x0008;
const TAG_MTIME: u16 = 0x0009;
const TAG_CHECKSUM: u16 = 0x000A;
// 0x000B reserved (magic_type, not yet captured)
const TAG_SYMLINK: u16 = 0x000C;
const TAG_DEV_MAJOR: u16 = 0x000D;
const TAG_DEV_MINOR: u16 = 0x000E;
const TAG_XATTR: u16 = 0x000F;
const TAG_FILE_ATTRS: u16 = 0x0010;
const TAG_CHECKSUM_SKIPPED: u16 = 0x0011;

// Trailer magic: distinguishes the trailer from a record tag.
// Records start with tag 0x0001..0x0011 or 0xFFFF (end-of-record).
// The trailer uses 0xFE00 to be unambiguous.
const TRAILER_MAGIC: u16 = 0xFE00;

const VERSION: u16 = 1;

/// Refuse implausible field lengths: legitimate values are small (paths
/// are bounded by PATH_MAX, xattr values by the kernel's limit), so a
/// larger length indicates corruption or a hostile file, and allocating
/// it would hand the reader a multi-gigabyte vector.
const MAX_FIELD_LEN: u32 = 64 * 1024 * 1024;

/// Write the snapshot header (just the version).
pub fn write_header<W: Write>(w: &mut W) -> Result<()> {
    w.write_all(&VERSION.to_le_bytes())
        .context("write version")?;
    Ok(())
}

/// Write the trailer (file count for verification).
pub fn write_trailer<W: Write>(file_count: u64, w: &mut W) -> Result<()> {
    w.write_all(&TRAILER_MAGIC.to_le_bytes())
        .context("write trailer magic")?;
    w.write_all(&file_count.to_le_bytes())
        .context("write trailer count")?;
    Ok(())
}

/// Write a single record.
pub fn write_record<W: Write>(r: &FileRecord, w: &mut W) -> Result<()> {
    write_record_fixed(r, w)?;
    write_record_optionals(r, w)?;
    write_record_xattrs(r, w)?;
    write_field(TAG_FILE_ATTRS, r.file_attrs.as_bytes(), w)?;

    // End-of-record sentinel
    w.write_all(&TAG_END.to_le_bytes())
        .context("write end-of-record")?;

    Ok(())
}

fn write_record_fixed<W: Write>(r: &FileRecord, w: &mut W) -> Result<()> {
    write_field(TAG_PATH, r.path.as_bytes(), w)?;
    write_field(TAG_TYPE, &[r.file_type.to_u8()], w)?;
    write_field(TAG_MODE, &r.mode.to_le_bytes(), w)?;
    write_field(TAG_USER, r.user.as_bytes(), w)?;
    write_field(TAG_GROUP, r.group.as_bytes(), w)?;
    write_field(TAG_PERMS, &[r.perms], w)?;
    write_field(TAG_HARDLINKS, &r.hardlinks.to_le_bytes(), w)?;
    Ok(())
}

fn write_record_optionals<W: Write>(r: &FileRecord, w: &mut W) -> Result<()> {
    if let Some(size) = r.size {
        write_field(TAG_SIZE, &size.to_le_bytes(), w)?;
    }
    if let Some(mtime) = r.mtime {
        write_field(TAG_MTIME, &mtime.to_le_bytes(), w)?;
    }
    if let Some(checksum) = &r.checksum {
        write_field(TAG_CHECKSUM, checksum, w)?;
    }
    if r.checksum_skipped {
        write_field(TAG_CHECKSUM_SKIPPED, b"", w)?;
    }
    if let Some(target) = &r.symlink_target {
        write_field(TAG_SYMLINK, target.as_bytes(), w)?;
    }
    if let Some(major) = r.dev_major {
        write_field(TAG_DEV_MAJOR, &major.to_le_bytes(), w)?;
    }
    if let Some(minor) = r.dev_minor {
        write_field(TAG_DEV_MINOR, &minor.to_le_bytes(), w)?;
    }
    Ok(())
}

fn write_record_xattrs<W: Write>(r: &FileRecord, w: &mut W) -> Result<()> {
    for (key, value) in &r.xattrs {
        let mut buf = Vec::new();
        buf.extend_from_slice(&(key.len() as u16).to_le_bytes());
        buf.extend_from_slice(key.as_bytes());
        buf.extend_from_slice(value);
        write_field(TAG_XATTR, &buf, w)?;
    }
    Ok(())
}

fn write_field<W: Write>(tag: u16, value: &[u8], w: &mut W) -> Result<()> {
    w.write_all(&tag.to_le_bytes()).context("write tag")?;
    w.write_all(&(value.len() as u32).to_le_bytes())
        .context("write length")?;
    w.write_all(value).context("write value")?;
    Ok(())
}

/// One unit read from the snapshot stream: a record or the trailer.
enum ReadItem {
    Record(Box<FileRecord>),
    Trailer(u64),
}

/// Read one item from the stream. Returns None at EOF.
fn read_record<R: Read>(r: &mut R) -> Result<Option<ReadItem>> {
    let mut tag_buf = [0u8; 2];
    match r.read_exact(&mut tag_buf) {
        Ok(()) => {}
        Err(_) => return Ok(None), // EOF
    }
    let tag = u16::from_le_bytes(tag_buf);

    if tag == TAG_END {
        return Ok(None);
    }
    if tag == TRAILER_MAGIC {
        let mut count_buf = [0u8; 8];
        r.read_exact(&mut count_buf).context("read trailer count")?;
        let file_count = u64::from_le_bytes(count_buf);
        return Ok(Some(ReadItem::Trailer(file_count)));
    }

    let mut record = FileRecord::default();

    // First field (tag already read)
    let (_, value) = read_value(r)?;
    parse_field(&mut record, tag, &value)?;

    // Subsequent fields
    loop {
        let mut t = [0u8; 2];
        r.read_exact(&mut t).context("read tag")?;
        let tag = u16::from_le_bytes(t);
        if tag == TAG_END {
            break;
        }
        if tag == TRAILER_MAGIC {
            // Trailer encountered mid-record — malformed
            bail!("trailer magic found inside record");
        }
        let (_, value) = read_value(r)?;
        parse_field(&mut record, tag, &value)?;
    }

    Ok(Some(ReadItem::Record(Box::new(record))))
}

/// Read a u32 length prefix and the value bytes that follow it.
fn read_value<R: Read>(r: &mut R) -> Result<(u32, Vec<u8>)> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf).context("read length")?;
    let len = u32::from_le_bytes(len_buf);
    if len > MAX_FIELD_LEN {
        bail!(
            "field length {} exceeds the {}-byte limit (corrupt snapshot?)",
            len,
            MAX_FIELD_LEN
        );
    }
    let mut value = vec![0u8; len as usize];
    r.read_exact(&mut value).context("read value")?;
    Ok((len, value))
}

/// Read a fixed-width little-endian integer field, rejecting values of
/// the wrong width instead of panicking.
fn le_bytes<const N: usize>(value: &[u8], field: &str) -> Result<[u8; N]> {
    value
        .try_into()
        .map_err(|_| anyhow!("{} field has {} bytes, expected {}", field, value.len(), N))
}

fn le_u32(value: &[u8], field: &str) -> Result<u32> {
    Ok(u32::from_le_bytes(le_bytes(value, field)?))
}

fn le_u64(value: &[u8], field: &str) -> Result<u64> {
    Ok(u64::from_le_bytes(le_bytes(value, field)?))
}

fn le_i64(value: &[u8], field: &str) -> Result<i64> {
    Ok(i64::from_le_bytes(le_bytes(value, field)?))
}

/// Read a single-byte field (file type, perms), rejecting empty values.
fn byte_field(value: &[u8], field: &str) -> Result<u8> {
    value
        .first()
        .copied()
        .ok_or_else(|| anyhow!("{} field is empty", field))
}

fn parse_field(r: &mut FileRecord, tag: u16, value: &[u8]) -> Result<()> {
    match tag {
        TAG_PATH => r.path = parse_string(value, "path")?,
        TAG_TYPE => r.file_type = FileType::from(byte_field(value, "type")?),
        TAG_MODE => r.mode = le_u32(value, "mode")?,
        TAG_USER => r.user = parse_string(value, "user")?,
        TAG_GROUP => r.group = parse_string(value, "group")?,
        TAG_PERMS => r.perms = byte_field(value, "perms")?,
        TAG_HARDLINKS => r.hardlinks = le_u32(value, "hardlinks")?,
        TAG_SIZE => r.size = Some(le_u64(value, "size")?),
        TAG_MTIME => r.mtime = Some(le_i64(value, "mtime")?),
        TAG_CHECKSUM => r.checksum = Some(value.to_vec()),
        TAG_SYMLINK => r.symlink_target = Some(parse_string(value, "symlink_target")?),
        TAG_DEV_MAJOR => r.dev_major = Some(le_u32(value, "dev_major")?),
        TAG_DEV_MINOR => r.dev_minor = Some(le_u32(value, "dev_minor")?),
        TAG_XATTR => parse_xattr(r, value)?,
        TAG_FILE_ATTRS => r.file_attrs = parse_string(value, "file_attrs")?,
        TAG_CHECKSUM_SKIPPED => r.checksum_skipped = true,
        _ => {
            // Unknown tag: skip (forward compatibility)
        }
    }
    Ok(())
}

fn parse_string(value: &[u8], field: &str) -> Result<String> {
    String::from_utf8(value.to_vec()).with_context(|| format!("{field} is not valid UTF-8"))
}

fn parse_xattr(r: &mut FileRecord, value: &[u8]) -> Result<()> {
    if value.len() < 2 {
        bail!("xattr value too short");
    }
    let key_len = u16::from_le_bytes([value[0], value[1]]) as usize;
    if value.len() < 2 + key_len {
        bail!("xattr key extends beyond value");
    }
    let key = parse_string(&value[2..2 + key_len], "xattr key")?;
    let val = value[2 + key_len..].to_vec();
    r.xattrs.push((key, val));
    Ok(())
}

/// Returns true if path `b` comes after path `a` in DFS (pre-order, sorted
/// siblings) walk order. Uses component-by-component comparison: at the
/// first differing level, the smaller component wins. A shorter path
/// (directory/ancestor) comes before a longer path that extends it.
///
/// Allocation-free: this runs once per consecutive record pair while
/// reading a snapshot, so it must not churn the allocator.
pub(crate) fn dfs_after(a: &str, b: &str) -> bool {
    let mut ai = a.split('/').filter(|s| !s.is_empty());
    let mut bi = b.split('/').filter(|s| !s.is_empty());
    loop {
        match (ai.next(), bi.next()) {
            (Some(ap), Some(bp)) => {
                if ap != bp {
                    // a's component is smaller → a comes first → b is after a
                    return ap < bp;
                }
            }
            // All common prefixes match: the shorter path (ancestor)
            // comes first in DFS
            (None, None) => return false,    // identical paths
            (None, Some(_)) => return true,  // a is an ancestor of b
            (Some(_), None) => return false, // b is an ancestor of a
        }
    }
}

/// Open a snapshot by path (or "-" for stdin) as a streaming reader.
pub fn open_snapshot(path: &str) -> Result<SnapshotReader<Box<dyn Read>>> {
    SnapshotReader::new(open_snapshot_reader(path)?)
}

fn open_snapshot_reader(path: &str) -> Result<Box<dyn Read>> {
    if path == "-" {
        Ok(Box::new(std::io::stdin()))
    } else {
        Ok(Box::new(std::fs::File::open(path)?))
    }
}

/// A streaming reader over a snapshot: records are yielded one at a time
/// in DFS order, so a snapshot of any size can be processed without ever
/// being held in memory.
///
/// The version header is validated on construction. DFS order is
/// validated as records are yielded. When the record stream ends, the
/// trailer is validated: a missing trailer is an error (the snapshot was
/// truncated), and a record-count mismatch is a warning.
pub struct SnapshotReader<R: Read> {
    reader: BufReader<R>,
    prev_path: Option<String>,
    count: u64,
    done: bool,
}

impl<R: Read> SnapshotReader<R> {
    /// Wrap a reader positioned at the start of a snapshot (version
    /// header first).
    pub fn new(reader: R) -> Result<Self> {
        let mut this = Self {
            reader: BufReader::new(reader),
            prev_path: None,
            count: 0,
            done: false,
        };
        this.check_version()?;
        Ok(this)
    }

    /// The next record in DFS order, or `None` once the record stream has
    /// ended. Reaching the end validates the trailer.
    pub fn next_record(&mut self) -> Result<Option<FileRecord>> {
        if self.done {
            return Ok(None);
        }
        match read_record(&mut self.reader)? {
            Some(ReadItem::Record(record)) => {
                let record: FileRecord = *record;
                self.check_order(&record)?;
                self.prev_path = Some(record.path.clone());
                self.count += 1;
                Ok(Some(record))
            }
            Some(ReadItem::Trailer(file_count)) => {
                self.done = true;
                self.check_trailer(file_count);
                Ok(None)
            }
            // EOF without a trailer: the snapshot was cut short.
            None => {
                self.done = true;
                bail!(
                    "snapshot is truncated: read {} record(s), no trailer found",
                    self.count
                );
            }
        }
    }

    /// Validate that `record` continues the DFS walk order.
    fn check_order(&self, record: &FileRecord) -> Result<()> {
        if let Some(prev) = &self.prev_path {
            if !dfs_after(prev, &record.path) {
                bail!(
                    "snapshot records are not in DFS order at \"{}\" (previous: \"{}\")",
                    record.path,
                    prev
                );
            }
        }
        Ok(())
    }

    /// Warn (but do not fail) when the trailer's record count disagrees
    /// with the number of records actually read.
    fn check_trailer(&self, file_count: u64) {
        if file_count != self.count {
            eprintln!(
                "warning: snapshot has {} records but trailer says {} (duplicates or corruption?)",
                self.count, file_count
            );
        }
    }

    fn check_version(&mut self) -> Result<()> {
        let mut version_buf = [0u8; 2];
        self.reader
            .read_exact(&mut version_buf)
            .context("read version")?;
        let version = u16::from_le_bytes(version_buf);
        if version < 1 {
            bail!(
                "unsupported snapshot version {} (pre-v1 snapshots are not readable)",
                version
            );
        }
        if version > VERSION {
            bail!("unsupported snapshot version {}", version);
        }
        Ok(())
    }
}

/// Read a full snapshot from a file path (or "-" for stdin) into memory.
///
/// Prefer [`open_snapshot`] for anything large: this holds every record
/// at once.
pub fn read_snapshot(path: &str) -> Result<Vec<FileRecord>> {
    let mut reader = open_snapshot(path)?;
    let mut records = Vec::new();
    while let Some(record) = reader.next_record()? {
        records.push(record);
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::FileRecord;
    use std::io::Cursor;

    fn roundtrip(records: Vec<FileRecord>) -> Vec<FileRecord> {
        let mut buf = Vec::new();
        write_header(&mut buf).unwrap();
        for r in &records {
            write_record(r, &mut buf).unwrap();
        }
        write_trailer(records.len() as u64, &mut buf).unwrap();

        // Read back
        let mut cursor = Cursor::new(buf);
        let mut version_buf = [0u8; 2];
        cursor.read_exact(&mut version_buf).unwrap();
        assert_eq!(u16::from_le_bytes(version_buf), VERSION);

        let mut out = Vec::new();
        while let Some(ReadItem::Record(record)) = read_record(&mut cursor).unwrap() {
            let record: FileRecord = *record;
            out.push(record);
        }
        out
    }

    #[test]
    fn roundtrip_regular_file() {
        let record = FileRecord {
            path: "/etc/hostname".into(),
            file_type: FileType::Regular,
            mode: 0o644,
            user: "root".into(),
            group: "root".into(),
            hardlinks: 1,
            size: Some(1234),
            mtime: Some(1700000000),
            checksum: Some(vec![0xde, 0xad, 0xbe, 0xef]),
            ..Default::default()
        };
        let out = roundtrip(vec![record.clone()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0], record);
    }

    #[test]
    fn roundtrip_symlink() {
        let record = FileRecord {
            path: "/usr/bin/sh".into(),
            file_type: FileType::Symlink,
            symlink_target: Some("/bin/bash".into()),
            ..Default::default()
        };
        let out = roundtrip(vec![record.clone()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].file_type, FileType::Symlink);
        assert_eq!(out[0].symlink_target, Some("/bin/bash".into()));
    }

    #[test]
    fn roundtrip_device() {
        let record = FileRecord {
            path: "/dev/null".into(),
            file_type: FileType::CharDev,
            dev_major: Some(1),
            dev_minor: Some(3),
            ..Default::default()
        };
        let out = roundtrip(vec![record.clone()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].file_type, FileType::CharDev);
        assert_eq!(out[0].dev_major, Some(1));
        assert_eq!(out[0].dev_minor, Some(3));
    }

    #[test]
    fn roundtrip_with_xattrs() {
        let record = FileRecord {
            path: "/etc/special".into(),
            xattrs: vec![
                ("security.selinux".into(), b"unconfined_u".to_vec()),
                ("user.comment".into(), b"hello".to_vec()),
            ],
            ..Default::default()
        };
        let out = roundtrip(vec![record.clone()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].xattrs.len(), 2);
        assert_eq!(out[0].xattrs[0].0, "security.selinux");
        assert_eq!(out[0].xattrs[1].0, "user.comment");
    }

    #[test]
    fn roundtrip_with_file_attrs() {
        let record = FileRecord {
            path: "/etc/selinux/config".into(),
            file_attrs: "i".into(),
            ..Default::default()
        };
        let out = roundtrip(vec![record.clone()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].file_attrs, "i");
    }

    #[test]
    fn roundtrip_checksum_skipped() {
        let record = FileRecord {
            path: "/big".into(),
            checksum_skipped: true,
            size: Some(999999),
            ..Default::default()
        };
        let out = roundtrip(vec![record.clone()]);
        assert_eq!(out.len(), 1);
        assert!(out[0].checksum_skipped);
        assert!(out[0].checksum.is_none());
    }

    #[test]
    fn roundtrip_multiple_records() {
        let records = vec![
            FileRecord {
                path: "/a".into(),
                ..Default::default()
            },
            FileRecord {
                path: "/b".into(),
                mode: 0o755,
                ..Default::default()
            },
            FileRecord {
                path: "/c".into(),
                file_type: FileType::Directory,
                ..Default::default()
            },
        ];
        let out = roundtrip(records);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].path, "/a");
        assert_eq!(out[1].mode, 0o755);
        assert_eq!(out[2].file_type, FileType::Directory);
    }

    #[test]
    fn roundtrip_empty_snapshot() {
        let out = roundtrip(vec![]);
        assert!(out.is_empty());
    }

    #[test]
    fn roundtrip_directory_type() {
        let record = FileRecord {
            path: "/etc".into(),
            file_type: FileType::Directory,
            mode: 0o755,
            ..Default::default()
        };
        let out = roundtrip(vec![record.clone()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].file_type, FileType::Directory);
    }

    #[test]
    fn read_snapshot_rejects_out_of_dfs_order() {
        // Write records in invalid DFS order: child before parent
        // Valid DFS: /etc, /etc/journal, /etc/journal.conf
        // Invalid:   /etc/journal.conf, /etc/journal  (file before its sibling dir)
        let mut buf = Vec::new();
        write_header(&mut buf).unwrap();
        write_record(
            &FileRecord {
                path: "/etc/journal.conf".into(),
                ..Default::default()
            },
            &mut buf,
        )
        .unwrap();
        write_record(
            &FileRecord {
                path: "/etc/journal".into(),
                file_type: FileType::Directory,
                ..Default::default()
            },
            &mut buf,
        )
        .unwrap();
        write_trailer(2, &mut buf).unwrap();

        // Write to a temp file and try to read
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.fs");
        std::fs::write(&path, &buf).unwrap();

        let result = read_snapshot(path.to_str().unwrap());
        assert!(result.is_err());
        let err = format!("{}", result.err().unwrap());
        assert!(
            err.contains("not in DFS order"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn read_snapshot_rejects_duplicate_paths() {
        // Same path twice is not strictly increasing DFS order
        let mut buf = Vec::new();
        write_header(&mut buf).unwrap();
        write_record(
            &FileRecord {
                path: "/a".into(),
                ..Default::default()
            },
            &mut buf,
        )
        .unwrap();
        write_record(
            &FileRecord {
                path: "/a".into(),
                ..Default::default()
            },
            &mut buf,
        )
        .unwrap();
        write_trailer(2, &mut buf).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dup.fs");
        std::fs::write(&path, &buf).unwrap();

        let result = read_snapshot(path.to_str().unwrap());
        assert!(result.is_err());
    }

    /// Write `buf` to a temp file and read it back as a snapshot.
    fn read_snapshot_bytes(buf: &[u8]) -> Result<Vec<FileRecord>> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snap.fs");
        std::fs::write(&path, buf).unwrap();
        read_snapshot(path.to_str().unwrap())
    }

    /// Craft a snapshot with the given (tag, value) fields in one record.
    fn craft_snapshot(fields: &[(u16, &[u8])], trailer_count: u64) -> Vec<u8> {
        let mut buf = Vec::new();
        write_header(&mut buf).unwrap();
        for (tag, value) in fields {
            write_field(*tag, value, &mut buf).unwrap();
        }
        buf.extend_from_slice(&TAG_END.to_le_bytes());
        write_trailer(trailer_count, &mut buf).unwrap();
        buf
    }

    #[test]
    fn read_snapshot_accepts_empty_snapshot() {
        let mut buf = Vec::new();
        write_header(&mut buf).unwrap();
        write_trailer(0, &mut buf).unwrap();
        let records = read_snapshot_bytes(&buf).unwrap();
        assert!(records.is_empty());
    }

    #[test]
    fn read_snapshot_rejects_truncated_snapshot() {
        // Header + one record, but no trailer: the dump was interrupted.
        let mut buf = Vec::new();
        write_header(&mut buf).unwrap();
        write_record(
            &FileRecord {
                path: "/a".into(),
                ..Default::default()
            },
            &mut buf,
        )
        .unwrap();

        let err = format!("{}", read_snapshot_bytes(&buf).err().unwrap());
        assert!(err.contains("truncated"), "unexpected error: {}", err);
    }

    #[test]
    fn read_snapshot_rejects_empty_file() {
        let err = format!("{}", read_snapshot_bytes(b"").err().unwrap());
        assert!(err.contains("version"), "unexpected error: {}", err);
    }

    #[test]
    fn read_snapshot_rejects_wrong_field_width() {
        // mode is a 4-byte field; a 2-byte value must be rejected, not panic
        let buf = craft_snapshot(&[(TAG_MODE, &[0x24, 0x00])], 1);
        let err = format!("{}", read_snapshot_bytes(&buf).err().unwrap());
        assert!(err.contains("mode"), "unexpected error: {}", err);
        assert!(err.contains("expected 4"), "unexpected error: {}", err);
    }

    #[test]
    fn read_snapshot_rejects_empty_single_byte_field() {
        // type is a 1-byte field; an empty value must be rejected
        let buf = craft_snapshot(&[(TAG_TYPE, b"")], 1);
        let err = format!("{}", read_snapshot_bytes(&buf).err().unwrap());
        assert!(err.contains("type"), "unexpected error: {}", err);
    }

    #[test]
    fn read_snapshot_rejects_oversized_field_length() {
        // A 4 GiB length must be refused before any allocation is attempted
        let mut buf = Vec::new();
        write_header(&mut buf).unwrap();
        buf.extend_from_slice(&TAG_PATH.to_le_bytes());
        buf.extend_from_slice(&u32::MAX.to_le_bytes());
        // no value bytes follow

        let err = format!("{}", read_snapshot_bytes(&buf).err().unwrap());
        assert!(err.contains("field length"), "unexpected error: {}", err);
    }

    #[test]
    fn read_snapshot_rejects_version_zero() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&0u16.to_le_bytes());
        write_trailer(0, &mut buf).unwrap();

        let err = format!("{}", read_snapshot_bytes(&buf).err().unwrap());
        assert!(err.contains("version"), "unexpected error: {}", err);
    }

    #[test]
    fn dfs_after_basic() {
        // Ancestor comes before descendant
        assert!(dfs_after("/etc", "/etc/journal"));
        assert!(dfs_after("/etc/journal", "/etc/journal/profile"));
        // Sibling: smaller component first
        assert!(dfs_after("/etc/a", "/etc/b"));
        // Dir subtree before sibling file (DFS: dir contents, then file)
        assert!(dfs_after("/etc/journal", "/etc/journal.conf"));
        assert!(dfs_after("/etc/journal/profile", "/etc/journal.conf"));
        // Reverse: not after
        assert!(!dfs_after("/etc/journal.conf", "/etc/journal"));
        assert!(!dfs_after("/etc/journal", "/etc"));
        // Equal: not after (strict)
        assert!(!dfs_after("/a", "/a"));
    }

    fn rec(path: &str) -> FileRecord {
        FileRecord {
            path: path.into(),
            ..Default::default()
        }
    }

    fn snapshot_bytes(records: &[FileRecord], trailer_count: Option<u64>) -> Vec<u8> {
        let mut buf = Vec::new();
        write_header(&mut buf).unwrap();
        for r in records {
            write_record(r, &mut buf).unwrap();
        }
        if let Some(count) = trailer_count {
            write_trailer(count, &mut buf).unwrap();
        }
        buf
    }

    fn drain<R: Read>(mut reader: SnapshotReader<R>) -> Result<Vec<FileRecord>> {
        let mut out = Vec::new();
        while let Some(record) = reader.next_record()? {
            out.push(record);
        }
        Ok(out)
    }

    #[test]
    fn streaming_reader_yields_records_in_order() {
        let bytes = snapshot_bytes(&[rec("/a"), rec("/a/b"), rec("/b")], Some(3));
        let out = drain(SnapshotReader::new(Cursor::new(bytes)).unwrap()).unwrap();
        let paths: Vec<&str> = out.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths, vec!["/a", "/a/b", "/b"]);
    }

    #[test]
    fn streaming_reader_rejects_missing_trailer() {
        let bytes = snapshot_bytes(&[rec("/a")], None);
        let err = drain(SnapshotReader::new(Cursor::new(bytes)).unwrap()).unwrap_err();
        assert!(err.to_string().contains("truncated"), "got: {err}");
    }

    #[test]
    fn streaming_reader_rejects_out_of_order_records() {
        let bytes = snapshot_bytes(&[rec("/b"), rec("/a")], Some(2));
        let err = drain(SnapshotReader::new(Cursor::new(bytes)).unwrap()).unwrap_err();
        assert!(err.to_string().contains("DFS order"), "got: {err}");
    }

    #[test]
    fn streaming_reader_rejects_pre_v1_version() {
        let mut bytes = snapshot_bytes(&[rec("/a")], Some(1));
        bytes[0] = 0; // version 0 (pre-v1)
        bytes[1] = 0;
        let err = match SnapshotReader::new(Cursor::new(bytes)) {
            Ok(_) => panic!("expected version rejection"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("unsupported snapshot version 0"),
            "got: {err}"
        );
    }

    #[test]
    fn streaming_reader_trailer_mismatch_is_warning_only() {
        // Trailer claims 5 records but only 1 was written: the record is
        // still yielded and the mismatch is reported as a warning only.
        let bytes = snapshot_bytes(&[rec("/a")], Some(5));
        let out = drain(SnapshotReader::new(Cursor::new(bytes)).unwrap()).unwrap();
        assert_eq!(out.len(), 1);
    }
}
