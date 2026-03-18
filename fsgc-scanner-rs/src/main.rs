use dashmap::DashMap;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use std::thread;
use std::env;

mod scanner;
use scanner::{DirectoryNode, ScanSnapshot, Scanner, Signature}; // Import Signature from scanner module

// Removed duplicate ScanSnapshot struct definition from here

fn main() {
    let root_path_str = env::args().nth(1).unwrap_or_else(|| ".".to_string());
    let root_path = PathBuf::from(root_path_str);

    // Load signatures from scanner module (or a placeholder for now)
    let signatures: Vec<Signature> = Vec::new(); // Placeholder

    let scanner = Scanner::new(root_path, signatures);
    let root_node = scanner.root.clone();

    let mut iteration_count = 0;
    let max_iterations = 100; // Arbitrary limit for this basic loop
    let snapshot_interval = 10; // Print snapshot every 10 iterations

    loop {
        if iteration_count >= max_iterations {
            break;
        }

        scanner.mcts_iteration(root_node.clone());
        
        // Update root node size in case it changed during iteration
        let current_size = *root_node.size.read();

        if iteration_count % snapshot_interval == 0 {
            let snapshot = ScanSnapshot {
                scanned_count: iteration_count, // Simplified for now
                candidates_count: 0, // Will be populated later
                status: "scanning".to_string(),
                root_size: current_size,
            };
            println!("{}", serde_json::to_string(&snapshot).unwrap());
        }

        iteration_count += 1;
        thread::sleep(Duration::from_millis(10)); // Small sleep to avoid busy-waiting
    }

    // Final snapshot
    let final_snapshot = ScanSnapshot {
        scanned_count: iteration_count,
        candidates_count: 0, // Will be populated later
        status: "finished".to_string(),
        root_size: *root_node.size.read(),
    };
    println!("{}", serde_json::to_string(&final_snapshot).unwrap());
}
