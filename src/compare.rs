//! Compare and diff logic.

use anyhow::Result;
use std::collections::HashMap;

use crate::record::{FileRecord, FileType};

/// A lazily-consumed stream of records in DFS walk order (pre-order,
/// sorted siblings). Each `next_record` call yields at most one
/// record, so a merge over two sources never needs either side to fit
/// in memory.
pub trait RecordSource {
    /// The next record, or `None` when the stream is exhausted.
    fn next_record(&mut self) -> Result<Option<FileRecord>>;
}

impl<R: std::io::Read> RecordSource for crate::format::SnapshotReader<R> {
    fn next_record(&mut self) -> Result<Option<FileRecord>> {
        crate::format::SnapshotReader::next_record(self)
    }
}

/// A record source that drops records failing `keep`, preserving the
/// relative (DFS) order of the rest.
pub struct FilteredSource<S> {
    source: S,
    keep: Box<dyn Fn(&FileRecord) -> bool>,
}

impl<S: RecordSource> FilteredSource<S> {
    pub fn new<F>(source: S, keep: F) -> Self
    where
        F: Fn(&FileRecord) -> bool + 'static,
    {
        Self {
            source,
            keep: Box::new(keep),
        }
    }
}

impl<S: RecordSource> RecordSource for FilteredSource<S> {
    fn next_record(&mut self) -> Result<Option<FileRecord>> {
        loop {
            match self.source.next_record()? {
                Some(record) if (self.keep)(&record) => return Ok(Some(record)),
                Some(_) => continue,
                None => return Ok(None),
            }
        }
    }
}

/// A record source backed by the dump walk's output channel. A closed
/// channel (walk finished, or the receiver dropped) ends the stream.
pub struct ChannelSource {
    rx: std::sync::mpsc::Receiver<FileRecord>,
}

impl ChannelSource {
    pub fn new(rx: std::sync::mpsc::Receiver<FileRecord>) -> Self {
        Self { rx }
    }
}

impl RecordSource for ChannelSource {
    fn next_record(&mut self) -> Result<Option<FileRecord>> {
        Ok(self.rx.recv().ok())
    }
}

/// Merge two DFS-ordered record streams, emitting diff lines through
/// `emit` as they are produced.
///
/// Both sides are consumed lazily — at most one record from each side is
/// held at a time — so neither needs to fit in memory. Baseline records
/// the current side never reaches are missing (`-`), current records
/// with no baseline counterpart are leftover (`!`), and matched records
/// report their differences (or nothing when unchanged).
pub fn merge_streams<B, C>(
    mut baseline: B,
    mut current: C,
    verbose: bool,
    emit: &mut impl FnMut(String),
) -> Result<()>
where
    B: RecordSource,
    C: RecordSource,
{
    let mut base = baseline.next_record()?;
    let mut curr = current.next_record()?;
    loop {
        // Move the held records out so each arm can decide whether to
        // consume, put back, or advance a side.
        let (b, c) = (base.take(), curr.take());
        match (b, c) {
            (Some(b), Some(c)) => {
                if crate::format::dfs_after(&b.path, &c.path) {
                    // Baseline record strictly before the current one:
                    // the current walk passed its position without it.
                    emit_missing(emit, &b.path);
                    base = baseline.next_record()?;
                    curr = Some(c);
                } else if crate::format::dfs_after(&c.path, &b.path) {
                    // Current record strictly after the baseline record:
                    // no baseline counterpart → leftover.
                    emit_leftover(emit, &c.path);
                    base = Some(b);
                    curr = current.next_record()?;
                } else {
                    // Same path: report any differences.
                    if let Some(line) = change_line(&b, &c, verbose) {
                        emit(line);
                    }
                    base = baseline.next_record()?;
                    curr = current.next_record()?;
                }
            }
            (Some(b), None) => {
                // Current stream exhausted: every remaining baseline
                // record is missing.
                emit_missing(emit, &b.path);
                base = baseline.next_record()?;
            }
            (None, Some(c)) => {
                emit_leftover(emit, &c.path);
                curr = current.next_record()?;
            }
            (None, None) => break,
        }
    }
    Ok(())
}

