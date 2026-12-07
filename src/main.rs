mod discovery;
mod executor;
mod files;
mod venv;
mod venv_archive;
use clap::Parser;
use discovery::{Event, Item};
use executor::Attempt;
use files::Root;
use std::{
    cell::Cell,
    fs::File,
    io::{self, IsTerminal, Write},
    path::PathBuf,
    time::{Duration, Instant},
};

#[derive(Parser)]
#[command(
    version,
    about = "Find large recoverable blocks on one local filesystem"
)]
struct Args {
    #[arg(default_value = ".")]
    root: PathBuf,
    /// Reclaim an additional amount, e.g. 10gb or 2GiB
    #[arg(long,value_name="SIZE",value_parser=parse_size)]
    auto: Option<u64>,
}
fn parse_size(s: &str) -> Result<u64, String> {
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let scale: u64 = match s[split..].to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "kb" => 1000,
        "mb" => 1000000,
        "gb" => 1000000000,
        "kib" => 1024,
        "mib" => 1 << 20,
        "gib" => 1 << 30,
        _ => return Err("use B, KB, MB, GB, KiB, MiB or GiB".into()),
    };
    s[..split]
        .parse::<u64>()
        .ok()
        .and_then(|v| v.checked_mul(scale))
        .filter(|n| *n > 0)
        .ok_or("expected a positive whole size".into())
}
fn size(n: u64) -> String {
    for (unit, divisor) in [("GiB", 1 << 30), ("MiB", 1 << 20), ("KiB", 1024)] {
        if n >= divisor {
            return format!("{:.1} {unit}", n as f64 / divisor as f64);
        }
    }
    format!("{n} B")
}
fn allowed(i: &Item) -> bool {
    venv::candidate(i) || (i.keeper.is_some() && i.days >= 30 && i.blocks > 0)
}
fn clean(root: &Root, item: &Item, log: &File) -> io::Result<u64> {
    let before = root.space()?.bytes();
    let attempt = Attempt {
        audit: log,
        path: &item.path,
        estimated: item.blocks,
        fatal: Cell::new(false),
        committed: Cell::new(false),
    };
    let outcome = if item.kind == "Python environment" {
        println!(
            "Checking {:?} · {} days × {} · score {}",
            item.path,
            item.days,
            size(item.blocks),
            item.score()
        );
        venv_archive::clean(root, item, &attempt)
    } else {
        executor::remove_copy(root, item, &attempt).map(|()| item.keeper.clone().unwrap())
    };
    let after = root.space()?.bytes();
    match outcome {
        Ok(retained) => {
            let credit = after.saturating_sub(before).min(u128::from(item.blocks)) as u64;
            attempt.record(format_args!(
                "removed {:?} retained {:?} observed_credit={credit}",
                item.path, retained
            ))?;
            println!(
                "Removed {:?} · retained {:?} · measured {}",
                item.path,
                retained,
                size(credit)
            );
            Ok(credit)
        }
        Err(e) if attempt.fatal.get() || attempt.committed.get() => Err(e),
        Err(e) => {
            println!("Kept {:?} · {e}", item.path);
            Ok(0)
        }
    }
}
fn run(args: Args) -> io::Result<()> {
    let root = Root::open_no_symlinks(&args.root)?;
    let interactive =
        args.auto.is_none() && io::stdin().is_terminal() && io::stdout().is_terminal();
    let audit = args.auto.map(|_| root.lock_volume()).transpose()?;
    files::ignore_lease_signal();
    let mut items = Vec::new();
    let mut visited = 0;
    let mut credited = 0u64;
    let mut last = Instant::now();
    let mut recent = std::collections::VecDeque::new();
    let mut pending_recovery = false;
    let skipped = discovery::scan(&root, |event| {
        match event {
            Event::Visit(path) => {
                visited += 1;
                if interactive && (visited == 1 || last.elapsed() >= Duration::from_millis(100)) {
                    last = Instant::now();
                    print!(
                        "\x1b[2J\x1b[H\x1b[1;36mfsgc\x1b[0m  /  Exploring\n\n{:?}\n",
                        root.path
                    );
                    for (n, part) in path
                        .strip_prefix(&root.path)
                        .unwrap_or(path)
                        .components()
                        .take(12)
                        .enumerate()
                    {
                        println!("{}└─ {:?}", "  ".repeat(n), part.as_os_str());
                    }
                    println!("\n{visited} directories visited");
                    for found in &recent {
                        println!("  {found}");
                    }
                    io::stdout().flush()?;
                }
            }
            Event::Found(path, kind) => {
                let line = format!("{kind}  {path:?} · measuring");
                if interactive {
                    if recent.len() == 4 {
                        recent.pop_front();
                    }
                    recent.push_back(line);
                } else {
                    println!("{line}");
                }
            }
            Event::Recovery(path) => {
                if let Some(log) = &audit {
                    let state = files::recover(&root, &path)?;
                    writeln!(&*log, "recovery {path:?} {state}")?;
                    log.sync_all()?;
                } else {
                    pending_recovery = true;
                    println!("Recovery record {path:?}");
                }
            }
            Event::Batch(batch) => {
                if let (Some(goal), Some(log)) = (args.auto, &audit) {
                    for item in batch {
                        if allowed(&item) {
                            credited = credited.saturating_add(clean(&root, &item, log)?);
                        } else {
                            println!("Review {:?} · {}", item.path, size(item.blocks));
                        }
                        if credited >= goal {
                            return Ok(true);
                        }
                    }
                } else {
                    items.extend(batch);
                }
            }
        }
        Ok(false)
    })?;
    if let Some(goal) = args.auto {
        println!(
            "Requested {} · measured {} · remaining {} ({} bytes)",
            size(goal),
            size(credited),
            size(goal.saturating_sub(credited)),
            goal.saturating_sub(credited)
        );
    } else {
        items.sort_by_key(|i| std::cmp::Reverse(i.score()));
        if interactive {
            print!("\x1b[2J\x1b[H");
        }
        println!("fsgc  /  Review\n{visited} directories · {skipped} skipped");
        for (n, i) in items.iter().enumerate() {
            println!(
                "{:>3}  {:>10}  {}  {:?}  · {} days · {}",
                n + 1,
                size(i.blocks),
                i.kind,
                i.path.strip_prefix(&root.path).unwrap_or(&i.path),
                i.days,
                if venv::candidate(i) {
                    "verify offline environment"
                } else if allowed(i) {
                    "verify local copy"
                } else {
                    "review only"
                }
            );
        }
        if interactive && !pending_recovery && items.iter().any(allowed) {
            print!("\nVerify and remove candidate number (Enter keeps all): ");
            io::stdout().flush()?;
            let mut answer = String::new();
            io::stdin().read_line(&mut answer)?;
            if let Some(item) = answer
                .trim()
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|n| items.get(n))
                .filter(|i| allowed(i))
            {
                let log = root.lock_volume()?;
                clean(&root, item, &log)?;
            } else {
                println!("Kept all files.");
            }
        }
    }
    Ok(())
}
fn main() -> std::process::ExitCode {
    match run(Args::parse()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("fsgc: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}
