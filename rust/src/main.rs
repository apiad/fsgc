#[cfg(not(target_os = "linux"))]
compile_error!("Rust fsgc requires Linux");

mod discovery;
mod downloads;
mod files;
mod github;
mod providers;

use clap::Parser;
use discovery::{Item, Kind, Tier};
use files::Root;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Parser)]
#[command(about = "Find recoverable filesystem data and optionally reclaim it under pressure")]
struct Args {
    #[arg(default_value = ".")]
    root: PathBuf,
    /// Prior-run candidate paths, one scan-root-relative path per line
    #[arg(long)]
    hints: Option<PathBuf>,
    /// Evict verified inactive files only below the free-space target
    #[arg(long)]
    auto: bool,
    /// Explain an automatic run without moving or deleting files
    #[arg(long, requires = "auto")]
    dry_run: bool,
    /// Assert exclusive access to linked worktrees and shared Git state during the run
    #[arg(long, requires = "auto")]
    git_quiescent: bool,
    /// Pinned, disjoint directory of same-name retained copies (see Downloads policy)
    #[arg(long, requires = "auto")]
    download_recovery_root: Option<PathBuf>,
    /// Apparent-size floor in Downloads (bytes)
    #[arg(long, default_value_t = 500 * 1024 * 1024,
          value_parser = clap::value_parser!(u64).range(1..))]
    download_min_bytes: u64,
    /// Available bytes target for the filesystem containing ROOT
    #[arg(long, default_value_t = 5 * 1024 * 1024 * 1024)]
    min_free_bytes: u64,
    /// Maximum anonymous origin probes per run
    #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u64).range(0..=16))]
    remote_probes: u64,
    /// Total artifact body bytes reserved for anonymous public proofs per run
    #[arg(long, default_value_t = 16 * 1024 * 1024,
          value_parser = clap::value_parser!(u64).range(0..=1_073_741_824))]
    remote_bytes: u64,
}

fn print(line: std::fmt::Arguments<'_>) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{line}")?;
    out.flush()
}

fn review_reason(item: &Item) -> String {
    if item.pinned {
        return "pinned".into();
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
    if writable || args.download_recovery_root.is_some() {
        files::ignore_lease_signal();
    }
    let recovery = args
        .download_recovery_root
        .as_deref()
        .map(|directory| downloads::Recovery::open(&root, &args.root, directory));
    let initial = root.free()?;
    print(format_args!(
        "pressure available_bytes={initial} target_bytes={} below_target={}",
        args.min_free_bytes,
        initial < args.min_free_bytes
    ))?;

    let mut scan = discovery::walk(
        &root,
        now,
        args.hints.as_deref(),
        args.download_min_bytes,
        |item| {
            print(format_args!(
                "candidate tier={:?} provider={:?} elapsed_us={} path={:?}",
                item.tier,
                item.label(),
                start.elapsed().as_micros(),
                item.path
            ))
        },
    )?;
    print(format_args!(
        "discovery candidates={} skipped={} mount_boundaries={} unranked={} shared_limit={} hints_rejected={} hints_limited={}",
        scan.candidates,
        scan.skipped,
        scan.mounts,
        scan.unranked,
        scan.shared_limit,
        scan.hints_rejected,
        scan.hints_limited
    ))?;
    scan.items.sort_unstable_by(|a, b| {
        a.rank(now)
            .cmp(&b.rank(now))
            .then_with(|| a.path.cmp(&b.path))
    });

    let mut budget = providers::PublicBudget {
        probes: if args.auto {
            args.remote_probes as usize
        } else {
            0
        },
        bytes: args.remote_bytes,
    };
    let mut evicted = 0;
    let mut claims = BTreeMap::new();
    for item in &scan.items {
        let available = root.free()?;
        let pressure = available < args.min_free_bytes;
        let selection = scan.unranked == 0;
        let evict_at = (writable && pressure && selection).then_some(args.min_free_bytes);
        let incremental = discovery::incremental(item, &mut claims);
        let recency = if !item.use_known {
            "unknown".into()
        } else {
            format!("atime={},mtime={}", item.atime, item.mtime)
        };
        let report = |action: &str, detail: &str| {
            print(format_args!(
                "{action} tier={:?} estimated_bytes={} incremental_bytes={incremental} use={} path={:?} reason={detail}",
                item.tier, item.blocks, recency, item.path
            ))
        };
        if item.tier == Tier::GitHub {
            let age = providers::github_head_age(&root, &item.path, now);
            match github::inspect(&root, item, now, &mut budget, args.git_quiescent, evict_at) {
                Ok(detail) => {
                    let action = if evict_at.is_some() {
                        evicted += 1;
                        "evicted"
                    } else if args.dry_run && pressure && selection {
                        "would-evict"
                    } else {
                        "suggest"
                    };
                    report(action, &format!("{detail}; HEAD age days={age:?}"))?;
                }
                Err(error) => {
                    let tip = (!args.git_quiescent)
                        .then(|| providers::github_review_tip(&root, &item.path, &mut budget))
                        .flatten();
                    let mut reason = format!("HEAD age days={age:?}; {error}");
                    if let Some(tip) = tip {
                        reason.push_str("; ");
                        reason.push_str(&tip);
                    }
                    report("suggest", &reason)?;
                }
            }
            continue;
        }
        if matches!(item.kind, Kind::Download) && item.pinned
            || matches!(item.kind, Kind::Review(_))
        {
            report("suggest", &review_reason(item))?;
            continue;
        }
        if args.git_quiescent
            && item
                .path
                .ancestors()
                .skip(1)
                .take_while(|p| p.starts_with(&root.path))
                .any(|p| std::fs::symlink_metadata(p.join(".git")).is_ok())
        {
            report(
                "suggest",
                "inside Git checkout selected for whole-worktree evaluation",
            )?;
            continue;
        }
        let proof = if matches!(item.kind, Kind::Download) {
            match &recovery {
                Some(Ok(recovery)) if args.dry_run || evict_at.is_some() => {
                    recovery.inspect(&root, item, now, evict_at)
                }
                Some(Err(error)) => Err(io::Error::other(format!(
                    "recovery scope unavailable ({error})"
                ))),
                _ => {
                    let reason = if recovery.is_none() {
                        "no protected recovery root; remote origin is suggest-only"
                    } else if !selection {
                        "ranked candidate limit reached, automatic selection disabled"
                    } else {
                        "free-space target met"
                    };
                    Err(io::Error::other(reason))
                }
            }
        } else {
            providers::inspect(&root, item, now, &mut budget, evict_at)
        };
        match proof {
            Ok(proof) => {
                print(format_args!(
                    "verified bytes={} elapsed_us={} path={:?} proof={}",
                    proof.bytes,
                    start.elapsed().as_micros(),
                    item.path,
                    proof.detail
                ))?;
                if evict_at.is_some() {
                    evicted += 1;
                    let after = root.free()?;
                    report(
                        "evicted",
                        &format!("{}; available_bytes_after={after}", proof.detail),
                    )?;
                } else {
                    let action = if args.dry_run && pressure && selection {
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
                                "; eviction requires fresh pin and pressure checks and file leases"
                            } else if !selection {
                                "; ranked candidate limit reached, automatic selection disabled"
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
        scan.candidates,
        scan.skipped,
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