fn emit_missing(emit: &mut impl FnMut(String), path: &str) {
    emit(format!("-{}  {}", ".............", path));
}

fn emit_leftover(emit: &mut impl FnMut(String), path: &str) {
    emit(format!("!{}  {}", ".............", path));
}

/// One diff line for a record that appears in both baseline and current,
/// or None if unchanged.
fn change_line(base: &FileRecord, curr: &FileRecord, verbose: bool) -> Option<String> {
    let flags = compare_flags(base, curr);
    if flags.chars().all(|c| c == '.') {
        return None;
    }
    let mut line = format!(" {}  {}", flags, curr.path);
    if verbose {
        line.push_str(&format_detail(base, curr));
    }
    Some(line)
}

/// Compare two records and return the 13-character flag string.
fn compare_flags(base: &FileRecord, curr: &FileRecord) -> String {
    let mut flags = ['.'; 13];
    compare_flags_basic(base, curr, &mut flags);
    compare_flags_extended(base, curr, &mut flags);
    flags.iter().collect()
}

fn compare_flags_basic(base: &FileRecord, curr: &FileRecord, flags: &mut [char; 13]) {
    // 0: s — size differs
    if base.file_type == FileType::Regular
        && curr.file_type == FileType::Regular
        && base.size != curr.size
    {
        flags[0] = 's';
    }
    // 1: M — mode differs
    if base.mode != curr.mode {
        flags[1] = 'M';
    }
    // 2: D — device numbers differ
    if base.file_type == FileType::CharDev || base.file_type == FileType::BlockDev {
        let d1 = (base.dev_major.unwrap_or(0), base.dev_minor.unwrap_or(0));
        let d2 = (curr.dev_major.unwrap_or(0), curr.dev_minor.unwrap_or(0));
        if d1 != d2 {
            flags[2] = 'D';
        }
    }
    // 3: G — group differs
    if base.group != curr.group {
        flags[3] = 'G';
    }
    // 4: U — user/owner differs
    if base.user != curr.user {
        flags[4] = 'U';
    }
    // 5: P — permissions differ (special bits: setuid, setgid, sticky)
    if base.perms != curr.perms {
        flags[5] = 'P';
    }
    // 6: L — hard link count differs
    if base.hardlinks != curr.hardlinks {
        flags[6] = 'L';
    }
}

fn compare_flags_extended(base: &FileRecord, curr: &FileRecord, flags: &mut [char; 13]) {
    // 8: S — symlink target differs
    if base.file_type == FileType::Symlink
        && curr.file_type == FileType::Symlink
        && base.symlink_target != curr.symlink_target
    {
        flags[8] = 'S';
    }
    // 9: C/? — content differs
    if base.file_type == FileType::Regular && curr.file_type == FileType::Regular {
        if base.checksum_skipped || curr.checksum_skipped {
            flags[9] = '?';
        } else if base.checksum != curr.checksum {
            flags[9] = 'C';
        }
    }
    // 10: X — xattrs differ
    if xattr_map(base) != xattr_map(curr) {
        flags[10] = 'X';
    }
    // 11: A — file attributes differ (lsattr)
    if base.file_attrs != curr.file_attrs {
        flags[11] = 'A';
    }
    // 12: F — file type changed
    if base.file_type != curr.file_type {
        flags[12] = 'F';
    }
}

fn format_detail(base: &FileRecord, curr: &FileRecord) -> String {
    let mut details = Vec::new();
    format_detail_basic(base, curr, &mut details);
    format_detail_extended(base, curr, &mut details);
    format!(" ({})", details.join(" "))
}

