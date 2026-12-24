//! Remote API types and Git ID ↔ BLAKE3 hash mapping for Ivaldi VCS.
//!
//! This module provides:
//! - Data types for GitHub/GitLab API interactions
//! - Git ID ↔ BLAKE3 bidirectional hash mapping (for remote sync only)
//! - Seal ↔ commit conversion metadata
//!
//! IMPORTANT: Git object hashing is used ONLY for remote sync mapping.
//! All internal operations use BLAKE3 exclusively.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::hash::B3Hash;

/// Source identity authenticated by the imported seal, independent of the
/// rebuildable hash-map cache.
pub(crate) fn imported_id(leaf: &crate::leaf::Leaf) -> Option<&String> {
    leaf.meta
        .get("git.sha256")
        .or_else(|| leaf.meta.get("git.sha1"))
}

pub(crate) fn record_imported_id(leaf: &mut crate::leaf::Leaf, id: &str) {
    let key = if id.len() == 64 {
        "git.sha256"
    } else {
        "git.sha1"
    };
    leaf.meta.insert(key.into(), id.to_owned());
}

/// Record the Git tree of the commit a seal was imported from. Not every
/// imported commit can be rebuilt from its seal (the REST API gives no
/// committer, signatures are not kept), so this is how upload checks that the
/// seal's files are exactly what the server holds.
pub(crate) fn record_imported_tree(leaf: &mut crate::leaf::Leaf, tree_id: &str) {
    leaf.meta.insert("git.tree".into(), tree_id.to_owned());
}

/// A remote repository's metadata.
#[derive(Debug, Clone)]
pub struct RemoteRepo {
    pub owner: String,
    pub repo: String,
    pub default_branch: String,
    pub description: String,
    pub private: bool,
}

/// A remote branch reference.
#[derive(Debug, Clone)]
pub struct RemoteBranch {
    pub name: String,
    pub sha1: String,
}

/// A remote commit (from GitHub/GitLab API).
#[derive(Debug, Clone)]
pub struct RemoteCommit {
    pub sha1: String,
    pub tree_sha1: String,
    pub message: String,
    pub author_name: String,
    pub author_email: String,
    pub timestamp: i64,
    pub parent_sha1s: Vec<String>,
}

/// A file entry from a remote tree.
#[derive(Debug, Clone)]
pub struct RemoteTreeEntry {
    pub path: String,
    pub mode: String,
    pub entry_type: String, // "blob" or "tree"
    pub sha1: String,
    pub size: Option<u64>,
}

/// Bidirectional Git object ID ↔ BLAKE3 mapping. Legacy sha1 names also
/// cover SHA-256. The reverse index keeps one identity per format.
///
/// Used ONLY during remote sync operations. Never used in internal pipeline.
#[derive(Clone)]
pub struct HashMapping {
    /// Git object ID → BLAKE3
    sha1_to_blake3: BTreeMap<String, B3Hash>,
    /// BLAKE3 and hex width → Git object ID
    blake3_to_sha1: BTreeMap<(B3Hash, usize), String>,
    /// Commit mappings whose local tree has been checked against the remote.
    ///
    /// Imported leaves carry authenticated `git.sha1` metadata and do not
    /// need this cache. Native leaves created locally do, because their Git
    /// identity lives only in this compatibility mapping. Persisting the bit
    /// makes an up-to-date sync a one-request tip check after the first
    /// validation.
    verified_sha1: BTreeMap<String, B3Hash>,
    /// Persistence path
    map_path: PathBuf,
    /// Advisory validation-cache path. Kept separate so the established
    /// two-column hash-map format remains readable by older Ivaldi binaries.
    verified_path: PathBuf,
}

impl HashMapping {
    pub fn new(ivaldi_dir: &Path) -> Self {
        let map_path = ivaldi_dir.join("hash-map");
        let verified_path = ivaldi_dir.join("hash-map-verified");
        let mut mapping = Self {
            sha1_to_blake3: BTreeMap::new(),
            blake3_to_sha1: BTreeMap::new(),
            verified_sha1: BTreeMap::new(),
            map_path,
            verified_path,
        };
        mapping.load();
        mapping.load_verified();
        mapping
    }

