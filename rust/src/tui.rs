use crate::{Args, discovery, files::Root};
use discovery::{Item, Kind};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub type Selection = BTreeMap<PathBuf, (u64, (i64, i64))>;

pub fn bytes(n: u64) -> String {
    for (unit, scale) in [("GiB", 1 << 30), ("MiB", 1 << 20), ("KiB", 1024)] {
        if n >= scale {
            return format!("{:.1} {unit}", n as f64 / scale as f64);
        }
    }
    format!("{n} B")
}

fn label(path: &Path) -> String {
    path.to_string_lossy().escape_debug().to_string()
}

fn heading(out: &mut impl Write, phase: &str, root: &Root) -> io::Result<()> {
    write!(
        out,
        "\x1b[2J\x1b[H\x1b[1;36mfsgc\x1b[0m  /  {phase}\n\n{}\n",
        label(&root.path)
    )
}

fn read_line(prompt: &str) -> io::Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_owned())
}

struct Block<'a> {
    item: &'a Item,
    bytecode: Vec<&'a Item>,
}

fn blocks(items: &[Item], now: i64) -> Vec<Block<'_>> {
    let mut roots = BTreeMap::new();
    for item in items {
        if matches!(&item.kind, Kind::Review(name) if matches!(name.as_str(),
            "Python Virtualenv" | "Node Dependencies" | "Python Bytecode"))
        {
            roots.insert(
                item.path.as_path(),
                Block {
                    item,
                    bytecode: Vec::new(),
                },
            );
        }
    }
    for item in items {
        if matches!(item.kind, Kind::Bytecode)
            && item.eligibility(now).is_ok()
            && let Some(parent) = item
                .path
                .ancestors()
                .skip(1)
                .filter(|p| roots.contains_key(p))
                .last()
        {
            roots.get_mut(parent).unwrap().bytecode.push(item);
        }
    }
    let paths: BTreeSet<_> = roots.keys().copied().collect();
    let mut result: Vec<_> = roots
        .into_values()
        .filter(|block| {
            !block
                .item
                .path
                .ancestors()
                .skip(1)
                .any(|p| paths.contains(p))
        })
        .collect();
    result.sort_by_key(|b| (std::cmp::Reverse(b.item.blocks), &b.item.path));
    result
}

pub fn review(root: &Root, args: &Args, now: i64) -> io::Result<Selection> {
    let mut dirs = 0;
    let mut last = Instant::now();
    let mut quarantine = false;
    let mut out = io::stdout();
    let found = RefCell::new(VecDeque::new());
    let scan = discovery::walk(
        root,
        now,
        args.hints.as_deref(),
        args.download_min_bytes,
        |item| {
            if matches!(item.label(), "Python Virtualenv" | "Node Dependencies") {
                let mut found = found.borrow_mut();
                let path = item.path.strip_prefix(&root.path).unwrap_or(&item.path);
                if found.len() == 4 {
                    found.pop_front();
                }
                found.push_back(label(path));
            }
            Ok(())
        },
        |_| quarantine = true,
        |path| {
            dirs += 1;
            if dirs == 1 || last.elapsed() >= Duration::from_millis(100) {
                last = Instant::now();
                heading(&mut out, "Exploring", root)?;
                for (i, part) in path
                    .strip_prefix(&root.path)
                    .unwrap_or(path)
                    .components()
                    .enumerate()
                {
                    writeln!(
                        out,
                        "{}└─ {}",
                        "  ".repeat(i.min(20)),
                        label(Path::new(part.as_os_str()))
                    )?;
                }
                writeln!(out, "\n{dirs} directories visited")?;
                let found = found.borrow();
                if !found.is_empty() {
                    writeln!(out, "\nDependency blocks found")?;
                    for path in found.iter() {
                        writeln!(out, "  {path}")?;
                    }
                }
                out.flush()?;
            }
            Ok(())
        },
    )?;
    let blocks = blocks(&scan.items, now);
    let mut page = 0;
    loop {
        heading(&mut out, "Review", root)?;
        writeln!(
            out,
            "{dirs} directories visited · {} skipped · {} blocks\n",
            scan.skipped,
            blocks.len()
        )?;
        for (i, block) in blocks.iter().enumerate().skip(page * 6).take(6) {
            let path = block
                .item
                .path
                .strip_prefix(&root.path)
                .unwrap_or(&block.item.path);
            writeln!(
                out,
                "{:>2}  {:>10}  {}",
                i + 1,
                bytes(block.item.blocks),
                label(path)
            )?;
            if block.bytecode.is_empty() {
                writeln!(out, "                 review only")?;
            } else {
                let size = block.bytecode.iter().map(|i| i.blocks).sum();
                writeln!(
                    out,
                    "                 {} to verify · bytecode files: {}",
                    bytes(size),
                    block.bytecode.len()
                )?;
            }
        }
        if quarantine || scan.unranked > 0 || root.path == Path::new("/") {
            writeln!(
                out,
                "\nReview only: recovery pending, ranking incomplete, or scan root is /."
            )?;
            return Ok(Selection::new());
        }
        if blocks.is_empty() {
            return Ok(Selection::new());
        }
        writeln!(
            out,
            "\nPage {} of {} · n/p to browse · Enter to keep all",
            page + 1,
            blocks.len().div_ceil(6)
        )?;
        let line = read_line("Remove reproducible bytecode from which block? ")?;
        match line.as_str() {
            "" | "q" => return Ok(Selection::new()),
            "n" => page = (page + 1).min((blocks.len() - 1) / 6),
            "p" => page = page.saturating_sub(1),
            _ => {
                if let Some(block) = line
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| n.checked_sub(1))
                    .and_then(|i| blocks.get(i))
                    && !block.bytecode.is_empty()
                {
                    writeln!(out, "\nSelected {}", label(&block.item.path))?;
                    if read_line("Verify and remove matching bytecode? [y/N] ")? == "y" {
                        return Ok(block
                            .bytecode
                            .iter()
                            .map(|i| (i.path.clone(), (i.inode, i.change)))
                            .collect());
                    }
                    return Ok(Selection::new());
                }
                writeln!(out, "Choose a numbered block with bytecode to verify.")?;
                read_line("Press Enter to return. ")?;
            }
        }
    }
}