fn format_detail_basic(base: &FileRecord, curr: &FileRecord, details: &mut Vec<String>) {
    // s: size
    if base.size != curr.size {
        details.push(format!(
            "s:{}→{}",
            base.size.unwrap_or(0),
            curr.size.unwrap_or(0)
        ));
    }
    // M: mode
    if base.mode != curr.mode {
        details.push(format!("M:{:o}→{:o}", base.mode, curr.mode));
    }
    // D: device
    if (base.file_type == FileType::CharDev || base.file_type == FileType::BlockDev)
        && (base.dev_major, base.dev_minor) != (curr.dev_major, curr.dev_minor)
    {
        details.push(format!(
            "D:{}:{}→{}:{}",
            base.dev_major.unwrap_or(0),
            base.dev_minor.unwrap_or(0),
            curr.dev_major.unwrap_or(0),
            curr.dev_minor.unwrap_or(0)
        ));
    }
    // G: group
    if base.group != curr.group {
        details.push(format!("G:{}→{}", base.group, curr.group));
    }
    // U: user
    if base.user != curr.user {
        details.push(format!("U:{}→{}", base.user, curr.user));
    }
    // P: perms
    if base.perms != curr.perms {
        details.push(format!("P:{:b}→{:b}", base.perms, curr.perms));
    }
    // L: hardlinks
    if base.hardlinks != curr.hardlinks {
        details.push(format!("L:{}→{}", base.hardlinks, curr.hardlinks));
    }
}

fn format_detail_extended(base: &FileRecord, curr: &FileRecord, details: &mut Vec<String>) {
    push_symlink_diff(base, curr, details);
    push_checksum_diff(base, curr, details);
    push_xattrs_diff(base, curr, details);
    push_file_attrs_diff(base, curr, details);
    push_file_type_diff(base, curr, details);
}

// S: symlink target — same condition as flag 8: both sides are symlinks
// and the targets differ. (A type change such as file→symlink is
// reported by F, not with a dangling S detail.)
fn push_symlink_diff(base: &FileRecord, curr: &FileRecord, details: &mut Vec<String>) {
    if base.file_type == FileType::Symlink
        && curr.file_type == FileType::Symlink
        && base.symlink_target != curr.symlink_target
    {
        details.push(format!(
            "S:{}→{}",
            base.symlink_target.as_deref().unwrap_or("<none>"),
            curr.symlink_target.as_deref().unwrap_or("<none>")
        ));
    }
}

// C: checksum (regular files only)
fn push_checksum_diff(base: &FileRecord, curr: &FileRecord, details: &mut Vec<String>) {
    if base.file_type != FileType::Regular || curr.file_type != FileType::Regular {
        return;
    }
    if base.checksum_skipped || curr.checksum_skipped {
        details.push("C:? (checksum skipped)".to_string());
    } else if base.checksum != curr.checksum {
        details.push(format!(
            "C:{}→{}",
            short_hex(&base.checksum),
            short_hex(&curr.checksum)
        ));
    }
}

// X: xattrs — list every key whose value differs
fn push_xattrs_diff(base: &FileRecord, curr: &FileRecord, details: &mut Vec<String>) {
    let bm = xattr_map(base);
    let cm = xattr_map(curr);
    let mut keys: Vec<&str> = bm.keys().chain(cm.keys()).copied().collect();
    keys.sort();
    keys.dedup();
    for key in keys {
        let b = bm.get(key).copied();
        let c = cm.get(key).copied();
        if b == c {
            continue;
        }
        details.push(format!(
            "X:{}:{}\u{2192}{}",
            key,
            xattr_value_or_absent(b),
            xattr_value_or_absent(c)
        ));
    }
}

fn xattr_value_or_absent(v: Option<&Vec<u8>>) -> String {
    match v {
        Some(bytes) => crate::show::xattr_value_display(bytes),
        None => "<absent>".to_string(),
    }
}

// A: file attrs
fn push_file_attrs_diff(base: &FileRecord, curr: &FileRecord, details: &mut Vec<String>) {
    if base.file_attrs != curr.file_attrs {
        details.push(format!("A:{}→{}", base.file_attrs, curr.file_attrs));
    }
}

// F: file type
fn push_file_type_diff(base: &FileRecord, curr: &FileRecord, details: &mut Vec<String>) {
    if base.file_type != curr.file_type {
        details.push(format!("F:{:?}→{:?}", base.file_type, curr.file_type));
    }
}