    /// Map a Git object ID to a BLAKE3 hash.
    pub fn insert(&mut self, sha1: &str, blake3: B3Hash) {
        if self.sha1_to_blake3.get(sha1).copied() != Some(blake3) {
            self.verified_sha1.remove(sha1);
        }
        self.sha1_to_blake3.insert(sha1.to_string(), blake3);
        self.blake3_to_sha1
            .insert((blake3, sha1.len()), sha1.to_string());
    }

    /// Keep one identity per object format. Repeated exports of a seal,
    /// tree or blob in the same format must agree on its Git ID.
    pub fn insert_identity(&mut self, sha1: &str, blake3: B3Hash) -> bool {
        if self
            .blake3_to_sha1
            .get(&(blake3, sha1.len()))
            .is_some_and(|existing| existing != sha1)
        {
            return false;
        }
        self.insert(sha1, blake3);
        true
    }

    /// Look up a BLAKE3 hash by Git object ID.
    pub fn get_blake3(&self, sha1: &str) -> Option<B3Hash> {
        self.sha1_to_blake3.get(sha1).copied()
    }

    /// Look up a Git ID, preferring SHA-1 for legacy callers.
    pub fn get_sha1(&self, blake3: B3Hash) -> Option<&str> {
        self.get_git_id(blake3, 40)
            .or_else(|| self.get_git_id(blake3, 64))
    }

    pub(crate) fn get_git_id(&self, blake3: B3Hash, hex_len: usize) -> Option<&str> {
        self.blake3_to_sha1
            .get(&(blake3, hex_len))
            .map(String::as_str)
    }

    /// Remove a mapping by SHA1 key. The reverse entry goes only if it named
    /// this SHA1: where several SHA1s map to one hash, dropping one of them
    /// must not leave the hash with no identity at all.
    pub fn remove_sha1(&mut self, sha1: &str) {
        if let Some(blake3) = self.sha1_to_blake3.remove(sha1)
            && self
                .blake3_to_sha1
                .get(&(blake3, sha1.len()))
                .map(String::as_str)
                == Some(sha1)
        {
            self.blake3_to_sha1.remove(&(blake3, sha1.len()));
        }
        self.verified_sha1.remove(sha1);
    }

    /// Drop the BLAKE3 → SHA1 direction for `blake3`, but only while it still
    /// names `sha1`. The SHA1 → BLAKE3 direction is left alone.
    pub fn forget_sha1_of(&mut self, blake3: B3Hash, sha1: &str) -> bool {
        if self
            .blake3_to_sha1
            .get(&(blake3, sha1.len()))
            .map(String::as_str)
            != Some(sha1)
        {
            return false;
        }
        self.blake3_to_sha1.remove(&(blake3, sha1.len()));
        true
    }

    /// Record that a commit mapping's local tree has been checked against the
    /// remote tree. Returns `false` when `sha1` is not mapped.
    pub fn mark_verified(&mut self, sha1: &str) -> bool {
        if !self.sha1_to_blake3.contains_key(sha1) {
            return false;
        }
        let blake3 = self.sha1_to_blake3[sha1];
        self.verified_sha1.insert(sha1.to_string(), blake3);
        true
    }

    /// Whether the current mapping for `sha1` has already been validated.
    pub fn is_verified(&self, sha1: &str) -> bool {
        self.sha1_to_blake3
            .get(sha1)
            .is_some_and(|blake3| self.verified_sha1.get(sha1) == Some(blake3))
    }

    /// Every `(sha1, blake3)` mapping.
    pub fn entries(&self) -> impl Iterator<Item = (&str, B3Hash)> {
        self.sha1_to_blake3
            .iter()
            .map(|(sha1, b3)| (sha1.as_str(), *b3))
    }

    /// Number of mappings.
    pub fn len(&self) -> usize {
        self.sha1_to_blake3.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sha1_to_blake3.is_empty()
    }

