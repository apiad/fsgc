use std::path::PathBuf;
use std::time::Duration;
use std::thread;
use clap::Parser;

mod scanner;
use scanner::{ScanSnapshot, Scanner, Signature, CandidateEntry, FinalResult};

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Root path to scan
    #[arg(default_value = ".")]
    root_path: PathBuf,

    /// Signatures as a JSON string
    #[arg(short, long)]
    signatures: Option<String>,
}

fn main() {
    let args = Args::parse();

    let signatures: Vec<Signature> = if let Some(sig_json) = args.signatures {
        serde_json::from_str(&sig_json).unwrap_or_else(|e| {
            eprintln!("Error parsing signatures: {}", e);
            Vec::new()
        })
    } else {
        Vec::new()
    };

    let scanner = Scanner::new(args.root_path, signatures);
    let root_node = scanner.root.clone();

    let mut iteration_count = 0;
    let max_iterations = 100;
    let snapshot_interval = 10;

    loop {
        if iteration_count >= max_iterations {
            break;
        }

        scanner.mcts_iteration(root_node.clone());
        
        let current_size = *root_node.size.read();

        if iteration_count % snapshot_interval == 0 {
            let candidates_count = scanner.path_to_node.iter()
                .filter(|entry| entry.value().signature.read().is_some())
                .count();
            let snapshot = ScanSnapshot {
                scanned_count: iteration_count,
                candidates_count,
                status: "scanning".to_string(),
                root_size: current_size,
            };
            println!("{}", serde_json::to_string(&snapshot).unwrap());
        }

        iteration_count += 1;
        thread::sleep(Duration::from_millis(10));
    }

    let final_candidates: Vec<CandidateEntry> = scanner.path_to_node.iter()
        .filter_map(|entry| {
            let node = entry.value();
            let sig = node.signature.read();
            if let Some(s) = &*sig {
                Some(CandidateEntry {
                    path: node.path.clone(),
                    size: *node.size.read(),
                    score: s.priority,
                    signature_name: s.name.clone(),
                })
            } else {
                None
            }
        })
        .collect();

    let final_snapshot = ScanSnapshot {
        scanned_count: iteration_count,
        candidates_count: final_candidates.len(),
        status: "finished".to_string(),
        root_size: *root_node.size.read(),
    };
    println!("{}", serde_json::to_string(&final_snapshot).unwrap());

    let final_result = FinalResult { candidates: final_candidates };
    println!("{}", serde_json::to_string(&final_result).unwrap());
}

