//! Pretty-print snapshot records: single record and path listing.

use anyhow::{Context, Result};
use std::io::Write;

use crate::record::FileRecord;

/// Show the record for a given path from a snapshot file.
///
/// The snapshot is streamed and the search stops at the first match, so
/// `show` works on snapshots of any size without loading them. Records
/// before the match are still order-validated; the record-count trailer
/// is only checked if the whole snapshot is read (a truncated tail past
/// the match does not hide the record you asked for).
pub fn show(snapshot_path: &str, file_path: &str) -> Result<()> {
    // Snapshot paths were recorded from canonicalized roots, so normalize
    // the query the same way: relative→absolute, fold . and .., collapse
    // duplicate slashes. (Symlinks are deliberately not resolved: the
    // snapshot stores the path as walked.)
    let key = crate::dump::canon_root(file_path);
    let mut reader = crate::format::open_snapshot(snapshot_path)?;
    while let Some(record) = reader.next_record()? {
        if record.path == key {
            print_record(&record);
            return Ok(());
        }
    }
    anyhow::bail!("path not found in snapshot: {}", file_path);
}

/// Write one line to `out`. Returns false when the pipe is gone (the
/// consumer exited early, e.g. `| head`), in which case the caller
/// should stop producing output and succeed.
fn write_line(out: &mut impl Write, line: &str) -> Result<bool> {
    match writeln!(out, "{}", line) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(e).context("write output"),
    }
}

fn print_record(r: &FileRecord) {
    print_record_fields(r);
    print_record_optionals(r);
    print_record_xattrs(r);
}

fn print_record_fields(r: &FileRecord) {
    println!("Path:    {}", r.path);
    println!("Type:    {:?}", r.file_type);
    println!("Mode:    {:o}", r.mode);
    println!("User:    {}", r.user);
    println!("Group:   {}", r.group);
    println!("Perms:   {}", format_perms(r.perms));
    println!("Attrs:   {}", attrs_display(&r.file_attrs));
    println!("Hardlinks: {}", r.hardlinks);
}

fn print_record_optionals(r: &FileRecord) {
    if let Some(size) = r.size {
        println!("Size:      {}", format_size(size));
    }
    if let Some(mtime) = r.mtime {
        println!("Mtime:     {}", format_mtime(mtime));
    }
    if let Some(checksum) = &r.checksum {
        let hex: Vec<String> = checksum.iter().map(|b| format!("{:02x}", b)).collect();
        println!("SHA1:      {}", hex.join(""));
    }
    if r.checksum_skipped {
        println!("SHA1:      (skipped - size threshold)");
    }
    if let Some(target) = &r.symlink_target {
        println!("Symlink:   -> {}", target);
    }
    if let Some(major) = r.dev_major {
        println!("Device:    {}:{}", major, r.dev_minor.unwrap_or(0));
    }
}

fn print_record_xattrs(r: &FileRecord) {
    if r.xattrs.is_empty() {
        return;
    }
    println!("Xattrs:");
    for (key, value) in &r.xattrs {
        println!("  {}: {}", key, xattr_value_display(value));
    }
}

fn attrs_display(attrs: &str) -> String {
    if attrs.is_empty() {
        "(none)".to_string()
    } else {
        attrs.to_string()
    }
}

/// Render an xattr value for display: printable characters as-is,
/// NUL and other control codes escaped (\\0, \\xNN), invalid UTF-8
/// bytes hex-dumped. Values over 100 bytes are abbreviated.
pub(crate) fn xattr_value_display(value: &[u8]) -> String {
    if value.len() > 100 {
        return format!("<{} bytes>", value.len());
    }
    let mut out = String::new();
    let mut rest = value;
    while !rest.is_empty() {
        match utf8_char_at(rest) {
            Some((c, len)) => {
                push_escaped(&mut out, c);
                rest = &rest[len..];
            }
            None => {
                out.push_str(&format!("\\x{:02x}", rest[0]));
                rest = &rest[1..];
            }
        }
    }
    out
}

/// Decode one char from the front of `rest`; None if the leading byte
/// does not start a valid UTF-8 sequence.
fn utf8_char_at(rest: &[u8]) -> Option<(char, usize)> {
    let len = match rest[0] {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => return None, // stray continuation byte, or 0xf8..=0xff
    };
    if rest.len() < len {
        return None;
    }
    let c = std::str::from_utf8(&rest[..len]).ok()?.chars().next()?;
    Some((c, len))
}

/// Append a char, escaping NUL and other control codes.
fn push_escaped(out: &mut String, c: char) {
    if c == '\0' {
        out.push_str("\\0");
    } else if c.is_control() {
        if (c as u32) < 0x100 {
            out.push_str(&format!("\\x{:02x}", c as u32));
        } else {
            out.push_str(&format!("\\u{{{:04x}}}", c as u32));
        }
    } else {
        out.push(c);
    }
}

