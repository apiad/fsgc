#[cfg(not(target_os = "linux"))]
compile_error!("Rust fsgc requires Linux");

mod discovery;
mod files;
mod providers;

use clap::Parser;
use discovery::{Item, Kind, Tier};
use files::Root;
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Parser)]
#[command(about = "Find recoverable filesystem data and optionally reclaim it under pressure")]
struct Args {
    #[arg(default_value = ".")]
    root: PathBuf,
    /// Evict verified inactive files only below the free-space target
    #[arg(long)]
    auto: bool,
    /// Explain an automatic run without moving or deleting files
    #[arg(long, requires = "auto")]
    dry_run: bool,
    /// Available bytes target for the filesystem containing ROOT
    #[arg(long, default_value_t = 5 * 1024 * 1024 * 1024)]
    min_free_bytes: u64,
    /// Maximum anonymous public archive fetches per run
    #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u64).range(0..=16))]
    remote_probes: u64,
}

fn print(line: std::fmt::Arguments<'_>) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{line}")?;
    out.flush()
}

fn review_reason(item: &Item, now: i64, budget: &mut usize) -> String {
    if item.pinned {
        return "pinned".into();
    }
    if item.tier == Tier::GitHub {
        let age = std::fs::symlink_metadata(item.path.join(".git/HEAD"))
            .ok()
            .filter(|m| m.is_file())
            .map(|m| {
                use std::os::unix::fs::MetadataExt;
                now.saturating_sub(m.mtime()) / 86400
            });
        let evidence = providers::github_evidence(&item.path, budget);
        return format!("HEAD age days={age:?}; {evidence}");
    }
    if item.tier == Tier::Downloads {
        return "no trusted byte-for-byte recovery source".into();
    }
    "provider has no eviction proof; recovery not established".into()
}

fn run(args: Args) -> io::Result<()> {
    let start = Instant::now();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs() as i64;
    let root = Root::open(args.root.canonicalize()?)?;
    let writable = args.auto && !args.dry_run;
    if writable && root.path == std::path::Path::new("/") {
        return Err(io::Error::other(
            "choose a scan directory below / for eviction",
        ));
    }
    if writable {
        files::ignore_lease_signal();
    }
    let initial = root.free()?;
    print(format_args!(
        "pressure available_bytes={initial} target_bytes={} below_target={}",
        args.min_free_bytes,
        initial < args.min_free_bytes
    ))?;

    let mut items = Vec::new();
    let mut output = Ok(());
    let mut early_attempts = 0;
    let mut early_proof = None;
    let skipped = discovery::walk(
        &root,
        now,
        |item| {
            if output.is_err() {
                return;
            }
            output = print(format_args!(
                "candidate tier={:?} provider={:?} elapsed_us={} path={:?}",
                item.tier,
                item.label(),
                start.elapsed().as_micros(),
                item.path
            ));
            // Stream an early local proof, then finish the cheap walk before ranked verification.
            if early_proof.is_none()
                && early_attempts < 8
                && matches!(item.kind, Kind::Bytecode)
                && item.eligibility(now).is_ok()
                && output.is_ok()
            {
                early_attempts += 1;
                if let Ok(proof) = providers::inspect(&root, item, now, &mut 0, None) {
                    output = print(format_args!(
                        "verified bytes={} elapsed_us={} path={:?} proof={}",
                        proof.bytes,
                        start.elapsed().as_micros(),
                        item.path,
                        proof.detail
                    ));
                    early_proof = Some(item.path.clone());
                }
            }
        },
        |item| items.push(item),
    )?;
    output?;
    items.sort_unstable_by(|a, b| {
        a.rank(now)
            .cmp(&b.rank(now))
            .then_with(|| a.path.cmp(&b.path))
    });

    let mut budget = if args.auto {
        args.remote_probes as usize
    } else {
        0
    };
    let mut evicted = 0;
    for item in &items {
        let available = root.free()?;
        let pressure = available < args.min_free_bytes;
        let evict_at = (writable && pressure).then_some(args.min_free_bytes);
        let recency = if item.atime <= 0 || item.mtime <= 0 {
            "unknown".into()
        } else {
            format!("atime={},mtime={}", item.atime, item.mtime)
        };
        let report = |action: &str, detail: &str| {
            print(format_args!(
                "{action} tier={:?} estimated_bytes={} use={} path={:?} reason={detail}",
                item.tier, item.blocks, recency, item.path
            ))
        };
        if matches!(item.kind, Kind::Review(_)) {
            report("suggest", &review_reason(item, now, &mut budget))?;
            continue;
        }
        let proof = providers::inspect(&root, item, now, &mut budget, evict_at);
        match proof {
            Ok(proof) => {
                if early_proof.as_ref() != Some(&item.path) {
                    print(format_args!(
                        "verified bytes={} elapsed_us={} path={:?} proof={}",
                        proof.bytes,
                        start.elapsed().as_micros(),
                        item.path,
                        proof.detail
                    ))?;
                }
                if evict_at.is_some() {
                    evicted += 1;
                    let after = root.free()?;
                    report(
                        "evicted",
                        &format!("{}; available_bytes_after={after}", proof.detail),
                    )?;
                } else {
                    let action = if args.dry_run && pressure {
                        "would-evict"
                    } else {
                        "suggest"
                    };
                    report(
                        action,
                        &format!(
                            "{}; verified_bytes={} elapsed_us={}{}",
                            proof.detail,
                            proof.bytes,
                            start.elapsed().as_micros(),
                            if action == "would-evict" {
                                "; lease, pin and pressure checked again before eviction"
                            } else if args.auto {
                                "; free-space target met"
                            } else {
                                ""
                            }
                        ),
                    )?;
                }
            }
            Err(error) => report("suggest", &error.to_string())?,
        }
    }
    let available = root.free()?;
    print(format_args!(
        "summary candidates={} skipped={} evicted={evicted} available_bytes={available} elapsed_us={}",
        items.len(),
        skipped,
        start.elapsed().as_micros()
    ))
}

fn main() -> std::process::ExitCode {
    if let Err(error) = run(Args::parse()) {
        if error.kind() == io::ErrorKind::BrokenPipe {
            return std::process::ExitCode::SUCCESS;
        }
        eprintln!("fsgc: {error}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}