/// First 7 hex chars of a checksum (or the whole thing if shorter).
fn short_hex(checksum: &Option<Vec<u8>>) -> String {
    let hex = hex(checksum);
    hex.get(..7).map(String::from).unwrap_or(hex)
}

fn hex(checksum: &Option<Vec<u8>>) -> String {
    checksum
        .as_deref()
        .map(|c| c.iter().map(|b| format!("{:02x}", b)).collect::<String>())
        .unwrap_or_default()
}

fn xattr_map(r: &FileRecord) -> HashMap<&str, &Vec<u8>> {
    r.xattrs.iter().map(|(k, v)| (k.as_str(), v)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::FileRecord;

    /// Minimal regular file record with just path and size.
    fn reg(path: &str, size: u64) -> FileRecord {
        FileRecord {
            path: path.to_string(),
            file_type: FileType::Regular,
            size: Some(size),
            ..Default::default()
        }
    }

    fn regular(path: &str, size: u64, mode: u32, checksum: &[u8]) -> FileRecord {
        FileRecord {
            path: path.to_string(),
            file_type: FileType::Regular,
            mode,
            size: Some(size),
            checksum: Some(checksum.to_vec()),
            ..Default::default()
        }
    }

    /// Minimal directory record.
    fn dir(path: &str) -> FileRecord {
        FileRecord {
            path: path.to_string(),
            file_type: FileType::Directory,
            ..Default::default()
        }
    }

    fn flag_at(flags: &str, pos: usize) -> char {
        flags.chars().nth(pos).unwrap()
    }

    /// Extract flag string from a change line like " sM......D...  /path".
    fn extract_flags(line: &str) -> String {
        line[1..14].chars().take(13).collect()
    }

    /// In-memory record source for testing the streaming merge.
    struct VecSource(std::vec::IntoIter<FileRecord>);

    impl RecordSource for VecSource {
        fn next_record(&mut self) -> Result<Option<FileRecord>> {
            Ok(self.0.next())
        }
    }

    /// Run the streaming merge over in-memory vectors, collecting lines.
    fn merge_lines(
        baseline: Vec<FileRecord>,
        current: Vec<FileRecord>,
        verbose: bool,
    ) -> Vec<String> {
        let mut lines = Vec::new();
        merge_streams(
            VecSource(baseline.into_iter()),
            VecSource(current.into_iter()),
            verbose,
            &mut |line| lines.push(line),
        )
        .unwrap();
        lines
    }

    #[test]
    fn merge_detects_leftover_and_changed() {
        // Flat structure: all at same depth. /a unchanged, /b changed,
        // /c missing from the current side, /d a leftover.
        let baseline = vec![reg("/a", 100), reg("/b", 200), reg("/c", 300)];
        let lines = merge_lines(
            baseline,
            vec![reg("/a", 100), reg("/b", 999), reg("/d", 400)],
            false,
        );
        assert_eq!(lines.len(), 3, "got: {:?}", lines);
        assert!(
            lines[0].starts_with(" s") && lines[0].contains("/b"),
            "got: {}",
            lines[0]
        );
        assert!(
            lines[1].starts_with('-') && lines[1].contains("/c"),
            "got: {}",
            lines[1]
        );
        assert!(
            lines[2].starts_with('!') && lines[2].contains("/d"),
            "got: {}",
            lines[2]
        );
    }

    #[test]
    fn merge_no_changes_no_missing() {
        let lines = merge_lines(vec![reg("/a", 100)], vec![reg("/a", 100)], false);
        assert!(lines.is_empty(), "got: {:?}", lines);
    }

    #[test]
    fn merge_empty_baseline_all_leftovers() {
        let lines = merge_lines(Vec::new(), vec![reg("/a", 100)], false);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with('!'));
    }

    #[test]
    fn merge_all_missing_when_current_empty() {
        let lines = merge_lines(
            vec![reg("/a", 2), reg("/m", 3), reg("/z", 1)],
            Vec::new(),
            false,
        );
        assert_eq!(lines.len(), 3, "got: {:?}", lines);
        assert!(lines[0].contains("/a"));
        assert!(lines[1].contains("/m"));
        assert!(lines[2].contains("/z"));
    }

    #[test]
    fn merge_multiple_changes_on_one_file() {
        let mut base = reg("/f", 100);
        base.user = "root".into();
        base.group = "wheel".into();
        base.mode = 0o644;

        let mut live = reg("/f", 200);
        live.user = "www".into();
        live.group = "www".into();
        live.mode = 0o755;

        let lines = merge_lines(vec![base], vec![live], false);
        assert_eq!(lines.len(), 1);
        let flags = extract_flags(&lines[0]);
        assert!(flags.contains('s'));
        assert!(flags.contains('M'));
        assert!(flags.contains('U'));
        assert!(flags.contains('G'));
    }

    #[test]
    fn merge_type_change_detected() {
        let live = FileRecord {
            path: "/f".into(),
            file_type: FileType::Symlink,
            symlink_target: Some("/target".into()),
            ..Default::default()
        };
        let lines = merge_lines(vec![reg("/f", 100)], vec![live], false);
        assert_eq!(lines.len(), 1);
        let flags = extract_flags(&lines[0]);
        assert!(flags.ends_with('F'));
    }

    /// The S detail must agree with flag 8: only when both sides are
    /// symlinks with different targets. A type change (file→symlink) is
    /// reported by F, not with a dangling S detail.
    #[test]
    fn verbose_symlink_detail_matches_flag() {
        // file → symlink: F flag, no S flag, no S detail
        let live = FileRecord {
            path: "/f".into(),
            file_type: FileType::Symlink,
            symlink_target: Some("/target".into()),
            ..Default::default()
        };
        let lines = merge_lines(vec![reg("/f", 100)], vec![live], true);
        assert_eq!(lines.len(), 1);
        let flags = extract_flags(&lines[0]);
        assert!(flags.ends_with('F'), "got: {}", lines[0]);
        assert!(!flags.contains('S'), "got: {}", lines[0]);
        assert!(!lines[0].contains("S:"), "dangling S detail: {}", lines[0]);
        assert!(lines[0].contains("F:Regular"), "got: {}", lines[0]);

        // symlink → symlink with a different target: S flag and S detail
        let mut a = FileRecord {
            path: "/l".into(),
            ..Default::default()
        };
        a.file_type = FileType::Symlink;
        a.symlink_target = Some("/a".into());
        let mut b = FileRecord {
            path: "/l".into(),
            ..Default::default()
        };
        b.file_type = FileType::Symlink;
        b.symlink_target = Some("/b".into());
        let lines = merge_lines(vec![a], vec![b], true);
        assert_eq!(lines.len(), 1);
        let flags = extract_flags(&lines[0]);
        assert!(flags.contains('S'), "got: {}", lines[0]);
        assert!(lines[0].contains("S:/a→/b"), "got: {}", lines[0]);
    }

    #[test]
    fn merge_verbose_output_includes_details() {
        let lines = merge_lines(vec![reg("/f", 100)], vec![reg("/f", 200)], true);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("s:100\u{2192}200"));
    }

    #[test]
    fn merge_directory_tree_structure() {
        // DFS order: /home/user, /home/user/a.txt, /home/user/b.txt, /home/user/c.txt
        // Live: dir + a.txt match; b.txt missing; c.txt changed; d.txt leftover.
        let baseline = vec![
            dir("/home/user"),
            reg("/home/user/a.txt", 1),
            reg("/home/user/b.txt", 2),
            reg("/home/user/c.txt", 3),
        ];
        let lines = merge_lines(
            baseline,
            vec![
                dir("/home/user"),
                reg("/home/user/a.txt", 1),
                reg("/home/user/c.txt", 99),
                reg("/home/user/d.txt", 4),
            ],
            false,
        );
        assert_eq!(lines.len(), 3, "got: {:?}", lines);
        assert!(
            lines[0].contains("/home/user/b.txt") && lines[0].starts_with('-'),
            "got: {}",
            lines[0]
        );
        assert!(lines[1].contains("/home/user/c.txt"), "got: {}", lines[1]);
        assert!(
            lines[2].starts_with('!') && lines[2].contains("/home/user/d.txt"),
            "got: {}",
            lines[2]
        );
    }

    /// Test the prefix-collision case: journal/ vs journal.conf
    #[test]
    fn merge_dfs_order_prefix_collision() {
        // DFS order: journal (dir), journal/profile (file), journal.conf (file)
        // All match — no diffs
        let lines = merge_lines(
            vec![
                dir("/etc/journal"),
                reg("/etc/journal/profile", 10),
                reg("/etc/journal.conf", 20),
            ],
            vec![
                dir("/etc/journal"),
                reg("/etc/journal/profile", 10),
                reg("/etc/journal.conf", 20),
            ],
            false,
        );
        assert!(lines.is_empty(), "got: {:?}", lines);
    }

    /// Test that a missing file inside a directory is detected.
    #[test]
    fn merge_dfs_missing_in_subdirectory() {
        // DFS order: journal (dir), journal/profile (file), journal.conf (file)
        // Live: journal (dir), journal.conf  (profile missing)
        let lines = merge_lines(
            vec![
                dir("/etc/journal"),
                reg("/etc/journal/profile", 10),
                reg("/etc/journal.conf", 20),
            ],
            vec![dir("/etc/journal"), reg("/etc/journal.conf", 20)],
            false,
        );
        // journal/profile missing, then journal.conf matches
        assert_eq!(lines.len(), 1, "got: {:?}", lines);
        assert!(lines[0].starts_with('-') && lines[0].contains("/profile"));
    }

    #[test]
    fn flags_all_unchanged() {
        let a = regular("/f", 100, 0o644, b"abc");
        let b = regular("/f", 100, 0o644, b"abc");
        let flags = compare_flags(&a, &b);
        assert_eq!(flags, ".............");
    }

    #[test]
    fn flags_size_change() {
        let a = regular("/f", 100, 0o644, b"abc");
        let b = regular("/f", 200, 0o644, b"def");
        let flags = compare_flags(&a, &b);
        assert_eq!(flag_at(&flags, 0), 's');
    }

    #[test]
    fn flags_mode_change() {
        let a = regular("/f", 100, 0o644, b"abc");
        let b = regular("/f", 100, 0o755, b"abc");
        let flags = compare_flags(&a, &b);
        assert_eq!(flag_at(&flags, 1), 'M');
    }

    #[test]
    fn flags_group_change() {
        let mut a = regular("/f", 100, 0o644, b"abc");
        a.group = "wheel".into();
        let mut b = regular("/f", 100, 0o644, b"abc");
        b.group = "staff".into();
        let flags = compare_flags(&a, &b);
        assert_eq!(flag_at(&flags, 3), 'G');
    }

    #[test]
    fn flags_user_change() {
        let mut a = regular("/f", 100, 0o644, b"abc");
        a.user = "root".into();
        let mut b = regular("/f", 100, 0o644, b"abc");
        b.user = "www".into();
        let flags = compare_flags(&a, &b);
        assert_eq!(flag_at(&flags, 4), 'U');
    }

    #[test]
    fn flags_perms_change() {
        let mut a = regular("/f", 100, 0o644, b"abc");
        a.perms = 0; // no special bits
        let mut b = regular("/f", 100, 0o644, b"abc");
        b.perms = 1; // setuid
        let flags = compare_flags(&a, &b);
        assert_eq!(flag_at(&flags, 5), 'P');
    }

    #[test]
    fn flags_hardlink_change() {
        let mut a = regular("/f", 100, 0o644, b"abc");
        a.hardlinks = 1;
        let mut b = regular("/f", 100, 0o644, b"abc");
        b.hardlinks = 2;
        let flags = compare_flags(&a, &b);
        assert_eq!(flag_at(&flags, 6), 'L');
    }

    #[test]
    fn flags_symlink_target_change() {
        let mut a = FileRecord {
            path: "/l".into(),
            ..Default::default()
        };
        a.file_type = FileType::Symlink;
        a.symlink_target = Some("/a".into());
        let mut b = FileRecord {
            path: "/l".into(),
            ..Default::default()
        };
        b.file_type = FileType::Symlink;
        b.symlink_target = Some("/b".into());
        let flags = compare_flags(&a, &b);
        assert_eq!(flag_at(&flags, 8), 'S');
    }

    #[test]
    fn flags_checksum_mismatch() {
        let a = regular("/f", 100, 0o644, b"abc");
        let b = regular("/f", 100, 0o644, b"xyz");
        let flags = compare_flags(&a, &b);
        assert_eq!(flag_at(&flags, 9), 'C');
    }

    #[test]
    fn flags_checksum_skipped() {
        let mut a = regular("/f", 100, 0o644, b"");
        a.checksum_skipped = true;
        let b = regular("/f", 100, 0o644, b"abc");
        let flags = compare_flags(&a, &b);
        assert_eq!(flag_at(&flags, 9), '?');
    }

    #[test]
    fn flags_checksum_one_skipped_flag_question() {
        let mut a = regular("/f", 100, 0o644, b"abc");
        a.checksum_skipped = true;
        let b = regular("/f", 100, 0o644, b"abc");
        let flags = compare_flags(&a, &b);
        assert_eq!(flag_at(&flags, 9), '?');
    }

    #[test]
    fn flags_checksum_both_skipped_flag_question() {
        let mut a = regular("/f", 100, 0o644, b"");
        a.checksum_skipped = true;
        let mut b = regular("/f", 100, 0o644, b"");
        b.checksum_skipped = true;
        let flags = compare_flags(&a, &b);
        assert_eq!(flag_at(&flags, 9), '?');
        let lines = merge_lines(vec![a], vec![b], false);
        assert!(lines.iter().any(|l| l.contains('?')));
    }

    #[test]
    fn verbose_detail_both_skipped_checksum_note() {
        let mut a = regular("/f", 100, 0o644, b"");
        a.checksum_skipped = true;
        let mut b = regular("/f", 100, 0o644, b"");
        b.checksum_skipped = true;
        let detail = format_detail(&a, &b);
        assert!(detail.contains("C:? (checksum skipped)"));
    }

    #[test]
    fn flags_xattr_change() {
        let mut a = regular("/f", 100, 0o644, b"abc");
        a.xattrs.push(("user.test".into(), b"1".to_vec()));
        let mut b = regular("/f", 100, 0o644, b"abc");
        b.xattrs.push(("user.test".into(), b"2".to_vec()));
        let flags = compare_flags(&a, &b);
        assert_eq!(flag_at(&flags, 10), 'X');
    }

    #[test]
    fn xattrs_detail_lists_each_changed_key_sorted() {
        let mut a = regular("/f", 100, 0o644, b"abc");
        a.xattrs.push(("user.b".into(), b"old-b".to_vec()));
        a.xattrs.push(("user.a".into(), b"old-a".to_vec()));
        let mut b = regular("/f", 100, 0o644, b"abc");
        b.xattrs.push(("user.b".into(), b"new-b".to_vec()));
        b.xattrs.push(("user.a".into(), b"new-a".to_vec()));

        let detail = format_detail(&a, &b);
        assert!(detail.contains("X:user.a:old-a\u{2192}new-a"));
        assert!(detail.contains("X:user.b:old-b\u{2192}new-b"));
        assert!(
            detail.find("X:user.a").unwrap() < detail.find("X:user.b").unwrap(),
            "keys should be sorted, got: {}",
            detail
        );
    }

    #[test]
    fn xattrs_detail_shows_absent_sides() {
        let mut a = regular("/f", 100, 0o644, b"abc");
        a.xattrs.push(("user.gone".into(), b"1".to_vec()));
        let mut b = regular("/f", 100, 0o644, b"abc");
        b.xattrs.push(("user.new".into(), b"2".to_vec()));

        let detail = format_detail(&a, &b);
        assert!(detail.contains("X:user.gone:1\u{2192}<absent>"));
        assert!(detail.contains("X:user.new:<absent>\u{2192}2"));
    }

    #[test]
    fn xattrs_identical_not_listed() {
        let mut a = regular("/f", 100, 0o644, b"abc");
        a.xattrs.push(("user.x".into(), b"v".to_vec()));
        let mut b = regular("/f", 100, 0o644, b"abc");
        b.xattrs.push(("user.x".into(), b"v".to_vec()));

        let detail = format_detail(&a, &b);
        assert_eq!(
            detail, " ()",
            "identical xattrs should add no detail, got: {}",
            detail
        );
    }

    #[test]
    fn xattrs_detail_escapes_nul_in_values() {
        let mut a = regular("/f", 100, 0o644, b"abc");
        a.xattrs
            .push(("security.selinux".into(), b"label:s0\0".to_vec()));
        let mut b = regular("/f", 100, 0o644, b"abc");
        b.xattrs
            .push(("security.selinux".into(), b"label:s1\0".to_vec()));

        let detail = format_detail(&a, &b);
        assert!(detail.contains("X:security.selinux:label:s0\\0\u{2192}label:s1\\0"));
    }

    #[test]
    fn xattrs_detail_abbreviates_large_values() {
        let mut a = regular("/f", 100, 0o644, b"abc");
        a.xattrs.push(("user.big".into(), vec![0u8; 200]));
        let mut b = regular("/f", 100, 0o644, b"abc");
        b.xattrs.push(("user.big".into(), vec![1u8; 300]));

        let detail = format_detail(&a, &b);
        assert!(detail.contains("X:user.big:<200 bytes>\u{2192}<300 bytes>"));
    }

    #[test]
    fn flags_file_attrs_change() {
        let mut a = regular("/f", 100, 0o644, b"abc");
        a.file_attrs = "i".into();
        let b = regular("/f", 100, 0o644, b"abc");
        let flags = compare_flags(&a, &b);
        assert_eq!(flag_at(&flags, 11), 'A');
    }

    #[test]
    fn flags_type_change() {
        let a = regular("/f", 100, 0o644, b"abc");
        let mut b = regular("/f", 100, 0o644, b"abc");
        b.file_type = FileType::Symlink;
        b.symlink_target = Some("/x".into());
        let flags = compare_flags(&a, &b);
        assert_eq!(flag_at(&flags, 12), 'F');
    }

    #[test]
    fn compare_missing_file() {
        let baseline = vec![regular("/f", 100, 0o644, b"abc")];
        let missing = merge_lines(baseline, Vec::new(), false);
        assert_eq!(missing.len(), 1);
        assert!(
            missing[0].starts_with('-'),
            "expected missing prefix, got: {}",
            missing[0]
        );
    }

    #[test]
    fn compare_leftover_file() {
        let lines = merge_lines(Vec::new(), vec![regular("/f", 100, 0o644, b"abc")], false);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].starts_with('!'),
            "expected leftover prefix, got: {}",
            lines[0]
        );
    }

    #[test]
    fn compare_unchanged_not_reported() {
        let a = regular("/f", 100, 0o644, b"abc");
        let lines = merge_lines(vec![a.clone()], vec![a], false);
        assert!(lines.is_empty(), "got: {:?}", lines);
    }

    #[test]
    fn compare_multiple_changes_all_flagged() {
        let mut a = regular("/f", 100, 0o644, b"abc");
        a.user = "root".into();
        a.group = "wheel".into();
        let mut b = regular("/f", 200, 0o755, b"xyz");
        b.user = "www".into();
        b.group = "www".into();
        let flags = compare_flags(&a, &b);
        assert_eq!(flag_at(&flags, 0), 's'); // size
        assert_eq!(flag_at(&flags, 1), 'M'); // mode
        assert_eq!(flag_at(&flags, 3), 'G'); // group
        assert_eq!(flag_at(&flags, 4), 'U'); // user
        assert_eq!(flag_at(&flags, 9), 'C'); // content
    }

    #[test]
    fn verbose_detail_includes_field_names() {
        let a = regular("/f", 100, 0o644, b"abc");
        let b = regular("/f", 200, 0o755, b"xyz");
        let detail = format_detail(&a, &b);
        assert!(detail.contains("s:"), "should include size detail");
        assert!(detail.contains("M:"), "should include mode detail");
        assert!(detail.contains("C:"), "should include content detail");
    }
}