    /// Save mappings to disk.
    ///
    /// Uses [`atomic_write`](crate::atomic_io::atomic_write) so a crash
    /// mid-save can never leave a truncated Git ID ↔ BLAKE3 map behind — a torn
    /// map silently breaks duplicate detection on the next import.
    pub fn save(&self) -> Result<(), RemoteError> {
        let mut lines = Vec::with_capacity(self.sha1_to_blake3.len());
        for (sha1, blake3) in &self.sha1_to_blake3 {
            lines.push(format!("{} {}", sha1, blake3.to_hex()));
        }
        crate::atomic_io::atomic_write(&self.map_path, (lines.join("\n") + "\n").as_bytes())
            .map_err(RemoteError::Io)?;

        let verified: Vec<String> = self
            .verified_sha1
            .iter()
            .filter(|(sha1, blake3)| self.sha1_to_blake3.get(*sha1) == Some(*blake3))
            .map(|(sha1, blake3)| format!("{} {}", sha1, blake3.to_hex()))
            .collect();
        crate::atomic_io::atomic_write(&self.verified_path, (verified.join("\n") + "\n").as_bytes())
            .map_err(RemoteError::Io)
    }

    /// Load mappings from disk. Malformed lines are counted and surfaced as a
    /// warning instead of being skipped silently — a damaged map means sync
    /// classification (scout/harvest skip checks) can no longer be trusted.
    fn load(&mut self) {
        let content = match fs::read_to_string(&self.map_path) {
            Ok(c) => c,
            Err(_) => return,
        };

        let mut malformed = 0usize;
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let parsed = line.split_once(' ').and_then(|(sha1, blake3_hex)| {
                B3Hash::from_hex(blake3_hex).map(|blake3| (sha1, blake3))
            });
            let Some((sha1, blake3)) = parsed else {
                malformed += 1;
                continue;
            };
            self.sha1_to_blake3.insert(sha1.to_string(), blake3);
            self.blake3_to_sha1
                .insert((blake3, sha1.len()), sha1.to_string());
        }
        if malformed > 0 {
            crate::logging::warn(&format!(
                "{} malformed line(s) in {} — the Git ID ↔ BLAKE3 map may be damaged; \
                 the next sync may re-import already-synced seals",
                malformed,
                self.map_path.display()
            ));
        }
    }

    /// Load the optional validation cache. Each entry includes both hashes,
    /// so a crash between the two atomic files can only cause a harmless
    /// revalidation, never trust a replacement mapping.
    fn load_verified(&mut self) {
        let content = match fs::read_to_string(&self.verified_path) {
            Ok(c) => c,
            Err(_) => return,
        };
        let mut malformed = 0usize;
        for line in content
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
        {
            let parsed = line.split_once(' ').and_then(|(sha1, blake3_hex)| {
                B3Hash::from_hex(blake3_hex).map(|blake3| (sha1, blake3))
            });
            let Some((sha1, blake3)) = parsed else {
                malformed += 1;
                continue;
            };
            if self.sha1_to_blake3.get(sha1) == Some(&blake3) {
                self.verified_sha1.insert(sha1.to_string(), blake3);
            }
        }
        if malformed > 0 {
            crate::logging::warn(&format!(
                "{} malformed line(s) in {} — remote tips will be revalidated",
                malformed,
                self.verified_path.display()
            ));
        }
    }
}

