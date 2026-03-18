use dashmap::DashMap;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use walkdir::WalkDir;
use glob::Pattern;
use rand::seq::SliceRandom; // Import SliceRandom for choose

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Signature {
    pub name: String,
    pub pattern: String,
    pub priority: f64,
    pub min_age_days: u32,
    pub sentinels: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CandidateEntry {
    pub path: PathBuf,
    pub size: u64,
    pub score: f64,
    pub signature_name: String,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct ScanSnapshot {
    pub scanned_count: usize,
    pub candidates_count: usize,
    pub status: String,
    pub root_size: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum ScanState {
    None,
    Enqueued,
    Exploring,
    Finished,
}

pub struct DirectoryNode {
    pub path: PathBuf,
    pub size: Arc<RwLock<u64>>,
    pub atime: Arc<RwLock<f64>>,
    pub mtime: Arc<RwLock<f64>>,
    pub state: Arc<RwLock<ScanState>>,
    pub children: DashMap<String, Arc<DirectoryNode>>,
    pub parent: Option<Arc<DirectoryNode>>,
    pub visits: Arc<RwLock<u64>>,
    pub is_fully_explored: Arc<RwLock<bool>>,
    pub signature: Arc<RwLock<Option<Signature>>>,
    pub file_evidence: Arc<RwLock<HashSet<String>>>,
    pub is_processed: Arc<RwLock<bool>>,
}

impl DirectoryNode {
    pub fn new(path: PathBuf, parent: Option<Arc<DirectoryNode>>) -> Self {
        Self {
            path,
            size: Arc::new(RwLock::new(0)),
            atime: Arc::new(RwLock::new(0.0)),
            mtime: Arc::new(RwLock::new(0.0)),
            state: Arc::new(RwLock::new(ScanState::None)),
            children: DashMap::new(),
            parent,
            visits: Arc::new(RwLock::new(0)),
            is_fully_explored: Arc::new(RwLock::new(false)),
            signature: Arc::new(RwLock::new(None)),
            file_evidence: Arc::new(RwLock::new(HashSet::new())),
            is_processed: Arc::new(RwLock::new(false)),
        }
    }
}

pub struct Scanner {
    pub root: Arc<DirectoryNode>,
    pub signatures: Vec<Signature>,
    pub path_to_node: DashMap<PathBuf, Arc<DirectoryNode>>,
    pub visited: DashMap<PathBuf, bool>,
}

impl Scanner {
    pub fn new(root_path: PathBuf, signatures: Vec<Signature>) -> Self {
        let root = Arc::new(DirectoryNode::new(root_path.clone(), None));
        let path_to_node = DashMap::new();
        path_to_node.insert(root_path.clone(), root.clone());
        Self {
            root,
            signatures,
            path_to_node,
            visited: DashMap::new(),
        }
    }

    pub fn process_directory(&self, node: Arc<DirectoryNode>) {
        let mut is_processed = node.is_processed.write();
        if *is_processed {
            return;
        }

        if let Ok(entries) = std::fs::read_dir(&node.path) {
            let mut local_files_size = 0;
            // Explicitly define float types for atime and mtime
            let mut local_atime: f64 = 0.0;
            let mut local_mtime: f64 = 0.0;
            let mut local_evidence = HashSet::new();

            for entry in entries.flatten() {
                let file_name = entry.file_name().to_string_lossy().into_owned();
                let file_type = entry.file_type().ok();
                let path = entry.path();

                if let Some(ft) = file_type {
                    if ft.is_dir() {
                        if !self.path_to_node.contains_key(&path) {
                            let child = Arc::new(DirectoryNode::new(path.clone(), Some(node.clone())));
                            node.children.insert(file_name, child.clone());
                            self.path_to_node.insert(path, child);
                        }
                    } else {
                        if let Ok(metadata) = entry.metadata() {
                            local_files_size += metadata.len();
                            // Use accessed() and modified() directly and convert to f64
                            if let Ok(atime) = metadata.accessed() {
                                if let Ok(dur) = atime.duration_since(std::time::UNIX_EPOCH) {
                                    local_atime = local_atime.max(dur.as_secs_f64());
                                }
                            }
                            if let Ok(mtime) = metadata.modified() {
                                if let Ok(dur) = mtime.duration_since(std::time::UNIX_EPOCH) {
                                    local_mtime = local_mtime.max(dur.as_secs_f64());
                                }
                            }
                            local_evidence.insert(file_name);
                        }
                    }
                }
            }
            
            *node.size.write() += local_files_size;
            *node.atime.write() = local_atime;
            *node.mtime.write() = local_mtime;
            *node.file_evidence.write() = local_evidence;
        }

        *node.state.write() = ScanState::Enqueued;
        *is_processed = true;
        
        // Match signature
        self.match_signature(node.clone());
    }

    fn match_signature(&self, node: Arc<DirectoryNode>) {
        for sig in &self.signatures {
            if let Ok(pattern) = Pattern::new(&sig.pattern) {
                if pattern.matches_path(&node.path) {
                    // Check sentinels
                    let mut matched_sentinel = sig.sentinels.is_empty();
                    if !matched_sentinel {
                        let evidence = node.file_evidence.read();
                        for sentinel in &sig.sentinels {
                           if let Ok(s_pat) = Pattern::new(sentinel) {
                               for e in evidence.iter() {
                                   if s_pat.matches(e) {
                                       matched_sentinel = true;
                                       break;
                                   }
                               }
                           }
                           if matched_sentinel { break; }
                        }
                    }

                    if matched_sentinel {
                        *node.signature.write() = Some(sig.clone());
                        break;
                    }
                }
            }
        }
    }

    pub fn select_node(&self, node: Arc<DirectoryNode>) -> Option<Arc<DirectoryNode>> {
        let available_children: Vec<_> = node.children.iter()
            .map(|c| c.value().clone())
            .filter(|c| !*c.is_fully_explored.read())
            .collect();

        if available_children.is_empty() {
            *node.is_fully_explored.write() = true;
            *node.state.write() = ScanState::Finished;
            return None;
        }

        // Tier 2: Signatures (Known Garbage Patterns)
        let mut best_priority = -1.0;
        let mut best_tier1 = None;
        for child in &available_children {
            let sig = child.signature.read();
            if let Some(s) = &*sig {
                if s.priority > best_priority {
                    best_priority = s.priority;
                    best_tier1 = Some(child.clone());
                }
            }
        }

        if let Some(node) = best_tier1 {
            return Some(node);
        }

        // Fallback: Greedy largest size (using confirmed size for now)
        let unvisited: Vec<_> = available_children.iter()
            .filter(|c| *c.visits.read() == 0)
            .collect();
        
        if !unvisited.is_empty() {
            let mut rng = rand::thread_rng();
            return unvisited.choose(&mut rng).map(|&c| c.clone());
        }

        available_children.into_iter()
            .max_by_key(|c| *c.size.read())
    }

    pub fn mcts_iteration(&self, root: Arc<DirectoryNode>) {
        let mut path = vec![root.clone()];
        let mut current = root;

        loop {
            // 1. Verification (Expansion if needed)
            if !*current.is_processed.read() {
                self.process_directory(current.clone());
            }

            *current.state.write() = ScanState::Exploring;

            // 2. Termination Check
            if current.children.is_empty() || *current.is_fully_explored.read() {
                break;
            }

            // 3. Selection
            match self.select_node(current.clone()) {
                Some(next_node) => {
                    if Arc::ptr_eq(&next_node, &current) {
                        break;
                    }
                    current = next_node;
                    path.push(current.clone());
                }
                None => break,
            }
        }

        // 4. Backpropagation
        for node in path.iter().rev() {
            *node.visits.write() += 1;
            self.update_metadata(node); // Pass as reference
        }
    }

    fn update_metadata(&self, node: &Arc<DirectoryNode>) {
        // Clean up unused code (commented out parts and parent logic)
        // The logic for propagating deltas upwards is complex and will be
        // implemented in a later step. For now, it's a placeholder.
        if let Some(parent) = &node.parent {
             // Placeholder for future delta propagation
        }
    }
}