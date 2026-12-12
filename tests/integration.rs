//! Integration tests: exercise fsmeta binary as a black box.
//!
//! Tests create temp directories with known files, run `fsmeta dump` on them,
//! then verify output via `fsmeta show`, `fsmeta list`, `fsmeta diff`, and
//! `fsmeta compare`.

use std::process::Command;

fn bin() -> String {
    // Cargo sets CARGO_BIN_EXE_<name> for integration tests to the absolute
    // path of the built binary; this is layout-independent (cargo no longer
    // guarantees the old target/<profile>/deps location).
    std::env::var("CARGO_BIN_EXE_fsmeta").expect("CARGO_BIN_EXE_fsmeta not set")
}

fn tmpdir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("fsmeta_{}", name));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Create a unique snapshot path outside the dirs being walked.
fn snap_path(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("fsmeta_{}_snap.{}", name, std::process::id()))
}

/// Run fsmeta dump, writing output to a file.
fn dump_to(path: &std::path::Path, snapshot: &std::path::Path) {
    let file = std::fs::File::create(snapshot).unwrap();
    let status = Command::new(bin())
        .args(["dump", path.to_str().unwrap()])
        .stdout(std::process::Stdio::from(file))
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "fsmeta dump failed");
}

fn assert_line_kind(stdout: &str, kind: char, path: &str, label: &str) {
    assert!(
        stdout
            .lines()
            .any(|l| l.starts_with(kind) && l.contains(path)),
        "{label}, got:\n{}",
        stdout
    );
}

// No path may appear as both `-` (missing) and `!` (leftover).
fn assert_not_both_missing_and_leftover(stdout: &str) {
    let missing: Vec<&str> = stdout
        .lines()
        .filter(|l| l.starts_with('-'))
        .map(|l| l.trim())
        .collect();
    let leftover: Vec<&str> = stdout
        .lines()
        .filter(|l| l.starts_with('!'))
        .map(|l| l.trim())
        .collect();

    for m in &missing {
        let path: &str = &m[13..]; // skip "-.............  "
        assert!(
            !leftover.iter().any(|l| l.contains(path)),
            "path '{}' is both missing and leftover\nmissing: {}\nleftover: {}",
            path,
            m,
            leftover.iter().find(|l| l.contains(path)).unwrap()
        );
    }
}

fn dump_with_args(args: &[&str], snapshot: &std::path::Path) {
    let file = std::fs::File::create(snapshot).unwrap();
    let status = Command::new(bin())
        .args(args)
        .stdout(std::process::Stdio::from(file))
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "fsmeta {} failed", args[0]);
}

fn show(snapshot: &std::path::Path, file: &std::path::Path) -> String {
    let output = Command::new(bin())
        .args(["show", snapshot.to_str().unwrap(), file.to_str().unwrap()])
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap()
}

fn diff(a: &std::path::Path, b: &std::path::Path) -> String {
    let output = Command::new(bin())
        .args(["diff", a.to_str().unwrap(), b.to_str().unwrap()])
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap()
}

fn diff_verbose(a: &std::path::Path, b: &std::path::Path) -> String {
    let output = Command::new(bin())
        .args([
            "diff",
            a.to_str().unwrap(),
            b.to_str().unwrap(),
            "--verbose",
        ])
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap()
}

fn list(snapshot: &std::path::Path, args: &[&str]) -> String {
    let mut cmd = Command::new(bin());
    cmd.arg("list");
    cmd.arg(snapshot);
    for a in args {
        cmd.arg(a);
    }
    let output = cmd.output().unwrap();
    String::from_utf8(output.stdout).unwrap()
}

fn compare_out(snap: &std::path::Path, live: &[&str]) -> String {
    let mut args: Vec<&str> = vec!["compare", snap.to_str().unwrap()];
    args.extend(live.iter().copied());
    let output = Command::new(bin()).args(args).output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap()
}

// --- dump + show: file types ---

#[test]
fn show_regular_file() {
    let dir = tmpdir("show_reg");
    std::fs::write(dir.join("hello.txt"), b"hello world\n").unwrap();
    let snap = snap_path("show_reg");
    dump_to(&dir, &snap);

    let out = show(&snap, &dir.join("hello.txt"));
    assert!(out.contains("Path:    "));
    assert!(out.contains("hello.txt"));
    assert!(out.contains("Type:    Regular"));
    assert!(out.contains("Size:      12"));
}

#[test]
fn show_symlink() {
    let dir = tmpdir("show_sym");
    std::fs::write(dir.join("target.txt"), b"content").unwrap();
    std::os::unix::fs::symlink("target.txt", dir.join("link.txt")).unwrap();
    let snap = snap_path("show_sym");
    dump_to(&dir, &snap);

    let out = show(&snap, &dir.join("link.txt"));
    assert!(out.contains("Type:    Symlink"));
    assert!(out.contains("Symlink:   -> target.txt"));
}

#[test]
fn show_directory() {
    let dir = tmpdir("show_dir");
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    let snap = snap_path("show_dir");
    dump_to(&dir, &snap);

    let out = show(&snap, &dir);
    assert!(out.contains("Type:    Directory"));
}

// --- checksum behavior ---

#[test]
fn checksum_present_for_small_files() {
    let dir = tmpdir("chk_small");
    std::fs::write(dir.join("small.txt"), b"tiny").unwrap();
    let snap = snap_path("chk_small");
    dump_to(&dir, &snap);

    let out = show(&snap, &dir.join("small.txt"));
    assert!(out.contains("SHA1:"), "expected SHA1, got:\n{}", out);
}