/// Undo the false Git identity that older `sync` versions gave fuse seals.
///
/// A diverged sync used to map the remote tip's SHA-1 to the local fuse seal
/// so the next sync would recognise the tip. That fuse seal is a different
/// commit — it adds the local side of the merge — so the mapping told push
/// the server already had the fuse seal and every tree and blob in it. Files
/// the fuse produced (merged versions that exist on neither side) were then
/// left out of the pack and the server rejected it (`index-pack failed`).
///
/// A fuse seal records the tip it merged in `sync.remote_tip`, and the remote
/// side of the merge is an imported seal whose `git.sha1` is that tip. This
/// points the tip back at the imported seal and drops the fuse seal's borrowed
/// identity. Returns whether anything changed.
pub fn heal_sync_fuse_aliases(repo: &crate::repo::Repo, mapping: &mut HashMapping) -> bool {
    let mut changed = false;
    for (_, leaf) in repo.verified_leaves() {
        let Some(remote_tip) = leaf.meta.get("sync.remote_tip") else {
            continue;
        };
        if leaf.merge_idxs.is_empty() || imported_id(leaf) == Some(remote_tip) {
            continue;
        }
        let fuse_hash = leaf.hash();
        if mapping.get_blake3(remote_tip) == Some(fuse_hash) {
            let imported_tip = leaf.merge_idxs.iter().find_map(|&idx| {
                repo.get_leaf(idx)
                    .ok()
                    .flatten()
                    .filter(|parent| imported_id(parent) == Some(remote_tip))
            });
            match imported_tip {
                Some(parent) => mapping.insert(remote_tip, parent.hash()),
                None => mapping.remove_sha1(remote_tip),
            }
            changed = true;
        }
        if mapping.forget_sha1_of(fuse_hash, remote_tip) {
            changed = true;
        }
    }
    changed
}

