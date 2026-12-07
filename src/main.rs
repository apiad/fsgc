mod cargo_cache;
mod discovery;
mod executor;
mod files;
mod metadata_cache;
mod uv_cache;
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
    /// Reclaim additional space, e.g. 10gb, 2GiB or 10% of filesystem capacity
    #[arg(long,value_name="SIZE",value_parser=parse_size)]
    auto: Option<Target>,
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum Target {
    Bytes(u64),
    Percent(u8),
}
impl Target {
    fn bytes(self, capacity: u128) -> io::Result<u64> {
        match self {
            Self::Bytes(n) => Ok(n),
            Self::Percent(p) => u64::try_from(
                capacity / 100 * u128::from(p) + ((capacity % 100) * u128::from(p)).div_ceil(100),
            )
            .map_err(io::Error::other),
        }
    }
}
fn parse_size(s: &str) -> Result<Target, String> {
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    if &s[split..] == "%" {
        return s[..split]
            .parse::<u8>()
            .ok()
            .filter(|n| (1..=100).contains(n))
            .map(Target::Percent)
            .ok_or("expected a whole percentage from 1% to 100%".into());
    }
    let scale: u64 = match s[split..].to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "kb" => 1000,
        "mb" => 1000000,
        "gb" => 1000000000,
        "kib" => 1024,
        "mib" => 1 << 20,
        "gib" => 1 << 30,
        _ => return Err("use B, KB, MB, GB, KiB, MiB, GiB or %".into()),
    };
    s[..split]
        .parse::<u64>()
        .ok()
        .and_then(|v| v.checked_mul(scale))
        .filter(|n| *n > 0)
        .map(Target::Bytes)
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
    venv::candidate(i)
        || cargo_cache::candidate(i)
        || metadata_cache::candidate(i)
        || uv_cache::candidate(i)
        || (i.keeper.is_some() && i.days >= 30 && i.blocks > 0)
}
enum Outcome {
    Removed(u64),
    Kept(String),
}
fn clean(root: &Root, item: &Item, log: &File) -> io::Result<Outcome> {
    let before = root.space()?.bytes();
    let attempt = Attempt {
        audit: log,
        path: &item.path,
        estimated: item.blocks,
        fatal: Cell::new(false),
        committed: Cell::new(false),
    };
    let outcome = if item.kind == "Python environment"
        || cargo_cache::candidate(item)
        || metadata_cache::candidate(item)
        || uv_cache::candidate(item)
    {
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
            Ok(Outcome::Removed(credit))
        }
        Err(e) if attempt.fatal.get() || attempt.committed.get() => Err(e),
        Err(e) => {
            println!("Kept {:?} · {e}", item.path);
            Ok(Outcome::Kept(e.to_string()))
        }
    }
}
fn run(args: Args) -> io::Result<()> {
    let root = Root::open_no_symlinks(&args.root)?;
    let interactive =
        args.auto.is_none() && io::stdin().is_terminal() && io::stdout().is_terminal();
    let audit = args.auto.map(|_| root.lock_volume()).transpose()?;
    let space = root.space()?;
    let capacity = u128::from(space.blocks) * u128::from(space.unit);
    let goal = args.auto.map(|t| t.bytes(capacity)).transpose()?;
    if let Some(target) = goal {
        println!(
            "Scanning {:?} · capacity {capacity} bytes · additional target {target} bytes",
            root.path
        );
    }
    files::ignore_lease_signal();
    let mut items = Vec::new();
    let mut visited = 0;
    let mut credited = 0u64;
    let mut last = Instant::now();
    let mut recent = std::collections::VecDeque::new();
    let mut pending_recovery = false;
    let mut largest = Vec::new();
    let coverage = discovery::scan(&root, |event| {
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
                if let (Some(goal), Some(log)) = (goal, &audit) {
                    for item in batch {
                        let reason = if allowed(&item) {
                            match clean(&root, &item, log)? {
                                Outcome::Removed(n) => {
                                    credited = credited.saturating_add(n);
                                    None
                                }
                                Outcome::Kept(why) => Some(why),
                            }
                        } else {
                            println!(
                                "Review {:?} · {} · {} · {} days · {} allocated bytes",
                                item.path,
                                item.kind,
                                size(item.blocks),
                                item.days,
                                item.blocks
                            );
                            Some(format!("{}: review only", item.kind))
                        };
                        if let Some(why) = reason
                            && item.blocks > 0
                        {
                            largest.push((item.blocks, item.path, why));
                            largest.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                            largest.truncate(5);
                        }
                        if credited >= goal
                            && root.space()?.bytes().saturating_sub(space.bytes())
                                >= u128::from(goal)
                        {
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
    let skipped = coverage.skipped;
    let coverage_note = || {
        if let Some((path, error)) = &coverage.first_error {
            println!("First skipped entry {path:?} · {error}");
        }
    };
    if let Some(goal) = goal {
        let net = root.space()?.bytes().saturating_sub(space.bytes());
        credited = u64::try_from(u128::from(credited).min(net)).unwrap_or(u64::MAX);
        println!(
            "{visited} directories visited · {skipped} entries skipped · {credited} bytes credited"
        );
        coverage_note();
        if credited < goal && !largest.is_empty() {
            println!("Largest retained candidates (allocated bytes before recovery costs)");
            for (bytes, path, reason) in largest {
                println!("  {bytes} bytes · {path:?} · {reason}");
            }
        }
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
        coverage_note();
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
                } else if cargo_cache::candidate(i)
                    || metadata_cache::candidate(i)
                    || uv_cache::candidate(i)
                {
                    "verify build cache and retain archive"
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
