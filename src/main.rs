mod checksum;
mod cli;
mod compare;
mod dump;
mod format;
mod record;
mod show;

use anyhow::Result;
use clap::Parser;

use crate::cli::{Cli, Commands};

fn main() {
    // Suppress panic output and exit silently on broken pipe (Unix convention)
    std::panic::set_hook(Box::new(|info| {
        let msg = if let Some(s) = info.payload().downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown panic".to_string()
        };
        if msg.contains("Broken pipe") {
            std::process::exit(0);
        }
        eprintln!("fsmeta: {}", msg);
        std::process::exit(1);
    }));

    if let Err(e) = run() {
        // {:#} prints the whole error chain ("context: source"), so the
        // underlying io error is not hidden behind a generic context.
        eprintln!("fsmeta: {e:#}");
        std::process::exit(1);
    }
}

/// True if the error chain contains a BrokenPipe io::Error.
fn is_broken_pipe(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::BrokenPipe)
    })
}

fn run() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Dump(args) => cmd_dump(&args)?,
        Commands::Compare(args) => cmd_compare(&args)?,
        Commands::Diff(args) => cmd_diff(&args)?,
        Commands::Show(args) => cmd_show(&args)?,
        Commands::List(args) => cmd_list(&args)?,
    }

    Ok(())
}

fn cmd_dump(args: &cli::DumpArgs) -> Result<()> {
    require_piped_stdout()?;
    if args.stdin && !args.paths.is_empty() {
        anyhow::bail!("--stdin reads paths from stdin; do not also pass path arguments");
    }
    if args.paths.is_empty() && !args.stdin {
        anyhow::bail!("pass at least one path to walk, or use --stdin");
    }
    let kept = dump::canon_roots(&args.paths);
    let config = dump::WalkConfig {
        paths: kept,
        excludes: args.exclude.clone(),
        checksum_size_limit: args.checksum_size_limit,
        from_stdin: args.stdin,
        verbose: args.verbose,
    };

    // Stream records directly to stdout, checking DFS order as we go
    let rx = dump::walk_stream(&config)?;
    if let Err(e) = stream_dump_records(&rx) {
        // The consumer closed the pipe early (e.g. `fsmeta dump | head`):
        // exit silently, as Unix tools do.
        if is_broken_pipe(&e) {
            return Ok(());
        }
        return Err(e);
    }
    Ok(())
}

fn require_piped_stdout() -> Result<()> {
    use std::io::IsTerminal;
    if std::io::stdout().is_terminal() {
        anyhow::bail!("stdout is a terminal; pipe output to a file or pipe (e.g. > snapshot.fs or | gzip > snapshot.fs.gz)");
    }
    Ok(())
}

fn stream_dump_records(rx: &std::sync::mpsc::Receiver<crate::record::FileRecord>) -> Result<()> {
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    // Write header before the walk starts so the file is non-zero immediately
    format::write_header(&mut lock)?;

    let mut last_path: Option<String> = None;
    let mut count = 0u64;
    while let Ok(record) = rx.recv() {
        // Check DFS order (O(1): only needs previous path)
        if let Some(ref prev) = last_path {
            if !crate::format::dfs_after(prev, &record.path) {
                eprintln!(
                    "warning: DFS order violated in dump at \"{}\" (previous: \"{}\")",
                    record.path, prev
                );
            }
        }
        last_path = Some(record.path.clone());
        format::write_record(&record, &mut lock)?;
        count += 1;
    }
    format::write_trailer(count, &mut lock)?;

    Ok(())
}

fn cmd_compare(args: &cli::CompareArgs) -> Result<()> {
    let full_baseline = format::read_snapshot(&args.snapshot_a)?;
    let live_roots = dump::canon_roots(&args.live_paths);

    // User excludes apply to BOTH the live walk and the baseline, so
    // excluded subtrees can never appear as "missing" leftovers.
    let excludes = args.exclude.clone();

    // Filter baseline to live roots and excluded subtrees (preserves sort order)
    let baseline = filter_baseline(&full_baseline, &live_roots, &excludes);

    let mut mc = compare::MergeCompare::new(baseline);
    let config = dump::WalkConfig {
        paths: live_roots,
        excludes,
        checksum_size_limit: dump::COMPARE_CHECKSUM_LIMIT,
        from_stdin: false,
        verbose: false,
    };

    // Stream live records (same DFS order as baseline), merge and emit
    let rx = dump::walk_stream(&config)?;
    while let Ok(record) = rx.recv() {
        for line in mc.process(&record, args.verbose) {
            println!("{}", line);
        }
    }
    for line in mc.finish() {
        println!("{}", line);
    }

    Ok(())
}

/// Keep baseline records that are under one of the live roots and not
/// excluded. Preserves snapshot (global DFS) order.
fn filter_baseline(
    full_baseline: &[crate::record::FileRecord],
    live_roots: &[String],
    excludes: &[String],
) -> Vec<crate::record::FileRecord> {
    let full_scope = live_roots.iter().any(|r| r == "/");
    full_baseline
        .iter()
        .filter(|r| {
            let in_scope = full_scope
                || live_roots
                    .iter()
                    .any(|root| r.path == *root || r.path.starts_with(&format!("{root}/")));
            in_scope && !dump::is_excluded(&r.path, excludes)
        })
        .cloned()
        .collect()
}

fn cmd_diff(args: &cli::DiffArgs) -> Result<()> {
    let lines = compare::diff_snapshots(&args.snapshot_a, &args.snapshot_b, args.verbose)?;
    for line in lines {
        println!("{}", line);
    }
    Ok(())
}

fn cmd_show(args: &cli::ShowArgs) -> Result<()> {
    show::show(&args.snapshot, &args.path)?;
    Ok(())
}

fn cmd_list(args: &cli::ListArgs) -> Result<()> {
    let lines = show::list(&args.snapshot, &args.grep, args.count)?;
    for line in lines {
        println!("{}", line);
    }
    Ok(())
}