/// Metadata for converting between Ivaldi seals and remote commits.
#[derive(Debug, Clone)]
pub struct SyncMetadata {
    /// Timeline name.
    pub timeline: String,
    /// Last synced BLAKE3 hash (Ivaldi side).
    pub local_hash: Option<B3Hash>,
    /// Last synced SHA1 hash (remote side).
    pub remote_sha1: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum RemoteError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("API error: {status} {message}")]
    Api { status: u16, message: String },
    #[error("authentication required")]
    AuthRequired,
    #[error("rate limited, reset at {reset_at}")]
    RateLimited { reset_at: i64 },
    #[error("repository not found: {0}")]
    RepoNotFound(String),
    #[error("branch not found: {0}")]
    BranchNotFound(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removing_a_duplicate_sha1_keeps_the_other_identity() {
        let dir = tempfile::tempdir().unwrap();
        let mut mapping = HashMapping::new(dir.path());
        let leaf = B3Hash::digest(b"seal");
        mapping.insert(&"aa".repeat(20), leaf);
        mapping.insert(&"bb".repeat(20), leaf);
        // The reverse entry names "bb"; dropping "aa" must not take it along.
        mapping.remove_sha1(&"aa".repeat(20));
        assert_eq!(mapping.get_sha1(leaf), Some("bb".repeat(20).as_str()));
        mapping.remove_sha1(&"bb".repeat(20));
        assert_eq!(mapping.get_sha1(leaf), None);
    }

    #[test]
    fn insert_identity_never_gives_a_hash_a_second_sha1() {
        let dir = tempfile::tempdir().unwrap();
        let mut mapping = HashMapping::new(dir.path());
        let leaf = B3Hash::digest(b"seal");
        assert!(mapping.insert_identity(&"aa".repeat(20), leaf));
        assert!(
            mapping.insert_identity(&"aa".repeat(20), leaf),
            "same identity again is fine"
        );
        assert!(!mapping.insert_identity(&"bb".repeat(20), leaf));
        assert_eq!(mapping.get_sha1(leaf), Some("aa".repeat(20).as_str()));
        assert_eq!(mapping.get_blake3(&"bb".repeat(20)), None);
        assert_eq!(mapping.len(), 1);
    }

    #[test]
    fn git_ids_are_unique_per_object_format_after_reload() {
        let dir = tempfile::tempdir().unwrap();
        let mut mapping = HashMapping::new(dir.path());
        let leaf = B3Hash::digest(b"native seal");
        for len in [40, 64] {
            assert!(mapping.insert_identity(&"a".repeat(len), leaf));
            assert!(!mapping.insert_identity(&"b".repeat(len), leaf));
        }
        mapping.save().unwrap();
        let mut mapping = HashMapping::new(dir.path());
        assert_eq!(mapping.get_git_id(leaf, 64), Some("a".repeat(64).as_str()));
        mapping.remove_sha1(&"a".repeat(64));
        assert_eq!(mapping.get_git_id(leaf, 40), Some("a".repeat(40).as_str()));
    }

    #[test]
    fn hash_mapping_insert_and_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let ivaldi_dir = dir.path().join(".ivaldi");
        fs::create_dir_all(&ivaldi_dir).unwrap();

        let mut mapping = HashMapping::new(&ivaldi_dir);

        let sha1 = "da39a3ee5e6b4b0d3255bfef95601890afd80709";
        let blake3 = B3Hash::digest(b"content");

        mapping.insert(sha1, blake3);

        assert_eq!(mapping.get_blake3(sha1), Some(blake3));
        assert_eq!(mapping.get_sha1(blake3), Some(sha1));
        assert_eq!(mapping.len(), 1);
    }

    #[test]
    fn hash_mapping_save_load() {
        let dir = tempfile::tempdir().unwrap();
        let ivaldi_dir = dir.path().join(".ivaldi");
        fs::create_dir_all(&ivaldi_dir).unwrap();

        let sha1 = "abc123def456789012345678901234567890abcd";
        let blake3 = B3Hash::digest(b"test");

        {
            let mut mapping = HashMapping::new(&ivaldi_dir);
            mapping.insert(sha1, blake3);
            mapping.save().unwrap();
        }

        // Load in a new instance
        let mapping2 = HashMapping::new(&ivaldi_dir);
        assert_eq!(mapping2.get_blake3(sha1), Some(blake3));
        assert_eq!(mapping2.get_sha1(blake3), Some(sha1));
    }

    #[test]
    fn hash_mapping_persists_verified_commit_mappings() {
        let dir = tempfile::tempdir().unwrap();
        let ivaldi_dir = dir.path().join(".ivaldi");
        fs::create_dir_all(&ivaldi_dir).unwrap();
        let sha1 = "abc123def456789012345678901234567890abcd";
        let blake3 = B3Hash::digest(b"verified");

        let mut mapping = HashMapping::new(&ivaldi_dir);
        mapping.insert(sha1, blake3);
        assert!(mapping.mark_verified(sha1));
        mapping.save().unwrap();

        let reloaded = HashMapping::new(&ivaldi_dir);
        assert_eq!(reloaded.get_blake3(sha1), Some(blake3));
        assert!(reloaded.is_verified(sha1));
        assert!(
            fs::read_to_string(ivaldi_dir.join("hash-map-verified"))
                .unwrap()
                .contains(sha1)
        );
        assert!(
            !fs::read_to_string(ivaldi_dir.join("hash-map"))
                .unwrap()
                .contains("verified")
        );
    }

    #[test]
    fn replacing_or_removing_a_mapping_clears_verification() {
        let dir = tempfile::tempdir().unwrap();
        let ivaldi_dir = dir.path().join(".ivaldi");
        fs::create_dir_all(&ivaldi_dir).unwrap();
        let sha1 = "da39a3ee5e6b4b0d3255bfef95601890afd80709";

        let mut mapping = HashMapping::new(&ivaldi_dir);
        mapping.insert(sha1, B3Hash::digest(b"first"));
        assert!(mapping.mark_verified(sha1));
        mapping.insert(sha1, B3Hash::digest(b"second"));
        assert!(!mapping.is_verified(sha1));

        assert!(mapping.mark_verified(sha1));
        mapping.remove_sha1(sha1);
        assert!(!mapping.is_verified(sha1));
        assert!(!mapping.mark_verified(sha1));
    }

    #[test]
    fn hash_mapping_tolerates_torn_file_and_keeps_valid_lines() {
        let dir = tempfile::tempdir().unwrap();
        let ivaldi_dir = dir.path().join(".ivaldi");
        fs::create_dir_all(&ivaldi_dir).unwrap();

        let good_sha = "abc123def456789012345678901234567890abcd";
        let good_b3 = B3Hash::digest(b"good");
        // Simulate a torn write: one valid line, one truncated, one bogus hex.
        fs::write(
            ivaldi_dir.join("hash-map"),
            format!(
                "{} {}\n{} deadbeef\nffff",
                good_sha,
                good_b3.to_hex(),
                good_sha
            ),
        )
        .unwrap();

        let mapping = HashMapping::new(&ivaldi_dir);
        assert_eq!(mapping.get_blake3(good_sha), Some(good_b3));
        assert_eq!(mapping.len(), 1);
    }

    #[test]
    fn hash_mapping_save_leaves_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let ivaldi_dir = dir.path().join(".ivaldi");
        fs::create_dir_all(&ivaldi_dir).unwrap();

        let mut mapping = HashMapping::new(&ivaldi_dir);
        mapping.insert(
            "abc123def456789012345678901234567890abcd",
            B3Hash::digest(b"x"),
        );
        mapping.save().unwrap();

        let leftovers: Vec<_> = fs::read_dir(&ivaldi_dir)
            .unwrap()
            .filter_map(|e| {
                let name = e.unwrap().file_name().to_string_lossy().into_owned();
                name.contains(".tmp.").then_some(name)
            })
            .collect();
        assert!(leftovers.is_empty(), "temp files left: {:?}", leftovers);
    }

    #[test]
    fn hash_mapping_empty() {
        let dir = tempfile::tempdir().unwrap();
        let ivaldi_dir = dir.path().join(".ivaldi");
        fs::create_dir_all(&ivaldi_dir).unwrap();

        let mapping = HashMapping::new(&ivaldi_dir);
        assert!(mapping.is_empty());
        assert_eq!(mapping.len(), 0);
        assert!(mapping.get_blake3("nonexistent").is_none());
    }

    #[test]
    fn hash_mapping_multiple_entries() {
        let dir = tempfile::tempdir().unwrap();
        let ivaldi_dir = dir.path().join(".ivaldi");
        fs::create_dir_all(&ivaldi_dir).unwrap();

        let mut mapping = HashMapping::new(&ivaldi_dir);

        for i in 0..10 {
            let sha1 = format!("{:040x}", i);
            let blake3 = B3Hash::digest(format!("content {}", i).as_bytes());
            mapping.insert(&sha1, blake3);
        }

        assert_eq!(mapping.len(), 10);

        // Verify all lookups
        for i in 0..10 {
            let sha1 = format!("{:040x}", i);
            let blake3 = B3Hash::digest(format!("content {}", i).as_bytes());
            assert_eq!(mapping.get_blake3(&sha1), Some(blake3));
            assert_eq!(mapping.get_sha1(blake3), Some(sha1.as_str()));
        }
    }

    #[test]
    fn hash_mapping_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let ivaldi_dir = dir.path().join(".ivaldi");
        fs::create_dir_all(&ivaldi_dir).unwrap();

        let mut mapping = HashMapping::new(&ivaldi_dir);
        let sha1 = "da39a3ee5e6b4b0d3255bfef95601890afd80709";

        let blake3_v1 = B3Hash::digest(b"v1");
        let blake3_v2 = B3Hash::digest(b"v2");

        mapping.insert(sha1, blake3_v1);
        mapping.insert(sha1, blake3_v2);

        // Latest value wins
        assert_eq!(mapping.get_blake3(sha1), Some(blake3_v2));
    }

    #[test]
    fn remote_commit_structure() {
        let commit = RemoteCommit {
            sha1: "abc123".to_string(),
            tree_sha1: "def456".to_string(),
            message: "Initial commit".to_string(),
            author_name: "Alice".to_string(),
            author_email: "alice@test.com".to_string(),
            timestamp: 1700000000,
            parent_sha1s: vec![],
        };

        assert!(commit.parent_sha1s.is_empty());
        assert_eq!(commit.message, "Initial commit");
    }

    #[test]
    fn remote_branch_structure() {
        let branch = RemoteBranch {
            name: "main".to_string(),
            sha1: "abc123".to_string(),
        };
        assert_eq!(branch.name, "main");
    }

    #[test]
    fn remote_tree_entry() {
        let entry = RemoteTreeEntry {
            path: "src/main.rs".to_string(),
            mode: "100644".to_string(),
            entry_type: "blob".to_string(),
            sha1: "abc123".to_string(),
            size: Some(1024),
        };
        assert_eq!(entry.entry_type, "blob");
        assert_eq!(entry.size, Some(1024));
    }
}
