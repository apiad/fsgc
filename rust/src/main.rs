#[cfg(not(target_os = "linux"))]
compile_error!("Rust fsgc requires Linux");

mod discovery;
mod downloads;
mod executor;
mod files;
mod github;
mod providers;
mod tui;

use clap::Parser;
use discovery::{Item, Kind, Tier};
use executor::{Attempt, Policy};
use files::Root;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, IsTerminal, Write};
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
    /// Override both pressure thresholds with one available-byte boundary (0 disables entry)
    #[arg(long)]
    min_free_bytes: Option<u64>,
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
    let interactive = !args.auto && io::stdin().is_terminal() && io::stdout().is_terminal();
    let chosen = if interactive {
        let root = Root::open_no_symlinks(&args.root)?;
        let selected = tui::review(&root, &args, now)?;
        if selected.is_empty() {
            return print(format_args!("Kept all files."));
        }
        Some(selected)
    } else {
        None
    };
    let writable = interactive || args.auto && !args.dry_run;
    let root = if writable {
        Root::open(args.root.canonicalize()?)?
    } else {
        Root::open_no_symlinks(&args.root)?
    };
    if root
        .path
        .components()
        .any(|component| files::recovery_name(component.as_os_str()))
    {
        return Err(io::Error::other(
            "scan root is within a reserved recovery path",
        ));
    }
    let policy = if interactive {
        Policy::Selected
    } else {
        args.min_free_bytes.map_or(Policy::Percent, Policy::Bytes)
    };
    let initial = root.space()?;
    let audit = if writable && (interactive || initial.deficit(policy, true) > 0) {
        if root.path == std::path::Path::new("/") {
            return Err(io::Error::other(
                "choose a scan directory below / for eviction",
            ));
        }
        Some(root.lock_volume()?)
    } else {
        None
    };
    let initial = if audit.is_some() {
        root.space()?
    } else {
        initial
    };
    let entered = args.auto && initial.deficit(policy, true) > 0;
    let budget_bytes = initial.deficit(policy, false);
    if !interactive {
        print(format_args!(
            "pressure available_bytes={} available_blocks={} total_blocks={} block_bytes={} policy={} entered={entered} target_deficit_bytes={budget_bytes}",
            initial.bytes(),
            initial.available,
            initial.total,
            initial.unit,
            args.min_free_bytes.map_or_else(
                || "enter<10%,stop>=12%".into(),
                |n| format!("byte_override={n}")
            ),
        ))?;
    }
    if writable && !interactive && !entered {
        return print(format_args!(
            "summary skipped_inventory=true evicted=0 reason=free-space target met (entry threshold)"
        ));
    }
    if writable {
        files::ignore_lease_signal();
    }
    let recovery = args
        .download_recovery_root
        .as_deref()
        .map(|directory| downloads::Recovery::open(&root, &args.root, directory, writable));
    let mut quarantines = Vec::new();
    let mut early = BTreeMap::new();
    let mut early_verified = false;

    // Normal review may show one proof during discovery. Automatic runs need
    // complete inventory and fresh proofs in ranked order, including dry runs.
    let mut offline = providers::PublicBudget {
        probes: 0,
        bytes: 0,
    };

    let mut scan = discovery::walk(
        &root,
        now,
        args.hints.as_deref(),
        args.download_min_bytes,
        |item| {
            if interactive {
                return Ok(());
            }
            print(format_args!(
                "candidate tier={:?} provider={:?} elapsed_us={} path={:?}",
                item.tier,
                item.label(),
                start.elapsed().as_micros(),
                item.path
            ))?;
            if !args.auto
                && !early_verified
                && early.len() < 4
                && matches!(item.kind, Kind::Bytecode)
                && item.eligibility(now).is_ok()
                && !early.contains_key(&item.path)
            {
                let proof = providers::inspect(&root, item, now, &mut offline, None);
                if let Ok(proof) = &proof {
                    early_verified = true;
                    print(format_args!(
                        "verified bytes={} elapsed_us={} path={:?} proof={}",
                        proof.bytes,
                        start.elapsed().as_micros(),
                        item.path,
                        proof.detail
                    ))?;
                }
                early.insert(
                    item.path.clone(),
                    ((item.inode, item.change, item.atime, item.mtime), proof),
                );
            }
            Ok(())
        },
        |path| quarantines.push(path),
        |_| Ok(()),
    )?;
    if interactive && !quarantines.is_empty() {
        return Err(io::Error::other(
            "recovery pending; selected cleanup cancelled",
        ));
    }
    if !quarantines.is_empty() {
        let mut unresolved = 0;
        for path in &quarantines {
            let outcome = if audit.is_some() {
                files::recover(&root, path)
            } else {
                Ok("review retained quarantine")
            };
            let detail = match outcome {
                Ok(detail) => detail.to_owned(),
                Err(error) => {
                    unresolved += 1;
                    error.to_string()
                }
            };
            print(format_args!("quarantine path={path:?} outcome={detail:?}"))?;
        }
        if audit.is_some() {
            print(format_args!(
                "summary evicted=0 quarantines={} unresolved={unresolved} remaining_deficit_bytes={} reason=restart recovery only",
                quarantines.len(),
                root.space()?.deficit(policy, false),
            ))?;
            return if unresolved == 0 {
                Ok(())
            } else {
                Err(io::Error::other(
                    "inspect retained quarantines before retrying",
                ))
            };
        }
    }
    if !interactive {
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
    }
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
    let mut planned = 0u128;
    let mut claims = BTreeMap::new();
    let mut planned_claims = BTreeMap::new();
    let selection = scan.unranked == 0 && quarantines.is_empty();
    let mut retained_sources = BTreeSet::new();
    for item in &scan.items {
        if let Some(selected) = &chosen
            && (!matches!(item.kind, Kind::Bytecode)
                || selected.get(&item.path) != Some(&(item.inode, item.change)))
        {
            continue;
        }
        let available = root.space()?;
        if writable && !interactive && available.deficit(policy, false) == 0 {
            break;
        }
        let attempt = audit.as_ref().filter(|_| selection).map(|audit| Attempt {
            policy,
            audit,
            path: &item.path,
            estimated: item.blocks,
            before: Cell::new(None),
            fatal: Cell::new(false),
            committed: Cell::new(false),
        });
        let incremental = discovery::incremental(item, &mut claims);
        let recency = if !item.use_known {
            "unknown".into()
        } else {
            format!("atime={},mtime={}", item.atime, item.mtime)
        };
        let report = |action: &str, detail: &str, model: u64, measurement: &str| {
            print(format_args!(
                "{action} tier={:?} estimated_bytes={} incremental_bytes={incremental} model_bytes={model} use={} path={:?} reason={detail}{measurement}",
                item.tier, item.blocks, recency, item.path
            ))
        };
        let evict_at = attempt.as_ref();
        let mut verified_bytes = None;
        let mut source = None;
        let proof = if retained_sources.contains(&item.path) {
            Err(io::Error::other(
                "retained source of bytecode selected in this run",
            ))
        } else if item.tier == Tier::GitHub {
            let age = providers::github_head_age(&root, &item.path, now);
            github::inspect(&root, item, now, &mut budget, args.git_quiescent, evict_at)
                .map(|detail| format!("{detail}; HEAD age days={age:?}"))
                .map_err(|error| {
                    let tip = (!args.git_quiescent)
                        .then(|| providers::github_review_tip(&root, &item.path, &mut budget))
                        .flatten()
                        .unwrap_or_default();
                    io::Error::other(format!("HEAD age days={age:?}; {error} {tip}"))
                })
        } else if matches!(item.kind, Kind::Download) && item.pinned
            || matches!(item.kind, Kind::Review(_))
        {
            Err(io::Error::other(review_reason(item)))
        } else if args.git_quiescent
            && item
                .path
                .ancestors()
                .skip(1)
                .take_while(|p| p.starts_with(&root.path))
                .any(|p| std::fs::symlink_metadata(p.join(".git")).is_ok())
        {
            Err(io::Error::other(
                "inside Git checkout selected for whole-worktree evaluation",
            ))
        } else {
            let mut already_reported = false;
            let proof = if matches!(item.kind, Kind::Download) {
                match &recovery {
                    Some(Ok(recovery)) if args.dry_run || evict_at.is_some() => {
                        recovery.inspect(&root, item, now, evict_at)
                    }
                    Some(Err(error)) => Err(io::Error::other(format!(
                        "recovery scope unavailable ({error})"
                    ))),
                    _ => Err(io::Error::other(
                        "no eligible protected recovery root; remote origin is suggest-only",
                    )),
                }
            } else if let Some((snapshot, proof)) = early.remove(&item.path)
                && matches!(item.kind, Kind::Bytecode)
                && item.eligibility(now).is_ok()
                && snapshot == (item.inode, item.change, item.atime, item.mtime)
            {
                // Already reported successful proof at the time it ran.
                already_reported = true;
                proof
            } else {
                providers::inspect(&root, item, now, &mut budget, evict_at)
            };
            proof.map(|proof| {
                if !already_reported {
                    verified_bytes = Some(proof.bytes);
                }
                source = proof.source;
                proof.detail
            })
        };
        let before = attempt.as_ref().and_then(|a| a.before.get());
        let after = if attempt.is_some() {
            Some(root.space()?)
        } else {
            None
        };
        let measurement = match (before.or(attempt.as_ref().map(|_| available)), after) {
            (Some(before), Some(after)) => {
                let b = before.bytes();
                let a = after.bytes();
                let delta = if a >= b {
                    format!("+{}", a - b)
                } else {
                    format!("-{}", b - a)
                };
                format!(
                    " available_bytes_before={b} available_bytes_after={a} observed_delta_bytes={delta}"
                )
            }
            _ => String::new(),
        };
        let mut model = 0;
        let (action, detail) = match proof {
            Ok(detail) if before.is_some() => {
                evicted += 1;
                ("evicted", detail)
            }
            Ok(detail) if args.dry_run && entered && selection && planned < budget_bytes => {
                model = discovery::incremental(item, &mut planned_claims);
                planned += u128::from(model);
                (
                    "would-evict",
                    format!("{detail}; estimate only, requires fresh pressure and provider checks"),
                )
            }
            Ok(detail) => {
                let reason = if !selection {
                    "automatic selection disabled"
                } else if args.dry_run && entered {
                    "estimated budget covered"
                } else if args.auto {
                    "entry threshold met"
                } else {
                    "review only"
                };
                ("suggest", format!("{detail}; {reason}"))
            }
            Err(error) if attempt.as_ref().is_some_and(|a| a.committed.get()) => {
                evicted += 1;
                ("evicted-cleanup-error", error.to_string())
            }
            Err(error)
                if attempt
                    .as_ref()
                    .is_some_and(|a| a.fatal.get() && a.before.get().is_some()) =>
            {
                ("interrupted", error.to_string())
            }
            Err(error) => ("suggest", error.to_string()),
        };
        if matches!(action, "evicted" | "would-evict")
            && let Some(source) = source
        {
            retained_sources.insert(source);
        }
        if let Some(attempt) = &attempt {
            attempt.record(format_args!(
                "result decision={action} tier={:?} path={:?} estimated_bytes={} reason={detail:?}{measurement}",
                item.tier, item.path, item.blocks,
            ))?;
        }
        if let Some(bytes) = verified_bytes
            && !interactive
        {
            print(format_args!(
                "verified bytes={bytes} elapsed_us={} path={:?} proof={detail}",
                start.elapsed().as_micros(),
                item.path
            ))?;
        }
        if interactive {
            let path = item.path.strip_prefix(&root.path).unwrap_or(&item.path);
            if action == "evicted" {
                print(format_args!(
                    "Removed {}  {path:?}",
                    tui::bytes(item.blocks)
                ))?;
            } else {
                print(format_args!("{action}  {path:?}  {detail}"))?;
            }
        } else {
            report(action, &detail, model, &measurement)?;
        }
        if attempt.as_ref().is_some_and(|a| a.fatal.get()) {
            return Err(io::Error::other(format!("automatic run stopped: {detail}")));
        }
    }
    let available = root.space()?;
    if let Some(selected) = chosen {
        return print(format_args!(
            "Removed {evicted} of {} selected bytecode files.",
            selected.len()
        ));
    }
    let deficit = if entered {
        available.deficit(policy, false)
    } else {
        0
    };
    print(format_args!(
        "summary candidates={} skipped={} evicted={evicted} available_bytes={} remaining_deficit_bytes={deficit} modeled_allocated_bytes={planned} modeled_deficit_bytes={} elapsed_us={}",
        scan.candidates,
        scan.skipped,
        available.bytes(),
        if args.dry_run && entered {
            budget_bytes.saturating_sub(planned)
        } else {
            0
        },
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