/// Human-readable size with the raw byte count in parentheses.
fn format_size(bytes: u64) -> String {
    if bytes < 1_024 {
        return bytes.to_string();
    }
    format!("{} ({} bytes)", human_size(bytes), bytes)
}

/// Human-readable size (K/M/G/T), e.g. `31 KB`, `1.4 MB`.
fn human_size(bytes: u64) -> String {
    const KB: f64 = 1_024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;
    let (value, unit) = if bytes < 1_024 {
        (bytes as f64, "B")
    } else if bytes < 1_024 * 1_024 {
        (bytes as f64 / KB, "KB")
    } else if bytes < 1_024 * 1_024 * 1_024 {
        (bytes as f64 / MB, "MB")
    } else if bytes < 1_024u64.pow(4) {
        (bytes as f64 / GB, "GB")
    } else {
        (bytes as f64 / TB, "TB")
    };
    if value < 10.0 {
        format!("{:.1} {}", value, unit)
    } else {
        format!("{} {}", value.round() as u64, unit)
    }
}

/// Human-readable mtime in UTC with the raw epoch in parentheses.
/// UTC is used (not local time) so a snapshot reviewed on a different
/// machine shows the same date; the raw epoch is in parens if you want to
/// convert to your timezone.
fn format_mtime(mtime: i64) -> String {
    format!("{} ({})", format_utc_time(mtime), mtime)
}

/// Convert a unix timestamp to `YYYY-MM-DD HH:MM:SS` in UTC.
fn format_utc_time(mtime: i64) -> String {
    // days since 1970-01-01
    let days = mtime.div_euclid(86400);
    let rem = mtime.rem_euclid(86400);
    let (hour, min, sec) = (
        (rem / 3600) as u32,
        ((rem % 3600) / 60) as u32,
        (rem % 60) as u32,
    );
    // civil-from-days algorithm (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - 365 * yoe - yoe / 4 + yoe / 100;
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y - if month <= 2 { 1 } else { 0 };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        year, month, day, hour, min, sec
    )
}

/// Special-bit summary: only the set bits, or `(none)`.
fn format_perms(perms: u8) -> String {
    let mut bits = Vec::new();
    if perms & 1 != 0 {
        bits.push("setuid");
    }
    if perms & 2 != 0 {
        bits.push("setgid");
    }
    if perms & 4 != 0 {
        bits.push("sticky");
    }
    if bits.is_empty() {
        "(none)".to_string()
    } else {
        bits.join(", ")
    }
}

/// List paths in a snapshot, optionally filtered by prefix, streaming
/// them out as they are read (no whole-snapshot load).
///
/// With `count_only`, prints the number of matching records instead of
/// the paths.
pub fn list(snapshot_path: &str, prefixes: &[String], count_only: bool) -> Result<()> {
    let mut reader = crate::format::open_snapshot(snapshot_path)?;
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    let mut count = 0u64;
    while let Some(record) = reader.next_record()? {
        let matches = prefixes.is_empty()
            || prefixes
                .iter()
                .any(|prefix| crate::dump::path_matches_prefix(&record.path, prefix));
        if !matches {
            continue;
        }
        count += 1;
        if !count_only && !write_line(&mut out, &record.path)? {
            return Ok(()); // reader gone (`| head`): stop early
        }
    }
    if count_only {
        // A broken pipe here is fine: the count is the last output.
        write_line(&mut out, &count.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::xattr_value_display;

    #[test]
    fn nul_is_escaped() {
        assert_eq!(
            xattr_value_display(b"system_u:object_r:boot_t:s0\0"),
            "system_u:object_r:boot_t:s0\\0"
        );
    }

    #[test]
    fn control_chars_escaped() {
        assert_eq!(xattr_value_display(b"a\tb\x7fc"), "a\\x09b\\x7fc");
    }

    #[test]
    fn valid_utf8_printed_as_is() {
        assert_eq!(xattr_value_display("héllo".as_bytes()), "héllo");
    }

    #[test]
    fn invalid_utf8_bytes_hex_dumped() {
        assert_eq!(xattr_value_display(b"a\xffb"), "a\\xffb");
    }

    #[test]
    fn truncated_multibyte_hex_dumped() {
        assert_eq!(xattr_value_display(b"a\xc3"), "a\\xc3");
    }

    #[test]
    fn long_values_abbreviated() {
        assert_eq!(xattr_value_display(&[b'x'; 101]), "<101 bytes>");
    }

    #[test]
    fn empty_value_empty_string() {
        assert_eq!(xattr_value_display(b""), "");
    }
}
