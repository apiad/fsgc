use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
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
    let (tx, rx) = mpsc::channel();

    ctrlc::set_handler(move || tx.send(()).expect("Could not send signal on channel."))
        .expect("Error setting Ctrl-C handler");

    let signatures: Vec<Signature> = if let Some(sig_json) = args.signatures {
        serde_json::from_str(&sig_json).unwrap_or_else(|e| {
            eprintln!("Error parsing signatures: {}", e);
            Vec::new()
        })
    } else {
        Vec::new()
    };

    let scanner = Arc::new(Scanner::new(args.root_path, signatures));
    let scanner_thread = scanner.clone();

    let scan_handle = thread::spawn(move || {
        let root_node = scanner_thread.root.clone();
        let mut iteration_count = 0;
        let snapshot_interval = 100;

        loop {
            if *scanner_thread.root.is_fully_explored.read() {
                break;
            }

            scanner_thread.mcts_iteration(root_node.clone());

            if iteration_count % snapshot_interval == 0 {
                let current_size = *root_node.size.read();
                let candidates_count = scanner_thread.path_to_node.iter()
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
            thread::sleep(Duration::from_millis(1));
        }
        iteration_count // Return the final count
    });

    // Wait for signal or for the scan to complete
    let final_iteration_count = rx.recv().map(|_| {
        // Signal received, we need to get the iteration count.
        // This is a simplification; a more robust solution would share the count.
        // For now, we'll just indicate it was interrupted.
        0 // Indicates interruption
    }).unwrap_or_else(|_| {
        scan_handle.join().unwrap_or(0)
    });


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
        scanned_count: final_iteration_count,
        candidates_count: final_candidates.len(),
        status: "finished".to_string(),
        root_size: *scanner.root.size.read(),
    };
    println!("{}", serde_json::to_string(&final_snapshot).unwrap());

    let final_result = FinalResult { candidates: final_candidates };
    println!("{}", serde_json::to_string(&final_result).unwrap());
}