#[test]
fn checksum_skipped_when_over_limit() {
    let dir = tmpdir("chk_large");
    let file = dir.join("large.bin");
    std::fs::write(&file, vec![0u8; 2048]).unwrap();

    let snap = snap_path("chk_large");
    dump_with_args(
        &["dump", "--checksum-size-limit=1024", dir.to_str().unwrap()],
        &snap,
    );

    let out = show(&snap, &file);
    assert!(
        out.contains("(skipped"),
        "expected skipped message, got:\n{}",
        out
    );
}

// --- list ---

#[test]
fn list_all_paths() {
    let dir = tmpdir("list_all");
    std::fs::write(dir.join("a.txt"), b"x").unwrap();
    std::fs::write(dir.join("b.txt"), b"y").unwrap();
    let snap = snap_path("list_all");
    dump_to(&dir, &snap);

    let out = list(&snap, &[]);
    assert!(out.contains("a.txt"));
    assert!(out.contains("b.txt"));
}

#[test]
fn list_with_grep_filter() {
    let dir = tmpdir("list_grep");
    std::fs::write(dir.join("alpha.txt"), b"x").unwrap();
    std::fs::write(dir.join("beta.txt"), b"y").unwrap();
    let snap = snap_path("list_grep");
    dump_to(&dir, &snap);

    // Component-wise prefix: the full path of alpha.txt matches only it;
    // the textual prefix "alpha" no longer bleeds into sibling names.
    let prefix = format!("{}/alpha.txt", dir.to_str().unwrap());
    let out = list(&snap, &["--grep", &prefix]);
    assert!(
        out.lines().any(|l| l.contains("alpha.txt")),
        "expected alpha.txt in: {}",
        out
    );
    assert!(
        !out.lines().any(|l| l.contains("beta.txt")),
        "should not contain beta.txt: {}",
        out
    );
}

#[test]
fn list_count() {
    let dir = tmpdir("list_count");
    std::fs::write(dir.join("a.txt"), b"x").unwrap();
    std::fs::write(dir.join("b.txt"), b"y").unwrap();
    let snap = snap_path("list_count");
    dump_to(&dir, &snap);

    // dir itself + a.txt + b.txt = 3
    let out = list(&snap, &["--count"]);
    assert_eq!(out.trim(), "3");
}

#[test]
fn list_count_with_grep_counts_matches() {
    let dir = tmpdir("list_count_grep");
    std::fs::write(dir.join("a.txt"), b"x").unwrap();
    std::fs::create_dir(dir.join("sub")).unwrap();
    std::fs::write(dir.join("sub/f"), b"y").unwrap();
    let snap = snap_path("list_count_grep");
    dump_to(&dir, &snap);

    // --count counts the records --grep matches: sub dir + sub/f = 2
    let prefix = format!("{}/sub", dir.to_str().unwrap());
    let out = list(&snap, &["--grep", &prefix, "--count"]);
    assert_eq!(out.trim(), "2");
}

/// `list | head` (consumer closes the pipe early) must exit quietly,
/// like dump does.
#[test]
fn list_exits_zero_on_broken_pipe() {
    let dir = tmpdir("epipe_list");
    // Enough records that the output cannot fit in the pipe buffer.
    for i in 0..4000 {
        std::fs::write(dir.join(format!("f{i:04}")), b"x").unwrap();
    }
    let snap = snap_path("epipe_list");
    dump_to(&dir, &snap);

    let mut child = Command::new(bin())
        .args(["list", snap.to_str().unwrap()])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // Close the read end before the writer can finish.
    drop(child.stdout.take());
    let status = child.wait().unwrap();
    assert!(
        status.success(),
        "list should exit 0 when stdout closes early"
    );
}

/// `show` streams the snapshot and stops at the first match, so a
/// record found before a truncated tail is still returned; a missing
/// path reads to the end and reports the truncation.
#[test]
fn show_finds_record_in_truncated_snapshot() {
    let dir = tmpdir("show_trunc");
    std::fs::write(dir.join("a.txt"), b"x").unwrap();
    std::fs::write(dir.join("b.txt"), b"y").unwrap();
    let snap = snap_path("show_trunc");
    dump_to(&dir, &snap);

    // Chop off the trailer (2-byte magic + 8-byte count).
    let mut bytes = std::fs::read(&snap).unwrap();
    let len = bytes.len();
    bytes.truncate(len - 10);
    std::fs::write(&snap, &bytes).unwrap();

    let out = Command::new(bin())
        .args([
            "show",
            snap.to_str().unwrap(),
            dir.join("a.txt").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "show should succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("a.txt"));

    let out = Command::new(bin())
        .args([
            "show",
            snap.to_str().unwrap(),
            dir.join("nope").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("truncated"));
}

// --- diff: no changes ---

#[test]
fn diff_identical_snapshots_empty() {
    let dir = tmpdir("diff_same");
    std::fs::write(dir.join("stable.txt"), b"same").unwrap();

    let snap1 = snap_path("diff_same_1");
    dump_to(&dir, &snap1);

    let snap2 = snap_path("diff_same_2");
    dump_to(&dir, &snap2);

    let out = diff(&snap1, &snap2);
    assert!(out.is_empty(), "expected no diff, got:\n{}", out);
}

// --- diff: size + content change ---

#[test]
fn diff_detects_size_and_content_change() {
    let dir = tmpdir("diff_size");
    std::fs::write(dir.join("f.txt"), b"short").unwrap();
    let snap1 = snap_path("diff_size_1");
    dump_to(&dir, &snap1);

    std::fs::write(dir.join("f.txt"), b"much longer content").unwrap();
    let snap2 = snap_path("diff_size_2");
    dump_to(&dir, &snap2);

    let out = diff(&snap1, &snap2);
    // Should contain a line with 's' at position 1 (size flag)
    assert!(
        out.lines()
            .any(|l| { l.len() > 14 && l.as_bytes()[1] == b's' }),
        "expected size flag, got:\n{}",
        out
    );
}

// --- diff: leftover and missing ---

#[test]
fn diff_detects_missing_file() {
    let dir = tmpdir("diff_missing");
    std::fs::write(dir.join("original.txt"), b"v1").unwrap();
    std::fs::write(dir.join("doomed.txt"), b"bye").unwrap();
    let snap1 = snap_path("diff_missing_1");
    dump_to(&dir, &snap1);

    std::fs::remove_file(dir.join("doomed.txt")).unwrap();
    let snap2 = snap_path("diff_missing_2");
    dump_to(&dir, &snap2);

    let out = diff(&snap1, &snap2);
    assert!(
        out.lines()
            .any(|l| l.starts_with('-') && l.contains("doomed.txt")),
        "expected missing file marker, got:\n{}",
        out
    );
}

#[test]
fn diff_detects_leftover_file() {
    let dir = tmpdir("diff_leftover");
    std::fs::write(dir.join("original.txt"), b"v1").unwrap();
    let snap1 = snap_path("diff_leftover_1");
    dump_to(&dir, &snap1);

    std::fs::write(dir.join("new.txt"), b"new file").unwrap();
    let snap2 = snap_path("diff_leftover_2");
    dump_to(&dir, &snap2);

    let out = diff(&snap1, &snap2);
    assert!(
        out.lines()
            .any(|l| l.starts_with('!') && l.contains("new.txt")),
        "expected leftover file marker, got:\n{}",
        out
    );
}

// --- diff: verbose mode ---

#[test]
fn diff_verbose_shows_mode_change() {
    let dir = tmpdir("diff_verbose_mode");
    std::fs::write(dir.join("f.txt"), b"data").unwrap();
    let snap1 = snap_path("diff_verbose_1");
    dump_to(&dir, &snap1);

    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir.join("f.txt"), Permissions::from_mode(0o600)).unwrap();

    let snap2 = snap_path("diff_verbose_2");
    dump_to(&dir, &snap2);

    let out = diff_verbose(&snap1, &snap2);
    assert!(
        out.contains("M:"),
        "expected mode detail in verbose output, got:\n{}",
        out
    );
}

// --- exclude flag ---

#[test]
fn dump_respects_exclude() {
    let dir = tmpdir("exclude");
    std::fs::create_dir_all(dir.join("keep")).unwrap();
    std::fs::create_dir_all(dir.join("skip")).unwrap();
    std::fs::write(dir.join("keep/a.txt"), b"a").unwrap();
    std::fs::write(dir.join("skip/b.txt"), b"b").unwrap();
    let snap = snap_path("exclude");

    // Use the absolute path to the skip subdir
    dump_with_args(
        &[
            "dump",
            &format!("--exclude={}", dir.join("skip").to_str().unwrap()),
            dir.to_str().unwrap(),
        ],
        &snap,
    );

    let out = list(&snap, &[]);
    assert!(out.contains("a.txt"));
    assert!(!out.contains("b.txt"));
}

// --- stdin mode ---

/// Spawn `fsmeta dump --stdin`, feed the given paths on stdin, and write
/// the snapshot to `snap`.
fn dump_stdin(paths: &[&str], snap: &std::path::Path) -> std::process::ExitStatus {
    let file = std::fs::File::create(snap).unwrap();
    let mut child = Command::new(bin())
        .args(["dump", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::from(file))
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();

    use std::io::Write;
    let input = paths.iter().map(|p| format!("{p}\n")).collect::<String>();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    drop(child.stdin.take());

    child.wait().unwrap()
}

#[test]
fn dump_from_stdin() {
    let dir = tmpdir("stdin");
    std::fs::write(dir.join("f1.txt"), b"one").unwrap();
    std::fs::write(dir.join("f2.txt"), b"two").unwrap();
    let snap = snap_path("stdin");

    // Only the path given on stdin is captured.
    assert!(dump_stdin(&[dir.join("f1.txt").to_str().unwrap()], &snap).success());

    let out = list(&snap, &[]);
    assert!(out.contains("f1.txt"));
    assert!(!out.contains("f2.txt"));
}

#[test]
fn dump_stdin_sorts_dedupes_and_drops_nested_roots() {
    let dir1 = tmpdir("stdin_order1");
    let dir2 = tmpdir("stdin_order2");
    std::fs::write(dir1.join("a.txt"), b"a").unwrap();
    std::fs::write(dir2.join("f.txt"), b"f").unwrap();
    let snap = snap_path("stdin_order");

    // Shuffled, duplicated and nested input: the snapshot must come out
    // sorted and deduped so that it is a valid DFS-ordered snapshot.
    let f2 = dir2.join("f.txt");
    let a1 = dir1.join("a.txt");
    let paths = [
        f2.to_str().unwrap(), // nested under dir2: dropped
        a1.to_str().unwrap(),
        f2.to_str().unwrap(), // duplicate
        f2.to_str().unwrap(), // duplicate
        a1.to_str().unwrap(), // duplicate
        dir2.to_str().unwrap(),
        dir1.to_str().unwrap(),
    ];
    assert!(dump_stdin(&paths, &snap).success());

    let out = list(&snap, &[]);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 4, "expected 4 records:\n{out}");
    let pos = |suffix: &str| {
        lines
            .iter()
            .position(|l| l.ends_with(suffix))
            .unwrap_or_else(|| panic!("{suffix} not found in:\n{out}"))
    };
    // dir1 before dir2 (sorted); each root before its contents (DFS)
    assert!(pos("stdin_order1") < pos("stdin_order2"));
    assert!(pos("stdin_order1") < pos("stdin_order1/a.txt"));
    assert!(pos("stdin_order2") < pos("stdin_order2/f.txt"));

    // A valid snapshot compares clean against the live tree.
    let cmp = compare_out(&snap, &[dir1.to_str().unwrap(), dir2.to_str().unwrap()]);
    assert!(
        cmp.is_empty(),
        "compare vs live tree must be empty, got:\n{cmp}"
    );
}

#[test]
fn dump_stdin_and_positional_paths_conflict() {
    let dir = tmpdir("stdin_conflict");
    std::fs::write(dir.join("f.txt"), b"x").unwrap();
    let snap = snap_path("stdin_conflict");
    let file = std::fs::File::create(&snap).unwrap();
    let status = Command::new(bin())
        .args(["dump", "--stdin", dir.to_str().unwrap()])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::from(file))
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(
        !status.success(),
        "--stdin combined with path arguments must fail"
    );
}

#[test]
fn dump_without_paths_or_stdin_fails() {
    let snap = snap_path("stdin_none");
    let file = std::fs::File::create(&snap).unwrap();
    let status = Command::new(bin())
        .args(["dump"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(file))
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(!status.success(), "dump without paths or --stdin must fail");
}

// --- compare: live filesystem ---

#[test]
fn compare_no_changes_empty_output() {
    let dir = tmpdir("cmp_same");
    std::fs::write(dir.join("a.txt"), b"alpha").unwrap();
    std::fs::write(dir.join("b.txt"), b"beta").unwrap();
    let snap = snap_path("cmp_same");
    dump_to(&dir, &snap);

    let output = Command::new(bin())
        .args(["compare", snap.to_str().unwrap(), dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "compare failed: {:?}",
        output.stderr
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.is_empty(), "expected no diff, got:\n{}", stdout);
}

#[test]
fn compare_detects_missing_file() {
    let dir = tmpdir("cmp_missing");
    std::fs::write(dir.join("a.txt"), b"alpha").unwrap();
    std::fs::write(dir.join("doomed.txt"), b"bye").unwrap();
    let snap = snap_path("cmp_missing");
    dump_to(&dir, &snap);

    // Remove a file after snapshot
    std::fs::remove_file(dir.join("doomed.txt")).unwrap();

    let output = Command::new(bin())
        .args(["compare", snap.to_str().unwrap(), dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout
            .lines()
            .any(|l| l.starts_with('-') && l.contains("doomed.txt")),
        "expected missing marker, got:\n{}",
        stdout
    );
    // Should NOT have a leftover marker for doomed.txt
    assert!(
        !stdout
            .lines()
            .any(|l| l.starts_with('!') && l.contains("doomed.txt")),
        "should not be leftover, got:\n{}",
        stdout
    );
}

#[test]
fn compare_detects_leftover_file() {
    let dir = tmpdir("cmp_leftover");
    std::fs::write(dir.join("a.txt"), b"alpha").unwrap();
    let snap = snap_path("cmp_leftover");
    dump_to(&dir, &snap);

    // Add a file after snapshot
    std::fs::write(dir.join("new.txt"), b"new").unwrap();

    let output = Command::new(bin())
        .args(["compare", snap.to_str().unwrap(), dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout
            .lines()
            .any(|l| l.starts_with('!') && l.contains("new.txt")),
        "expected leftover marker, got:\n{}",
        stdout
    );
    // Should NOT have a missing marker for new.txt
    assert!(
        !stdout
            .lines()
            .any(|l| l.starts_with('-') && l.contains("new.txt")),
        "should not be missing, got:\n{}",
        stdout
    );
}

#[test]
fn compare_detects_content_change() {
    let dir = tmpdir("cmp_content");
    std::fs::write(dir.join("f.txt"), b"v1").unwrap();
    let snap = snap_path("cmp_content");
    dump_to(&dir, &snap);

    // Change content
    std::fs::write(dir.join("f.txt"), b"v2-different").unwrap();

    let output = Command::new(bin())
        .args(["compare", snap.to_str().unwrap(), dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    // Should have a change line (space prefix, with 's' or 'C' flag)
    assert!(
        stdout
            .lines()
            .any(|l| l.starts_with(" ") && l.contains("f.txt")),
        "expected change marker, got:\n{}",
        stdout
    );
}

#[test]
fn compare_subset_path_no_cross_tree_noise() {
    // Create a tree with two subdirectories
    let dir = tmpdir("cmp_subset");
    std::fs::create_dir_all(dir.join("alpha")).unwrap();
    std::fs::create_dir_all(dir.join("beta")).unwrap();
    std::fs::write(dir.join("alpha/a.txt"), b"A").unwrap();
    std::fs::write(dir.join("beta/b.txt"), b"B").unwrap();

    // Snapshot the whole tree
    let snap = snap_path("cmp_subset");
    dump_to(&dir, &snap);

    // Compare only the alpha subdirectory
    let alpha = dir.join("alpha");
    let output = Command::new(bin())
        .args(["compare", snap.to_str().unwrap(), alpha.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "compare failed: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    // Should NOT report beta/b.txt as missing (it's outside the subset)
    assert!(
        !stdout.contains("beta"),
        "should not report files outside subset, got:\n{}",
        stdout
    );
    // Should NOT report alpha files as missing or leftover (they're unchanged)
    assert!(
        stdout.lines().all(|l| !l.contains("a.txt")),
        "should not flag unchanged files, got:\n{}",
        stdout
    );
}

#[test]
fn compare_subset_path_detects_missing_in_subset() {
    let dir = tmpdir("cmp_subset_missing");
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("sub/a.txt"), b"A").unwrap();
    std::fs::write(dir.join("sub/b.txt"), b"B").unwrap();

    let snap = snap_path("cmp_subset_missing");
    dump_to(&dir, &snap);

    // Remove a file inside the subset
    std::fs::remove_file(dir.join("sub/b.txt")).unwrap();

    let sub = dir.join("sub");
    let output = Command::new(bin())
        .args(["compare", snap.to_str().unwrap(), sub.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout
            .lines()
            .any(|l| l.starts_with('-') && l.contains("b.txt")),
        "expected missing in subset, got:\n{}",
        stdout
    );
    // a.txt should NOT be reported
    assert!(
        !stdout.lines().any(|l| l.contains("a.txt")),
        "should not flag unchanged, got:\n{}",
        stdout
    );
}

// --- compare: multiple live paths ---

/// `fsmeta compare snap dir/alpha dir/beta` walks several live roots and
/// filters the baseline to them. Unchanged trees produce no output.
#[test]
fn compare_multiple_live_paths_no_changes() {
    let dir = tmpdir("cmp_multi_same");
    std::fs::create_dir_all(dir.join("alpha")).unwrap();
    std::fs::create_dir_all(dir.join("beta")).unwrap();
    std::fs::write(dir.join("alpha/a.txt"), b"A").unwrap();
    std::fs::write(dir.join("beta/b.txt"), b"B").unwrap();

    let snap = snap_path("cmp_multi_same");
    dump_to(&dir, &snap);

    let output = Command::new(bin())
        .args([
            "compare",
            snap.to_str().unwrap(),
            dir.join("alpha").to_str().unwrap(),
            dir.join("beta").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.is_empty(),
        "expected no diff across two live roots, got:\n{}",
        stdout
    );
}

/// Changes in each of several live roots are all detected, and unchanged
/// files in either root are not flagged.
#[test]
fn compare_multiple_live_paths_detects_changes() {
    let dir = tmpdir("cmp_multi_changes");
    std::fs::create_dir_all(dir.join("alpha")).unwrap();
    std::fs::create_dir_all(dir.join("beta")).unwrap();
    std::fs::write(dir.join("alpha/a.txt"), b"A").unwrap();
    std::fs::write(dir.join("alpha/a2.txt"), b"A2").unwrap();
    std::fs::write(dir.join("beta/b.txt"), b"B").unwrap();
    std::fs::write(dir.join("beta/b2.txt"), b"B2").unwrap();

    let snap = snap_path("cmp_multi_changes");
    dump_to(&dir, &snap);

    // Modify one file in alpha, remove one in beta, add one in beta
    std::fs::write(dir.join("alpha/a2.txt"), b"A2-changed").unwrap();
    std::fs::remove_file(dir.join("beta/b2.txt")).unwrap();
    std::fs::write(dir.join("beta/b3.txt"), b"B3").unwrap();

    let stdout = compare_out(
        &snap,
        &[
            dir.join("alpha").to_str().unwrap(),
            dir.join("beta").to_str().unwrap(),
        ],
    );

    assert_line_kind(&stdout, ' ', "a2.txt", "a2.txt should be changed");
    assert_line_kind(&stdout, '-', "b2.txt", "b2.txt should be missing");
    assert_line_kind(&stdout, '!', "b3.txt", "b3.txt should be leftover");

    // Unchanged files must not be flagged
    assert!(
        !stdout.lines().any(|l| l.contains("a.txt")),
        "a.txt should not be flagged, got:\n{}",
        stdout
    );
    assert!(
        !stdout.lines().any(|l| l.contains("b.txt")),
        "b.txt should not be flagged, got:\n{}",
        stdout
    );
    assert_not_both_missing_and_leftover(&stdout);
}

/// A nested live root (dir/alpha + dir/alpha/sub) is deduped to the outer
/// root, so behavior matches a single-root compare.
#[test]
fn compare_multiple_live_paths_nested_root_deduped() {
    let dir = tmpdir("cmp_multi_nested");
    std::fs::create_dir_all(dir.join("alpha/sub")).unwrap();
    std::fs::write(dir.join("alpha/a.txt"), b"A").unwrap();
    std::fs::write(dir.join("alpha/sub/s.txt"), b"S").unwrap();

    let snap = snap_path("cmp_multi_nested");
    dump_to(&dir, &snap);

    let output = Command::new(bin())
        .args([
            "compare",
            snap.to_str().unwrap(),
            dir.join("alpha").to_str().unwrap(),
            dir.join("alpha/sub").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.is_empty(),
        "nested live roots should dedupe to one root, got:\n{}",
        stdout
    );
}

// --- compare: invariant tests ---

/// A path must NEVER appear as both `-` (missing) and `!` (leftover) in the
/// same compare output. This would indicate the merge logic is broken.
#[test]
fn compare_no_path_is_both_missing_and_leftover() {
    let dir = tmpdir("cmp_invariant");
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("a.txt"), b"1").unwrap();
    std::fs::write(dir.join("sub/b.txt"), b"2").unwrap();
    std::fs::write(dir.join("sub/c.txt"), b"3").unwrap();

    let snap = snap_path("cmp_invariant");
    dump_to(&dir, &snap);

    // Remove one, add one, modify one
    std::fs::remove_file(dir.join("a.txt")).unwrap();
    std::fs::write(dir.join("sub/d.txt"), b"4").unwrap();
    std::fs::write(dir.join("sub/c.txt"), b"3-changed").unwrap();

    let output = Command::new(bin())
        .args(["compare", snap.to_str().unwrap(), dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();

    // No path may appear as both - and !
    assert_not_both_missing_and_leftover(&stdout);

    // Specific expectations
    assert_line_kind(&stdout, '-', "a.txt", "a.txt should be missing");
    assert_line_kind(&stdout, '!', "d.txt", "d.txt should be leftover");
    assert_line_kind(&stdout, ' ', "c.txt", "c.txt should be changed");
}

/// When comparing a snapshot against itself (no changes), output must be empty.
/// This catches any merge logic that would emit spurious - or ! lines.
#[test]
fn compare_snapshot_vs_itself_is_empty() {
    let dir = tmpdir("cmp_self");
    std::fs::create_dir_all(dir.join("deep/nested/dir")).unwrap();
    std::fs::write(dir.join("root.txt"), b"root").unwrap();
    std::fs::write(dir.join("deep/nested/dir/file.bin"), [0u8; 100]).unwrap();
    std::fs::write(dir.join("deep/nested/empty.txt"), b"").unwrap();

    let snap = snap_path("cmp_self");
    dump_to(&dir, &snap);

    let output = Command::new(bin())
        .args(["compare", snap.to_str().unwrap(), dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "compare failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.is_empty(),
        "comparing snapshot against itself should produce no output, got:\n{}",
        stdout
    );
}

/// Simulate a file that is in the baseline but the live walk cannot reach.
/// It should appear as `-` (missing) but NOT also as `!` (leftover).
#[test]
fn compare_file_in_baseline_but_not_in_live() {
    let dir = tmpdir("cmp_base_only");
    std::fs::write(dir.join("exists.txt"), b"exists").unwrap();
    std::fs::write(dir.join("ghost.txt"), b"ghost").unwrap();

    let snap = snap_path("cmp_base_only");
    dump_to(&dir, &snap);

    // Remove ghost.txt so it's in baseline but not on disk
    std::fs::remove_file(dir.join("ghost.txt")).unwrap();

    let output = Command::new(bin())
        .args(["compare", snap.to_str().unwrap(), dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();

    // ghost.txt should be missing
    assert!(
        stdout
            .lines()
            .any(|l| l.starts_with('-') && l.contains("ghost.txt")),
        "ghost.txt should be missing, got:\n{}",
        stdout
    );
    // ghost.txt must NOT be leftover
    assert!(
        !stdout
            .lines()
            .any(|l| l.starts_with('!') && l.contains("ghost.txt")),
        "ghost.txt must not be leftover, got:\n{}",
        stdout
    );
    // exists.txt should not be flagged
    assert!(
        !stdout.lines().any(|l| l.contains("exists.txt")),
        "exists.txt should not be flagged, got:\n{}",
        stdout
    );
}

/// Compare against a subdirectory of the snapshot: only that subtree should
/// be considered. No spurious missing or leftover for the subset root itself.
#[test]
fn compare_subset_no_spurious_entries() {
    let dir = tmpdir("cmp_subset_spurious");
    std::fs::create_dir_all(dir.join("x")).unwrap();
    std::fs::create_dir_all(dir.join("y")).unwrap();
    std::fs::write(dir.join("x/f1.txt"), b"f1").unwrap();
    std::fs::write(dir.join("y/f2.txt"), b"f2").unwrap();

    let snap = snap_path("cmp_subset_spurious");
    dump_to(&dir, &snap);

    // Compare against the x/ subdirectory only
    let x = dir.join("x");
    let output = Command::new(bin())
        .args(["compare", snap.to_str().unwrap(), x.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "compare failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();

    // f1.txt should NOT be flagged (unchanged)
    assert!(
        !stdout.lines().any(|l| l.contains("f1.txt")),
        "f1.txt should not be flagged, got:\n{}",
        stdout
    );
    // y/ should NOT appear at all
    assert!(
        !stdout.lines().any(|l| l.contains("y/")),
        "y/ should not appear, got:\n{}",
        stdout
    );
}

// --- snapshot ordering: DFS order with directory vs sibling file ---

/// When a directory "journal" and file "journal.conf" are siblings, the
/// snapshot must be in DFS (pre-order) order: the directory and all its
/// descendants come before the sibling file.
#[test]
fn dump_snapshot_order_with_prefix_collision() {
    let dir = tmpdir("prefix_collision");
    // Create: dir/journal/profile and dir/journal.conf
    std::fs::create_dir_all(dir.join("journal")).unwrap();
    std::fs::write(dir.join("journal/profile"), b"data").unwrap();
    std::fs::write(dir.join("journal.conf"), b"file").unwrap();

    let snap = snap_path("prefix_collision");
    dump_to(&dir, &snap);

    // Use `fsmeta list` to get paths in file order
    let out = list(&snap, &[]);
    let paths: Vec<&str> = out.lines().collect();

    // In DFS order, journal and its contents come before journal.conf
    let journal_dir = paths.iter().position(|p| p.ends_with("/journal"));
    let journal_profile = paths.iter().position(|p| p.ends_with("journal/profile"));
    let journal_conf = paths.iter().position(|p| p.ends_with("journal.conf"));

    assert!(journal_dir.is_some(), "journal dir not found in list");
    assert!(
        journal_profile.is_some(),
        "journal/profile not found in list"
    );
    assert!(journal_conf.is_some(), "journal.conf not found in list");

    // DFS: dir < dir/child < sibling_file
    let (dir_pos, profile_pos, conf_pos) = (
        journal_dir.unwrap(),
        journal_profile.unwrap(),
        journal_conf.unwrap(),
    );
    assert!(
        dir_pos < profile_pos && profile_pos < conf_pos,
        "DFS order violated: journal({}) profile({}) journal.conf({})",
        dir_pos,
        profile_pos,
        conf_pos
    );
}

// --- lsattr (inode flags via FS_IOC_GETFLAGS) ---

/// Regression test for the lsattr feature: flags set with chattr must be
/// captured through FS_IOC_GETFLAGS. Requires passwordless sudo and a
/// filesystem that supports inode flags; skips otherwise.
#[test]
fn lsattr_flags_are_captured() {
    let dir = tmpdir("lsattr");
    let f = dir.join("flags.txt");

    // chattr +i/+a need CAP_LINUX_IMMUTABLE; try passwordless sudo and skip
    // the test when it is unavailable.
    let chattr = |args: &[&str]| {
        Command::new("sudo")
            .args(["-n", "chattr"])
            .args(args)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };

    // Clear leftovers from a previous failed run: an immutable file resists
    // directory cleanup, which would break later runs.
    let _ = chattr(&["-ia", f.to_str().unwrap()]);
    let _ = std::fs::remove_file(&f);
    std::fs::write(&f, b"x").unwrap();
    if !chattr(&["+ia", f.to_str().unwrap()]) {
        eprintln!("skipping lsattr test: chattr unavailable");
        return;
    }

    let snap = snap_path("lsattr");
    dump_to(&dir, &snap);
    let out = show(&snap, &f);
    assert!(
        out.contains("Attrs:   ai"),
        "flags not captured (expected 'ai'):\n{out}"
    );

    assert!(
        chattr(&["-ia", f.to_str().unwrap()]),
        "failed to clear inode flags"
    );
}

// --- broken pipe ---

/// `fsmeta dump | head` (or any consumer that closes the pipe early) must
/// not report an error: once stdout closes, writes hit EPIPE and the
/// process exits quietly.
#[test]
fn dump_exits_zero_on_broken_pipe() {
    let dir = tmpdir("epipe");
    // Enough records that the output cannot fit in the pipe buffer.
    for i in 0..2000 {
        std::fs::write(dir.join(format!("f{i:04}")), vec![0u8; 64]).unwrap();
    }
    let mut child = Command::new(bin())
        .args(["dump", dir.to_str().unwrap()])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // Close the read end before the writer can finish.
    drop(child.stdout.take());
    let status = child.wait().unwrap();
    assert!(
        status.success(),
        "dump should exit 0 when stdout closes early"
    );
}

/// Same for `diff`, whose output goes through println! (the panic hook
/// turns the resulting BrokenPipe panic into a silent exit).
#[test]
fn diff_exits_zero_on_broken_pipe() {
    let dir = tmpdir("epipe_diff");
    let empty = tmpdir("epipe_diff_empty");
    for i in 0..2000 {
        std::fs::write(dir.join(format!("f{i:04}")), b"x").unwrap();
    }
    let snap_a = snap_path("epipe_diff_a");
    let snap_b = snap_path("epipe_diff_b");
    dump_to(&empty, &snap_a);
    dump_to(&dir, &snap_b);

    let mut child = Command::new(bin())
        .args(["diff", snap_a.to_str().unwrap(), snap_b.to_str().unwrap()])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let status = child.wait().unwrap();
    assert!(
        status.success(),
        "diff should exit 0 when stdout closes early"
    );
}

// --- xattrs ---

/// Set an xattr via python3 (setfattr may not be installed); returns
/// false when xattrs are unavailable, so the test can skip.
fn set_xattr(path: &std::path::Path, name: &str, value_hex: &str) -> bool {
    let script = "import os,sys; os.setxattr(sys.argv[1].encode(), sys.argv[2].encode(), bytes.fromhex(sys.argv[3]))";
    Command::new("python3")
        .args([script, path.to_str().unwrap(), name, value_hex])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[test]
fn xattrs_and_empty_values_are_captured() {
    let dir = tmpdir("xattr_cap");
    let f = dir.join("f.txt");
    std::fs::write(&f, b"x").unwrap();
    // "hello", plus an empty value (previously dropped by the reader)
    if !set_xattr(&f, "user.fsmeta_test", "68656c6c6f") || !set_xattr(&f, "user.fsmeta_empty", "") {
        eprintln!("skipping xattr test: setxattr unavailable");
        return;
    }
    let snap = snap_path("xattr_cap");
    dump_to(&dir, &snap);
    let out = show(&snap, &f);
    assert!(out.contains("user.fsmeta_test"), "xattr missing:\n{out}");
    assert!(out.contains("hello"), "xattr value missing:\n{out}");
    assert!(
        out.contains("user.fsmeta_empty"),
        "empty xattr missing:\n{out}"
    );
}

// --- list/show path semantics ---

/// `--grep` must match component-wise: prefix /a/b matches /a/b and
/// /a/b/c but not /a/bc.
#[test]
fn list_grep_respects_component_boundaries() {
    let dir = tmpdir("grep_boundary");
    std::fs::create_dir_all(dir.join("etc")).unwrap();
    std::fs::create_dir_all(dir.join("etc2")).unwrap();
    std::fs::write(dir.join("etc/f"), b"x").unwrap();
    std::fs::write(dir.join("etc2/f"), b"y").unwrap();
    std::fs::write(dir.join("etc.conf"), b"z").unwrap();

    let snap = snap_path("grep_boundary");
    dump_to(&dir, &snap);

    // The dir itself, its contents: matched. Siblings with a shared
    // textual prefix: not matched. Compare whole lines, since "etc" is a
    // substring of "etc2".
    let etc = dir.join("etc");
    let out = list(&snap, &["--grep", etc.to_str().unwrap()]);
    let paths: Vec<&str> = out.lines().collect();
    let etc_s = etc.to_string_lossy().into_owned();
    let etc_f_s = etc.join("f").to_string_lossy().into_owned();
    let etc2_s = dir.join("etc2").to_string_lossy().into_owned();
    let etc_conf_s = dir.join("etc.conf").to_string_lossy().into_owned();
    assert!(paths.contains(&etc_s.as_str()), "etc missing: {out}");
    assert!(paths.contains(&etc_f_s.as_str()), "etc/f missing: {out}");
    assert!(!paths.contains(&etc2_s.as_str()), "etc2 leaked: {out}");
    assert!(
        !paths.contains(&etc_conf_s.as_str()),
        "etc.conf leaked: {out}"
    );
}

/// `show` normalizes the query path the same way dump records it:
/// trailing slashes and `.` components must not defeat the lookup.
#[test]
fn show_normalizes_query_path() {
    let dir = tmpdir("show_norm");
    let f = dir.join("f.txt");
    std::fs::write(&f, b"x").unwrap();

    let snap = snap_path("show_norm");
    dump_to(&dir, &snap);

    let s = snap.to_str().unwrap();
    // trailing slash on the query
    let out = Command::new(bin())
        .args(["show", s, &format!("{}/", f.to_string_lossy())])
        .output()
        .unwrap();
    assert!(out.status.success(), "trailing slash query failed");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("Path:"),
        "no record printed"
    );

    // dot component: <dir>/./f.txt
    let out = Command::new(bin())
        .args([
            "show",
            s,
            &format!(
                "{}/./{}",
                dir.to_string_lossy(),
                f.file_name().unwrap().to_string_lossy()
            ),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "dot-component query failed");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("Path:"),
        "no record printed"
    );
}

/// `show` exits non-zero when the path is not in the snapshot.
#[test]
fn show_missing_path_exits_nonzero() {
    let dir = tmpdir("show_missing");
    std::fs::write(dir.join("f.txt"), b"x").unwrap();
    let snap = snap_path("show_missing");
    dump_to(&dir, &snap);

    let out = Command::new(bin())
        .args([
            "show",
            snap.to_str().unwrap(),
            dir.join("nope.txt").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out.status.success(), "show must fail for a missing path");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("not found"), "unhelpful stderr: {err}");
}

/// Stdin paths keep leading/trailing spaces: they are legal in
/// filenames, and trimming them would silently drop the record.
#[test]
fn dump_stdin_preserves_spaces_in_paths() {
    let dir = tmpdir("stdin_ws");
    std::fs::create_dir_all(dir.join("sub dir")).unwrap();
    std::fs::write(dir.join(" x "), b"x").unwrap();
    std::fs::write(dir.join("sub dir/f a"), b"y").unwrap();

    let snap = snap_path("stdin_ws");
    let mut child = Command::new(bin())
        .args(["dump", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().unwrap();
        let input = format!(
            "{}/sub dir/f a\n{}\n\n",
            dir.to_string_lossy(),
            dir.join(" x ").to_string_lossy()
        );
        stdin.write_all(input.as_bytes()).unwrap();
    } // drop stdin → EOF
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    std::fs::write(&snap, output.stdout).unwrap();

    // whitespace-only line was skipped, both real paths were captured
    let out = show(&snap, &dir.join(" x "));
    assert!(out.contains("Path:"), "trailing-space path missing:\n{out}");
    let out = show(&snap, &dir.join("sub dir/f a"));
    assert!(out.contains("Path:"), "interior-space path missing:\n{out}");
}
