//! Workspace management for Ivaldi VCS.
//!
//! Handles:
//! - Scanning the working directory for file states
//! - Staging area (gather/reset)
//! - Workspace materialization (applying tree state to disk)
//! - File state tracking (untracked, modified, staged, ignored)

use crate::workspace_cache::{FileCache, Stamp};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::cas::{Cas, CasError};
use crate::fsmerkle::{self, BlobNode, FsStore, NodeKind};
#[cfg(test)]
use crate::fsmerkle::{Entry, MODE_DIR, MODE_FILE};
use crate::hash::B3Hash;
use crate::ignore::PatternCache;

/// File state in the workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileState {
    /// New file not yet tracked.
    Untracked,
    /// File matches the last seal.
    Unmodified,
    /// File changed since last seal but not staged.
    Modified,
    /// File staged for the next seal.
    Staged,
    /// File marked for deletion.
    Deleted,
}

/// A file entry in the workspace with its state.
#[derive(Debug, Clone)]
pub struct WorkspaceFile {
    pub path: String,
    pub state: FileState,
    pub hash: Option<B3Hash>,
}

/// Lexically clean a workspace-relative path: drop `.` and empty components
/// (`./a`, `a//b`, `a/./b`, trailing `/`). An argument that names the
/// workspace root itself (`./`, `.`) comes back as `"."`. Staged paths must be
/// in this form, since seal splits them into tree entry names and rejects `.`.
pub fn normalize_rel_path(path: &str) -> String {
    let cleaned: Vec<&str> = path
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    if cleaned.is_empty() {
        ".".to_string()
    } else {
        cleaned.join("/")
    }
}

/// Whether `tracked` holds any path below directory `dir`.
fn tracks_anything_under(tracked: &BTreeMap<String, B3Hash>, dir: &str) -> bool {
    let prefix = format!("{dir}/");
    tracked
        .range(prefix.clone()..)
        .next()
        .is_some_and(|(path, _)| path.starts_with(&prefix))
}

/// The staging area tracks files gathered for the next seal.
///
/// A staged change is either an addition/modification (a `path → blob hash`
/// entry in `staged`) or a deletion (a `path` in `deletions`). The two sets
/// are mutually exclusive — staging a path as one removes it from the other
/// — so the staging area unambiguously describes the next seal's diff
/// against the parent tree.
#[derive(Debug, Clone, Default)]
pub struct StagingArea {
    /// Files staged for addition or modification: path → content hash.
    staged: BTreeMap<String, B3Hash>,
    /// Tree mode observed when a staged path was gathered. Absent when it
    /// could not be observed (a stage file from an older binary, a shelf
    /// restore, a platform without exec bits): the seal then falls back to
    /// the disk, then to the parent's mode.
    modes: BTreeMap<String, u32>,
    /// Paths staged for deletion in the next seal.
    deletions: BTreeSet<String>,
}

impl StagingArea {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stage a file by path and content hash. Cancels any pending deletion
    /// for the same path.
    pub fn stage(&mut self, path: impl Into<String>, hash: B3Hash) {
        self.stage_with_mode(path, hash, None);
    }

    /// Like [`Self::stage`], also recording the tree mode seen on disk.
    pub fn stage_with_mode(&mut self, path: impl Into<String>, hash: B3Hash, mode: Option<u32>) {
        let p = normalize_rel_path(&path.into());
        self.deletions.remove(&p);
        match mode {
            Some(mode) => self.modes.insert(p.clone(), mode),
            None => self.modes.remove(&p),
        };
        self.staged.insert(p, hash);
    }

    /// The mode recorded when `path` was staged, if one was observed.
    pub fn staged_mode(&self, path: &str) -> Option<u32> {
        self.modes.get(&normalize_rel_path(path)).copied()
    }

    /// Stage a path for deletion in the next seal. Cancels any pending
    /// addition for the same path.
    pub fn stage_deletion(&mut self, path: impl Into<String>) {
        let p = normalize_rel_path(&path.into());
        self.staged.remove(&p);
        self.modes.remove(&p);
        self.deletions.insert(p);
    }

    /// Unstage a specific path (whether it was staged for addition or
    /// deletion). Returns true if anything was actually removed.
    pub fn unstage(&mut self, path: &str) -> bool {
        let path = normalize_rel_path(path);
        self.modes.remove(&path);
        let was_staged = self.staged.remove(&path).is_some();
        let was_deletion = self.deletions.remove(&path);
        was_staged || was_deletion
    }

    /// Clear all staged additions and deletions.
    pub fn clear(&mut self) {
        self.staged.clear();
        self.modes.clear();
        self.deletions.clear();
    }

    /// Check if a file is staged for addition.
    pub fn is_staged(&self, path: &str) -> bool {
        self.staged.contains_key(&normalize_rel_path(path))
    }

    /// Check if a path is staged for deletion.
    pub fn is_staged_for_deletion(&self, path: &str) -> bool {
        self.deletions.contains(&normalize_rel_path(path))
    }

    /// Get all files staged for addition.
    pub fn staged_files(&self) -> &BTreeMap<String, B3Hash> {
        &self.staged
    }

    /// Get all paths staged for deletion.
    pub fn staged_deletions(&self) -> &BTreeSet<String> {
        &self.deletions
    }

    /// Number of staged entries (additions + deletions).
    pub fn len(&self) -> usize {
        self.staged.len() + self.deletions.len()
    }

    /// Check if the staging area is empty.
    pub fn is_empty(&self) -> bool {
        self.staged.is_empty() && self.deletions.is_empty()
    }

    /// Save staging area to disk.
    ///
    /// Format is line-oriented and human-readable:
    /// - `<hash> <path>` for additions/modifications (existing format)
    /// - `mode <octal> <path>` for an observed mode, after every entry line:
    ///   an older binary skips it (not a hash) and keeps the entry itself
    /// - `del <path>` for deletions (new)
    pub fn save(&self, ivaldi_dir: &Path) -> Result<(), std::io::Error> {
        let stage_dir = ivaldi_dir.join("stage");
        fs::create_dir_all(&stage_dir)?;

        let stage_file = stage_dir.join("files");
        let mut content = String::new();

        for (path, hash) in &self.staged {
            content.push_str(&format!("{} {}\n", hash, path));
        }
        for (path, mode) in &self.modes {
            content.push_str(&format!("mode {:o} {}\n", mode, path));
        }
        for path in &self.deletions {
            content.push_str(&format!("del {}\n", path));
        }

        crate::atomic_io::atomic_write(&stage_file, content.as_bytes())
    }

    /// Load staging area from disk. Paths are normalized on the way in, so a
    /// stage file written before gather cleaned its arguments (`./a` beside
    /// `a`) collapses to one entry instead of failing the next seal.
    pub fn load(ivaldi_dir: &Path) -> Self {
        let stage_file = ivaldi_dir.join("stage").join("files");
        let content = match fs::read_to_string(&stage_file) {
            Ok(c) => c,
            Err(_) => return Self::new(),
        };

        let mut staging = Self::new();
        let mut mode_lines = Vec::new();
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix("del ") {
                staging.stage_deletion(rest);
            } else if let Some(rest) = line.strip_prefix("mode ")
                && let Some((mode_str, rest)) = rest.split_once(' ')
                && let Ok(mode) = u32::from_str_radix(mode_str, 8)
            {
                match rest.split_once(' ') {
                    // Interim `mode <octal> <hash> <path>` from 0.1.3 dev builds.
                    Some((hash_str, path)) if let Some(hash) = B3Hash::from_hex(hash_str) => {
                        staging.stage_with_mode(path, hash, Some(mode));
                    }
                    _ => mode_lines.push((rest.to_string(), mode)),
                }
            } else if let Some((hash_str, path)) = line.split_once(' ')
                && let Some(hash) = B3Hash::from_hex(hash_str)
            {
                staging.stage(path, hash);
            }
        }
        // Modes attach to entries staged above (an orphan line is dropped).
        for (path, mode) in mode_lines {
            let path = normalize_rel_path(&path);
            if staging.staged.contains_key(&path) {
                staging.modes.insert(path, mode);
            }
        }
        staging
    }
}

struct PreparedFile {
    hash: B3Hash,
    mode: Option<u32>,
    before: Option<Stamp>,
    after: Option<Stamp>,
    observed: Option<u64>,
}

/// The bytes a symlink stores: its target, unresolved, exactly as git keeps
/// it. Reading through the link instead would seal the target's contents.
fn symlink_target_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    let target = fs::read_link(path)?;
    #[cfg(unix)]
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(target.as_os_str()).to_vec();
    #[cfg(not(unix))]
    let bytes = target.to_string_lossy().replace('\\', "/").into_bytes();
    Ok(bytes)
}

/// `symlink_target_bytes` when `path` is a symlink, `None` otherwise.
fn symlink_bytes(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    if fs::symlink_metadata(path)?.file_type().is_symlink() {
        symlink_target_bytes(path).map(Some)
    } else {
        Ok(None)
    }
}

/// Tree mode of a regular file from its metadata. `None` where the platform
/// has no exec bit, so the seal keeps whatever mode the parent recorded.
fn file_mode(meta: &fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(if meta.permissions().mode() & 0o111 != 0 {
            fsmerkle::MODE_EXEC
        } else {
            fsmerkle::MODE_FILE
        })
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

/// Give the file at `path` tree mode `mode`: a symlink is re-created from the
/// file's bytes (its target text, as stored); exec bits are set or cleared.
/// A missing path is left alone. Exec bits are a no-op where the platform
/// has none.
pub(crate) fn apply_mode(path: &Path, mode: u32) -> Result<(), WorkspaceError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io_at(path, e).into()),
    };
    if mode == fsmerkle::MODE_SYMLINK {
        if meta.file_type().is_symlink() {
            return Ok(());
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let target = fs::read(path).map_err(|e| io_at(path, e))?;
            fs::remove_file(path).map_err(|e| io_at(path, e))?;
            std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(&target), path)
                .map_err(|e| io_at(path, e))?;
        }
        return Ok(());
    }
    #[cfg(unix)]
    if meta.is_file() {
        set_file_mode(path, mode)?;
    }
    Ok(())
}

/// `e`, with the path it happened on in its message. A bare "Operation not
/// permitted" from a checkout of thousands of files tells nobody which one.
pub(crate) fn io_at(path: &Path, e: std::io::Error) -> std::io::Error {
    std::io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

/// Give the regular file at `path` the permissions of tree mode `mode`
/// (0755 executable, 0644 otherwise), touching it only when they differ.
/// A chmod is refused on a file someone else owns — say one a `sudo` run
/// left behind — even when it would change nothing, so an unconditional one
/// fails checkouts of files whose mode is already right.
#[cfg(unix)]
pub(crate) fn set_file_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let perm = if mode == fsmerkle::MODE_EXEC {
        0o755
    } else {
        0o644
    };
    let current = fs::metadata(path).map_err(|e| io_at(path, e))?;
    if current.permissions().mode() & 0o777 != perm {
        fs::set_permissions(path, fs::Permissions::from_mode(perm)).map_err(|e| io_at(path, e))?;
    }
    Ok(())
}

/// Write `content` to the working-tree file at `path`. A file that cannot be
/// opened for writing in place (read-only, or owned by another user) is
/// replaced using a temporary file in the same directory. Errors name the path.
pub(crate) fn write_worktree_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    match fs::File::create(path) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            crate::atomic_io::atomic_write(path, content).map_err(|e| io_at(path, e))
        }
        result => {
            let mut file = result.map_err(|e| io_at(path, e))?;
            std::io::Write::write_all(&mut file, content).map_err(|e| io_at(path, e))
        }
    }
}

/// Where tree path `rel` lives in `work_dir`, or `None` when Ivaldi must not
/// read or remove it there: reserved metadata (`ignore::is_reserved`), a
/// malformed component, or anything beneath a symlinked directory, which
/// would reach outside the working tree.
pub(crate) fn worktree_path(work_dir: &Path, rel: &str) -> Option<PathBuf> {
    // A directory argument may carry a trailing `/`.
    let rel = rel.strip_suffix('/').unwrap_or(rel);
    if crate::ignore::is_reserved(rel) {
        return None;
    }
    let mut full = work_dir.to_path_buf();
    let mut parts = rel.split('/').peekable();
    while let Some(part) = parts.next() {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        full.push(part);
        if parts.peek().is_some()
            && fs::symlink_metadata(&full).is_ok_and(|m| m.file_type().is_symlink())
        {
            return None;
        }
    }
    Some(full)
}

/// Remove a tracked file or link and prune its empty parents. A directory
/// at the path can already be part of the target tree on a checkout retry.
pub(crate) fn remove_worktree_file(work_dir: &Path, path: &str) -> std::io::Result<()> {
    let Some(full_path) = worktree_path(work_dir, path) else {
        return Ok(());
    };
    match fs::symlink_metadata(&full_path) {
        Ok(meta) if meta.is_dir() => return Ok(()),
        Ok(_) => fs::remove_file(&full_path).map_err(|e| io_at(&full_path, e))?,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) => {}
        Err(e) => return Err(io_at(&full_path, e)),
    }
    for parent in full_path.ancestors().skip(1).take_while(|p| *p != work_dir) {
        match fs::remove_dir(parent) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => break,
        }
    }
    Ok(())
}

/// Where to write tree path `rel`, with its parent directories in place.
/// A symlink standing where the tree needs a directory is replaced by one
/// (only the link goes), so the write can never follow it outside the
/// working tree. `None` for paths never written (reserved, malformed).
pub(crate) fn writable_worktree_path(
    work_dir: &Path,
    rel: &str,
) -> Result<Option<PathBuf>, WorkspaceError> {
    if crate::ignore::is_reserved(rel) {
        return Ok(None);
    }
    let mut full = work_dir.to_path_buf();
    let mut parts = rel.split('/').peekable();
    while let Some(part) = parts.next() {
        if part.is_empty() || part == "." || part == ".." {
            return Ok(None);
        }
        full.push(part);
        if parts.peek().is_none() {
            break;
        }
        match fs::symlink_metadata(&full) {
            Ok(meta) if meta.is_dir() => continue,
            Ok(meta) if meta.file_type().is_symlink() => {
                if let Err(e) = fs::remove_file(&full)
                    && e.kind() != std::io::ErrorKind::NotFound
                    && !fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir())
                {
                    return Err(io_at(&full, e).into());
                }
            }
            Ok(_) => return Err(io_at(&full, std::io::ErrorKind::NotADirectory.into()).into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_at(&full, e).into()),
        }
        // Parallel checkout workers can create the same parent concurrently.
        // Check the entry itself so a symlink to a directory cannot pass.
        if let Err(e) = fs::create_dir(&full)
            && !(e.kind() == std::io::ErrorKind::AlreadyExists
                && fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir()))
        {
            return Err(io_at(&full, e).into());
        }
    }
    Ok(Some(full))
}

/// Tree mode of whatever is at `path` now, if observable here.
fn disk_mode(path: &Path) -> Option<u32> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() {
        Some(fsmerkle::MODE_SYMLINK)
    } else if meta.is_file() {
        file_mode(&meta)
    } else {
        None
    }
}

/// The working-tree bytes `path` is tracked as: a symlink's target, or the
/// file's contents.
fn read_working_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    match symlink_bytes(path)? {
        Some(bytes) => Ok(bytes),
        None => fs::read(path),
    }
}

/// Stream a file of `size` bytes into the chunked encoding, storing its
/// nodes in `sink` when given (otherwise only hashing). Memory use is one
/// chunk, whatever the file size.
fn chunk_file(
    file: &mut fs::File,
    size: u64,
    sink: Option<&dyn Cas>,
    path: &Path,
) -> Result<B3Hash, WorkspaceError> {
    let mut writer = crate::filechunk::ChunkWriter::new(sink);
    let mut buffer = vec![0u8; 256 * 1024];
    let mut read = 0u64;
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        read += n as u64;
        writer.write(&buffer[..n])?;
    }
    if read != size {
        return Err(WorkspaceError::Io(std::io::Error::other(format!(
            "file changed while hashing: {}",
            path.display()
        ))));
    }
    Ok(writer.finish()?.0)
}

/// Stream a file into the whole-blob hash for `size` bytes.
fn hash_whole_file(file: &mut fs::File, size: u64, path: &Path) -> Result<B3Hash, WorkspaceError> {
    let mut hasher = BlobNode::hasher(size);
    let mut buffer = [0u8; 64 * 1024];
    let mut read = 0u64;
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        read += n as u64;
        hasher.update(&buffer[..n]);
    }
    if read != size {
        return Err(WorkspaceError::Io(std::io::Error::other(format!(
            "file changed while hashing: {}",
            path.display()
        ))));
    }
    Ok(B3Hash::from_bytes(*hasher.finalize().as_bytes()))
}

fn prepare_file(
    cas: &dyn Cas,
    path: &Path,
    before: Option<Stamp>,
    cached: Option<B3Hash>,
) -> Result<PreparedFile, WorkspaceError> {
    // One lstat: decides symlink vs file and yields the exec bit, so the
    // cached fast path below still never opens the file.
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        let target = symlink_target_bytes(path)?;
        let hash = BlobNode::hash_content(&target);
        if !cas.has(hash)? {
            cas.put(hash, &BlobNode::canonical_bytes(&target))?;
        }
        return Ok(PreparedFile {
            hash,
            mode: Some(fsmerkle::MODE_SYMLINK),
            before: None,
            after: None,
            observed: None,
        });
    }
    let mode = file_mode(&meta);
    if let Some(hash) = cached
        && cas.has(hash)?
    {
        return Ok(PreparedFile {
            hash,
            mode,
            before,
            after: None,
            observed: None,
        });
    }
    let observed = FileCache::now();
    let mut file = fs::File::open(path)?;
    let size = file.metadata()?.len();
    let hash = if FsStore::new(cas).chunks_file(size) {
        // Chunks are stored as they are read; the root goes in last, so a
        // present root (the cached fast path above) implies a whole tree.
        chunk_file(&mut file, size, Some(cas), path)?
    } else {
        let content = fs::read(path)?;
        let hash = BlobNode::hash_content(&content);
        if !cas.has(hash)? {
            cas.put(hash, &BlobNode::canonical_bytes(&content))?;
        }
        hash
    };
    Ok(PreparedFile {
        hash,
        mode,
        before,
        after: Stamp::read(path),
        observed: Some(observed),
    })
}

/// Workspace scanner and manager.
pub struct Workspace<'a> {
    cas: &'a dyn Cas,
    work_dir: PathBuf,
    ivaldi_dir: PathBuf,
    /// `core.filemode`: whether exec bits on disk mean anything. Off where
    /// the filesystem reports every file executable (exFAT, FAT, some
    /// network mounts); then only the sealed modes count.
    filemode: bool,
    pub staging: StagingArea,
    pub skipped: SkipSet,
    file_cache: RefCell<FileCache>,
}

impl<'a> Workspace<'a> {
    pub fn new(cas: &'a dyn Cas, work_dir: impl AsRef<Path>, ivaldi_dir: impl AsRef<Path>) -> Self {
        let ivaldi_dir = ivaldi_dir.as_ref().to_path_buf();
        Self {
            cas,
            work_dir: work_dir.as_ref().to_path_buf(),
            filemode: crate::config::load_config(&ivaldi_dir).get("core.filemode") != Some("false"),
            ivaldi_dir: ivaldi_dir.clone(),
            staging: StagingArea::load(&ivaldi_dir),
            skipped: SkipSet::load(&ivaldi_dir),
            file_cache: RefCell::new(FileCache::load(&ivaldi_dir)),
        }
    }

    /// A mode read from disk, as far as it can be trusted here: with
    /// `core.filemode` off only a symlink is observable.
    fn observable(&self, mode: Option<u32>) -> Option<u32> {
        mode.filter(|&m| self.filemode || m == fsmerkle::MODE_SYMLINK)
    }

    /// Scan the working directory and return all file paths (relative),
    /// respecting ignore patterns. Skips `.ivaldi/` directory.
    pub fn scan(&self, ignore: &PatternCache) -> Result<Vec<String>, WorkspaceError> {
        self.scan_with_dotfiles(ignore).map(|(files, _)| files)
    }

    /// One directory walk supplies gather candidates and hidden-file reporting.
    /// Nothing counts as tracked, so every dot-directory awaits confirmation.
    pub fn scan_with_dotfiles(
        &self,
        ignore: &PatternCache,
    ) -> Result<(Vec<String>, Vec<String>), WorkspaceError> {
        self.walk(ignore, &BTreeMap::new())
    }

    fn walk(
        &self,
        ignore: &PatternCache,
        tracked: &BTreeMap<String, B3Hash>,
    ) -> Result<(Vec<String>, Vec<String>), WorkspaceError> {
        let mut files = Vec::new();
        let mut dotfiles = Vec::new();
        self.scan_dir(
            &self.work_dir,
            "",
            ignore,
            tracked,
            &mut files,
            &mut dotfiles,
        )?;
        files.sort();
        dotfiles.sort();
        Ok((files, dotfiles))
    }

    /// Working-tree paths to compare against `tracked` (a tree's
    /// `path → hash` listing), plus untracked dotfiles awaiting confirmation.
    ///
    /// Ignore rules and the dotfile gate only decide what *becomes* tracked.
    /// A tracked path present on disk is always listed, whatever its name,
    /// so it reads as unmodified, modified, or truly deleted — never as
    /// deleted merely because the walk filtered it out.
    pub fn scan_tracked(
        &self,
        ignore: &PatternCache,
        tracked: &BTreeMap<String, B3Hash>,
    ) -> Result<(Vec<String>, Vec<String>), WorkspaceError> {
        let (files, mut dotfiles) = self.walk(ignore, tracked)?;
        let mut all: BTreeSet<String> = files.into_iter().collect();
        for path in tracked.keys() {
            // Only something status can hash without blocking (a FIFO would)
            // or reaching outside the tree (through a symlinked directory).
            let present = worktree_path(&self.work_dir, path)
                .and_then(|full| fs::symlink_metadata(full).ok())
                .is_some_and(|m| m.is_file() || m.file_type().is_symlink());
            if present && !all.contains(path) {
                all.insert(path.clone());
            }
        }
        dotfiles.retain(|path| !tracked.contains_key(path));
        Ok((all.into_iter().collect(), dotfiles))
    }

    fn scan_dir(
        &self,
        dir: &Path,
        prefix: &str,
        ignore: &PatternCache,
        tracked: &BTreeMap<String, B3Hash>,
        files: &mut Vec<String>,
        dotfiles: &mut Vec<String>,
    ) -> Result<(), WorkspaceError> {
        let entries = fs::read_dir(dir).map_err(|e| io_at(dir, e))?;

        for entry in entries {
            let entry = entry.map_err(WorkspaceError::Io)?;
            let name = entry.file_name().to_string_lossy().to_string();

            let rel_path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{}/{}", prefix, name)
            };

            // Skip .ivaldi directory
            if rel_path == ".ivaldi" || rel_path.starts_with(".ivaldi/") {
                continue;
            }

            let file_type = entry.file_type().map_err(WorkspaceError::Io)?;

            // Parents were checked on the way down (`expand_dir` checks its
            // root), so each entry only needs its own rules.
            if file_type.is_dir() {
                if ignore.is_walked_dir_ignored(&rel_path) {
                    continue;
                }
                // An untracked dot-directory awaits confirmation as a whole,
                // like a dotfile; once anything under it is tracked it is
                // walked like any other directory.
                if name.starts_with('.') && !tracks_anything_under(tracked, &rel_path) {
                    dotfiles.push(rel_path);
                    continue;
                }
                self.scan_dir(&entry.path(), &rel_path, ignore, tracked, files, dotfiles)?;
            } else if file_type.is_file() {
                // ponytail: untracked symlinks stay out of the walk (gather .
                // skips them, switches leave them alone) because shelves and
                // snapshots can't yet record a change as a link. Tracked
                // ones join through `scan_tracked`; first-class untracked
                // links need a link kind in `shelf::WorkspaceChange`.
                // A dotfile the ignore rules exclude is settled: don't
                // offer it for confirmation.
                if name.starts_with('.')
                    && name != ".ivaldiignore"
                    && !crate::ignore::is_security_blocked(&rel_path)
                    && !ignore.rules_exclude(&rel_path, false)
                {
                    dotfiles.push(rel_path.clone());
                }
                if !ignore.is_walked_file_ignored(&rel_path) {
                    files.push(rel_path);
                }
            }
        }

        Ok(())
    }

    /// Gather (stage) files for the next seal.
    /// Reads file content, stores in CAS, and adds to staging area.
    ///
    /// Dotfiles require explicit confirmation via the `DotfileAllowlist`.
    /// Unconfirmed dotfiles are returned in `GatherResult::needs_confirmation`
    /// rather than being staged. Security-blocked files (`.env`, `.venv`)
    /// are always rejected with an error.
    pub fn gather(
        &mut self,
        paths: &[&str],
        allowlist: &DotfileAllowlist,
    ) -> Result<GatherResult, WorkspaceError> {
        self.gather_with_progress(paths, allowlist, &BTreeMap::new(), &mut |_| {})
    }

    /// Like [`Workspace::gather`], but invokes `on` with each gathered path
    /// right after its content is stored in the CAS. Used by the CLI to drive
    /// a progress bar during hashing.
    ///
    /// `tracked` is the parent tree's file list: a path already in it was
    /// confirmed when first sealed (here or by whichever peer sealed it), so
    /// it skips the dotfile prompt, and a tracked protected file (an imported
    /// `.env.example`) may be staged when named explicitly.
    pub fn gather_with_progress(
        &mut self,
        paths: &[&str],
        allowlist: &DotfileAllowlist,
        tracked: &BTreeMap<String, B3Hash>,
        on: &mut dyn FnMut(&str),
    ) -> Result<GatherResult, WorkspaceError> {
        let mut gathered = Vec::new();
        let mut needs_confirmation = Vec::new();
        let mut skipped = Vec::new();
        // Loaded lazily the first time a directory argument needs expanding.
        let mut ignore: Option<PatternCache> = None;

        for &path in paths {
            // Hard block: secrets and repository metadata are never staged.
            // The one exception is a protected file history already tracks,
            // named explicitly: its contents are sealed already.
            if crate::ignore::is_security_blocked(path)
                && (crate::ignore::is_reserved(path) || !tracked.contains_key(path))
            {
                return Err(WorkspaceError::SecurityBlocked(path.to_string()));
            }

            // Paths marked with `ivaldi skip` are never staged, even when
            // named explicitly; the caller reports them as a warning.
            if self.skipped.covers(path) {
                skipped.push(path.to_string());
                continue;
            }

            // Reaching it through a symlinked directory would stage bytes
            // from outside the working tree.
            let Some(full_path) = worktree_path(&self.work_dir, path) else {
                return Err(WorkspaceError::Io(std::io::Error::other(format!(
                    "'{path}' is beyond a symbolic link"
                ))));
            };
            // lstat: a symlink to a directory is staged as a link, not
            // expanded through.
            let metadata = match fs::symlink_metadata(&full_path) {
                Ok(meta) => meta,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(WorkspaceError::Io(e)),
            };

            // Dotfiles and dot-directories need explicit confirmation unless
            // already allowed. The trailing slash a user may type on a
            // directory is trimmed before extracting the basename.
            let basename = path
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or(path);
            if basename.starts_with('.')
                && basename != ".ivaldiignore"
                && !allowlist.is_allowed(path)
                && !tracked.contains_key(path)
            {
                needs_confirmation.push(path.to_string());
                continue;
            }

            // Directory arguments expand into the (non-ignored) files beneath
            // them, mirroring `gather .`. Without this, the fs::read in
            // stage_path would fail with "Is a directory (os error 21)".
            if metadata.is_dir() {
                let cache = &*ignore
                    .get_or_insert_with(|| crate::ignore::load_pattern_cache(&self.work_dir));
                for rel in self.expand_dir(path, cache, tracked)? {
                    if self.skipped.covers(&rel) {
                        continue;
                    }
                    gathered.push(rel);
                }
                continue;
            }

            gathered.push(path.to_string());
        }

        self.stage_paths(&gathered, on)?;
        Ok(GatherResult {
            gathered,
            needs_confirmation,
            skipped,
            protected: Vec::new(),
        })
    }

    /// Expand a directory argument into the workspace-relative paths of the
    /// non-ignored files beneath it, sorted. Mirrors `scan`'s traversal so
    /// ignore rules and dotfile exclusion apply exactly as for `gather .`.
    /// Returns an empty vec when the directory itself is ignored.
    fn expand_dir(
        &self,
        rel_dir: &str,
        cache: &PatternCache,
        tracked: &BTreeMap<String, B3Hash>,
    ) -> Result<Vec<String>, WorkspaceError> {
        let rel_dir = rel_dir.trim_end_matches('/');
        if cache.is_dir_ignored(rel_dir) {
            return Ok(Vec::new());
        }
        let mut files = Vec::new();
        self.scan_dir(
            &self.work_dir.join(rel_dir),
            rel_dir,
            cache,
            tracked,
            &mut files,
            &mut Vec::new(),
        )?;
        files.sort();
        Ok(files)
    }

    /// Prepare at most eight small files concurrently, bounded by a 16 MiB
    /// input-size budget per batch. Oversized files run alone. Publish staging
    /// entries and progress in input order only after object writes complete.
    fn stage_paths(
        &mut self,
        paths: &[String],
        on: &mut dyn FnMut(&str),
    ) -> Result<(), WorkspaceError> {
        use rayon::prelude::*;
        let mut offset = 0;
        while offset < paths.len() {
            let mut jobs = Vec::new();
            let mut bytes = 0u64;
            while offset + jobs.len() < paths.len() && jobs.len() < 8 {
                let rel = &paths[offset + jobs.len()];
                let full_path = self.work_dir.join(rel);
                let before = Stamp::read(&full_path);
                let size = match &before {
                    Some(stamp) => stamp.size(),
                    // No stamp: a symlink (size of its target text) or a
                    // platform without stamps. Never follow the link here.
                    None => fs::symlink_metadata(&full_path)
                        .map_err(WorkspaceError::Io)?
                        .len(),
                };
                if !jobs.is_empty() && bytes.saturating_add(size) > 16 * 1024 * 1024 {
                    break;
                }
                bytes = bytes.saturating_add(size);
                let cached = self.file_cache.borrow().lookup(rel, &before);
                jobs.push((full_path, before, cached));
            }
            let cas = self.cas;
            let prepare = |(path, before, cached): &(PathBuf, Option<Stamp>, Option<B3Hash>)| {
                prepare_file(cas, path, before.clone(), *cached)
            };
            // Cache hits are cheap metadata work; avoid waking the pool for
            // the common unchanged-workspace case.
            let prepared: Vec<_> = if jobs.len() == 1 || jobs.iter().all(|job| job.2.is_some()) {
                jobs.iter().map(prepare).collect()
            } else {
                jobs.par_iter().map(prepare).collect()
            };
            for (rel, result) in paths[offset..offset + jobs.len()].iter().zip(prepared) {
                self.stage_prepared(rel, result?, on);
            }
            offset += jobs.len();
        }
        Ok(())
    }

    fn stage_prepared(&mut self, rel: &str, file: PreparedFile, on: &mut dyn FnMut(&str)) {
        if let Some(observed) = file.observed {
            self.file_cache
                .borrow_mut()
                .record(rel, file.before, file.after, file.hash, observed);
        }
        on(rel);
        let mode = self.observable(file.mode);
        self.staging.stage_with_mode(rel, file.hash, mode);
    }

    fn stage_path(&mut self, rel: &str, on: &mut dyn FnMut(&str)) -> Result<(), WorkspaceError> {
        let full_path = self.work_dir.join(rel);
        let before = Stamp::read(&full_path);
        let cached = self.file_cache.borrow().lookup(rel, &before);
        let prepared = prepare_file(self.cas, &full_path, before, cached)?;
        self.stage_prepared(rel, prepared, on);
        Ok(())
    }

    /// Stage specific files unconditionally (used after user confirms dotfiles).
    /// Still rejects security-blocked files.
    pub fn gather_confirmed(&mut self, paths: &[&str]) -> Result<Vec<String>, WorkspaceError> {
        let mut gathered = Vec::new();
        // Loaded lazily the first time a confirmed directory needs expanding.
        let mut ignore: Option<PatternCache> = None;
        for &path in paths {
            if crate::ignore::is_security_blocked(path) {
                return Err(WorkspaceError::SecurityBlocked(path.to_string()));
            }

            // `ivaldi skip` wins over a dotfile confirmation.
            if self.skipped.covers(path) {
                continue;
            }

            // Reaching it through a symlinked directory would stage bytes
            // from outside the working tree.
            let Some(full_path) = worktree_path(&self.work_dir, path) else {
                return Err(WorkspaceError::Io(std::io::Error::other(format!(
                    "'{path}' is beyond a symbolic link"
                ))));
            };
            // lstat: a symlink to a directory is staged as a link, not
            // expanded through.
            let metadata = match fs::symlink_metadata(&full_path) {
                Ok(meta) => meta,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(WorkspaceError::Io(e)),
            };

            // A confirmed directory (e.g. a dot-directory the user approved at
            // the prompt) expands the same way as in `gather_with_progress`.
            if metadata.is_dir() {
                let cache = &*ignore
                    .get_or_insert_with(|| crate::ignore::load_pattern_cache(&self.work_dir));
                for rel in self.expand_dir(path, cache, &BTreeMap::new())? {
                    if self.skipped.covers(&rel) {
                        continue;
                    }
                    self.stage_path(&rel, &mut |_| {})?;
                    gathered.push(rel);
                }
                continue;
            }

            self.stage_path(path, &mut |_| {})?;
            gathered.push(path.to_string());
        }
        Ok(gathered)
    }

    /// Gather all files in the workspace (respecting ignore patterns).
    /// Dotfiles are auto-excluded by the ignore cache during scan.
    /// Returns a `GatherResult` with skipped dotfiles in `needs_confirmation`
    /// so the caller can report them to the user.
    /// Nothing is treated as tracked; with a parent tree use
    /// [`Workspace::gather_all_with_progress`].
    pub fn gather_all(&mut self, ignore: &PatternCache) -> Result<GatherResult, WorkspaceError> {
        self.gather_all_with_progress(ignore, &BTreeMap::new(), &mut |_| {})
    }

    /// Like [`Workspace::gather_all`] against the parent's `tracked` files
    /// (so tracked dotfiles are re-gathered), invoking `on` with each
    /// gathered path right after its content is stored in the CAS.
    pub fn gather_all_with_progress(
        &mut self,
        ignore: &PatternCache,
        tracked: &BTreeMap<String, B3Hash>,
        on: &mut dyn FnMut(&str),
    ) -> Result<GatherResult, WorkspaceError> {
        let (files, dotfiles) = self.scan_tracked(ignore, tracked)?;
        self.gather_scanned_with_progress(&files, dotfiles, tracked, on)
    }

    /// Reuse the CLI's scan for staging, deletion detection and progress.
    /// `files` must come from [`Workspace::scan_tracked`].
    pub fn gather_scanned_with_progress(
        &mut self,
        files: &[String],
        dotfiles: Vec<String>,
        tracked: &BTreeMap<String, B3Hash>,
        on: &mut dyn FnMut(&str),
    ) -> Result<GatherResult, WorkspaceError> {
        let allowlist = DotfileAllowlist::load(&self.ivaldi_dir);
        // A tracked protected file (an imported `.env.example`) is listed so
        // it never reads as deleted, but a bulk gather leaves it at its sealed
        // version: changes to it are staged only by name.
        let (protected, paths): (Vec<&String>, Vec<&String>) = files
            .iter()
            .filter(|p| !self.skipped.covers(p))
            .partition(|p| crate::ignore::is_security_blocked(p));
        let paths: Vec<&str> = paths.into_iter().map(String::as_str).collect();
        let result = self.gather_with_progress(&paths, &allowlist, tracked, on)?;
        Ok(GatherResult {
            gathered: result.gathered,
            needs_confirmation: dotfiles,
            skipped: result.skipped,
            protected: protected.into_iter().cloned().collect(),
        })
    }

    pub fn find_dotfiles(&self, ignore: &PatternCache) -> Result<Vec<String>, WorkspaceError> {
        self.scan_with_dotfiles(ignore)
            .map(|(_, dotfiles)| dotfiles)
    }

    /// Build a tree from currently staged files and return the root hash.
    ///
    /// Note: this builds a tree from the staging area in isolation, with no
    /// notion of a parent commit. Callers that want the tree of the *next
    /// seal* (= parent tree + staged additions − staged deletions) must use
    /// [`Self::build_seal_tree`] instead. This method remains useful for
    /// status previews and for tests that work in isolation.
    pub fn build_staged_tree(&self) -> Result<B3Hash, WorkspaceError> {
        let store = FsStore::new(self.cas);
        let mut file_map = BTreeMap::new();

        for (path, hash) in self.staging.staged_files() {
            let (_, content) = store.load_blob(*hash).map_err(WorkspaceError::FsMerkle)?;
            file_map.insert(path.clone(), content);
        }

        store
            .build_tree_from_map(&file_map)
            .map_err(WorkspaceError::FsMerkle)
    }

    /// Build the tree for the next seal: parent tree + staged additions
    /// minus staged deletions.
    ///
    /// Pass `None` for the very first seal in a brand-new repository. For
    /// every other seal, the parent tree must be supplied so that files not
    /// touched by the current staging area are inherited from the parent
    /// rather than silently dropped.
    pub fn build_seal_tree(&self, parent_tree: Option<B3Hash>) -> Result<B3Hash, WorkspaceError> {
        let store = FsStore::new(self.cas);
        // Modes ride along: an inherited file keeps its exec bit or symlink
        // mode instead of being flattened to a plain file.
        let mut file_map: BTreeMap<String, (B3Hash, u32)> = BTreeMap::new();

        if let Some(parent_hash) = parent_tree
            && parent_hash != B3Hash::ZERO
        {
            self.collect_tree_blobs(&store, parent_hash, "", &mut file_map)?;
        }

        for path in self.staging.staged_deletions() {
            file_map.remove(path);
        }
        for (path, hash) in self.staging.staged_files() {
            let parent = file_map.get(path).copied();
            // Unchanged content sealed whole before a format-3 migration
            // keeps its old hash rather than being re-encoded as a change.
            let hash = match parent {
                Some((parent_hash, _))
                    if parent_hash != *hash
                        && store
                            .same_content_as_unchunked(parent_hash, *hash)
                            .map_err(WorkspaceError::FsMerkle)? =>
                {
                    parent_hash
                }
                _ => *hash,
            };
            let mode = self
                .staging
                .staged_mode(path)
                .or_else(|| self.observable(disk_mode(&self.work_dir.join(path))))
                .or(parent.map(|(_, mode)| mode))
                .unwrap_or(fsmerkle::MODE_FILE);
            file_map.insert(path.clone(), (hash, mode));
        }

        store
            .build_tree_from_entries(&file_map)
            .map_err(WorkspaceError::FsMerkle)
    }

    /// List all blob paths in a stored tree as a `path → hash` map.
    ///
    /// Used by the gather command to detect deletions (paths present in the
    /// parent tree but missing from the working directory).
    pub fn list_tree_files(
        &self,
        tree_hash: B3Hash,
    ) -> Result<BTreeMap<String, B3Hash>, WorkspaceError> {
        let store = FsStore::new(self.cas);
        let mut files = BTreeMap::new();
        if tree_hash != B3Hash::ZERO {
            self.collect_tree_files(&store, tree_hash, "", &mut files)?;
        }
        Ok(files)
    }

    /// Public accessor for the working directory root.
    pub fn list_tree_files_matching(
        &self,
        tree_hash: B3Hash,
        paths: &[String],
    ) -> Result<BTreeMap<String, B3Hash>, WorkspaceError> {
        Ok(self
            .list_tree_blobs_matching(tree_hash, paths)?
            .into_iter()
            .map(|(path, (hash, _))| (path, hash))
            .collect())
    }

    /// Every blob path in a stored tree as `path → (hash, mode)`.
    pub fn list_tree_blobs(
        &self,
        tree_hash: B3Hash,
    ) -> Result<BTreeMap<String, (B3Hash, u32)>, WorkspaceError> {
        let store = FsStore::new(self.cas);
        let mut files = BTreeMap::new();
        if tree_hash != B3Hash::ZERO {
            self.collect_tree_blobs(&store, tree_hash, "", &mut files)?;
        }
        Ok(files)
    }

    /// [`Self::list_tree_files_matching`] with each blob's mode.
    pub fn list_tree_blobs_matching(
        &self,
        tree_hash: B3Hash,
        paths: &[String],
    ) -> Result<BTreeMap<String, (B3Hash, u32)>, WorkspaceError> {
        let store = FsStore::new(self.cas);
        let mut files = BTreeMap::new();
        for path in paths {
            let parts: Vec<_> = path
                .split('/')
                .filter(|s| !s.is_empty() && *s != ".")
                .collect();
            if parts.is_empty() || parts.contains(&"..") {
                return self.list_tree_blobs(tree_hash);
            }
            let mut root = tree_hash;
            for (i, part) in parts.iter().enumerate() {
                if root == B3Hash::ZERO {
                    break;
                }
                let tree = store.load_tree(root).map_err(WorkspaceError::FsMerkle)?;
                let Some(entry) = tree.entries.iter().find(|entry| entry.name == *part) else {
                    break;
                };
                if i + 1 == parts.len() {
                    if entry.kind == NodeKind::Tree {
                        self.collect_tree_blobs(&store, entry.hash, &parts.join("/"), &mut files)?;
                    } else {
                        files.insert(path.clone(), (entry.hash, entry.mode));
                    }
                } else if entry.kind == NodeKind::Tree {
                    root = entry.hash;
                } else {
                    break;
                }
            }
        }
        Ok(files)
    }

    /// Public accessor for the working directory root.
    pub fn work_dir(&self) -> &Path {
        &self.work_dir
    }

    /// Compute workspace status by comparing working directory against last seal tree.
    pub fn status(
        &self,
        last_tree: Option<B3Hash>,
        ignore: &PatternCache,
    ) -> Result<Vec<WorkspaceFile>, WorkspaceError> {
        // Build set of known files from last seal, with their modes.
        let mut known_blobs: BTreeMap<String, (B3Hash, u32)> = BTreeMap::new();
        if let Some(tree_hash) = last_tree
            && tree_hash != B3Hash::ZERO
        {
            let store = FsStore::new(self.cas);
            self.collect_tree_blobs(&store, tree_hash, "", &mut known_blobs)?;
        }
        let known_files: BTreeMap<String, B3Hash> = known_blobs
            .iter()
            .map(|(path, &(hash, _))| (path.clone(), hash))
            .collect();

        // Paths marked with `ivaldi skip` are hidden from status entirely.
        let disk_files: Vec<String> = self
            .scan_tracked(ignore, &known_files)?
            .0
            .into_iter()
            .filter(|path| !self.skipped.covers(path))
            .collect();
        let mut result = Vec::new();

        let disk_set: BTreeSet<&str> = disk_files.iter().map(|s| s.as_str()).collect();

        // Check each file on disk
        for path in &disk_files {
            let (current_hash, disk_mode) = self.hash_working_entry(path)?;

            let state = if self.staging.is_staged(path) {
                FileState::Staged
            } else if let Some(&(known_hash, known_mode)) = known_blobs.get(path.as_str()) {
                // A chmod is a change even when the bytes are not.
                let same_mode = disk_mode.is_none_or(|mode| mode == known_mode);
                if same_mode
                    && (known_hash == current_hash || self.matches_unchunked(path, known_hash)?)
                {
                    FileState::Unmodified
                } else {
                    FileState::Modified
                }
            } else {
                FileState::Untracked
            };

            result.push(WorkspaceFile {
                path: path.clone(),
                state,
                hash: Some(current_hash),
            });
        }

        // Check for deleted files (in last seal but not on disk). Skipped
        // paths never report as deleted even though the filtered scan above
        // doesn't list them.
        for (path, hash) in &known_files {
            if !disk_set.contains(path.as_str()) && !self.skipped.covers(path) {
                result.push(WorkspaceFile {
                    path: path.clone(),
                    state: FileState::Deleted,
                    hash: Some(*hash),
                });
            }
        }

        self.file_cache.borrow_mut().save(&self.ivaldi_dir);
        result.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(result)
    }

    /// Hash a working file with bounded memory (repeated status/gather share
    /// the stat cache), plus its tree mode on disk from the same lstat. The
    /// mode is `None` where it can't be observed (no exec bits on this
    /// platform), and then never counts as a change.
    fn hash_working_entry(&self, path: &str) -> Result<(B3Hash, Option<u32>), WorkspaceError> {
        let full_path = self.work_dir.join(path);
        let before = Stamp::read(&full_path);
        // No stamp: a symlink (hashed as its target text, nothing to cache
        // by) or a platform without stamps.
        if before.is_none()
            && let Some(target) = symlink_bytes(&full_path)?
        {
            return Ok((
                BlobNode::hash_content(&target),
                Some(fsmerkle::MODE_SYMLINK),
            ));
        }
        let mode = self.observable(before.as_ref().map(Stamp::tree_mode));
        if let Some(hash) = self.file_cache.borrow().lookup(path, &before) {
            return Ok((hash, mode));
        }
        let observed = FileCache::now();
        let mut file = fs::File::open(&full_path).map_err(WorkspaceError::Io)?;
        let size = file.metadata().map_err(WorkspaceError::Io)?.len();
        let hash = if FsStore::new(self.cas).chunks_file(size) {
            chunk_file(&mut file, size, None, &full_path)?
        } else {
            hash_whole_file(&mut file, size, &full_path)?
        };
        let after = Stamp::read(&full_path);
        if before != after {
            return Err(WorkspaceError::Io(std::io::Error::other(format!(
                "file changed while hashing: {path}"
            ))));
        }
        self.file_cache
            .borrow_mut()
            .record(path, before, after, hash, observed);
        Ok((hash, mode))
    }

    /// Whether the working file at `path` holds the content of `known`,
    /// given that its current-encoding hash did not match. True only for a
    /// large file sealed whole before a format-3 migration: its bytes are
    /// hashed the old way once, and a match is cached so later checks are
    /// a stat again.
    fn matches_unchunked(&self, path: &str, known: B3Hash) -> Result<bool, WorkspaceError> {
        let store = FsStore::new(self.cas);
        let Some(size) = store.unchunked_large_blob_size(known)? else {
            return Ok(false);
        };
        let full_path = self.work_dir.join(path);
        let before = Stamp::read(&full_path);
        let observed = FileCache::now();
        let mut file = fs::File::open(&full_path).map_err(WorkspaceError::Io)?;
        if file.metadata().map_err(WorkspaceError::Io)?.len() != size {
            return Ok(false);
        }
        if hash_whole_file(&mut file, size, &full_path)? != known {
            return Ok(false);
        }
        let after = Stamp::read(&full_path);
        if before == after {
            self.file_cache
                .borrow_mut()
                .record(path, before, after, known, observed);
        }
        Ok(true)
    }

    /// Materialize a tree hash to the working directory.
    ///
    /// Writes any files in `tree_hash` that differ from disk and removes
    /// non-ignored files that aren't in the tree. Ignored files (build
    /// artifacts, editor swap files, etc.) are left untouched so a timeline
    /// switch doesn't wipe out unrelated working state.
    ///
    /// Use [`Self::materialize_from`] when the head is moving off another
    /// tree, so files only that tree tracked (dotfiles included) go too.
    pub fn materialize(&self, tree_hash: B3Hash) -> Result<(), WorkspaceError> {
        self.materialize_from(None, tree_hash)
    }

    /// Materialize `tree_hash` over a working tree that was checked out at
    /// `from`. Paths `from` tracks that `tree_hash` lacks are removed even
    /// when the ignore rules hide them (a tracked dotfile, say).
    pub fn materialize_from(
        &self,
        from: Option<B3Hash>,
        tree_hash: B3Hash,
    ) -> Result<(), WorkspaceError> {
        let ignore = crate::ignore::load_pattern_cache(&self.work_dir);
        self.materialize_with_ignore(from, tree_hash, &ignore)
    }

    /// Like [`Self::materialize_from`] but with a caller-supplied ignore cache.
    pub fn materialize_with_ignore(
        &self,
        from: Option<B3Hash>,
        tree_hash: B3Hash,
        ignore: &PatternCache,
    ) -> Result<(), WorkspaceError> {
        let store = FsStore::new(self.cas);
        let target_files = store.tree_blobs(Some(tree_hash))?;

        let mut from_files = BTreeMap::new();
        if let Some(from) = from
            && from != B3Hash::ZERO
        {
            self.collect_tree_files(&store, from, "", &mut from_files)?;
        }

        let (current_files, _) = self.scan_tracked(ignore, &from_files)?;
        let candidates: BTreeSet<_> = current_files.iter().chain(from_files.keys()).collect();
        for path in candidates {
            if !target_files.contains_key(path) {
                remove_worktree_file(&self.work_dir, path)?;
            }
        }

        for (path, (hash, mode)) in target_files {
            Self::materialize_entry(&store, &self.work_dir, &path, hash, mode)?;
        }

        Ok(())
    }

    /// Collect all blob file paths and hashes from a tree recursively.
    fn collect_tree_files(
        &self,
        store: &FsStore<'_>,
        tree_hash: B3Hash,
        prefix: &str,
        files: &mut BTreeMap<String, B3Hash>,
    ) -> Result<(), WorkspaceError> {
        let tree = store
            .load_tree(tree_hash)
            .map_err(WorkspaceError::FsMerkle)?;

        for entry in &tree.entries {
            let path = if prefix.is_empty() {
                entry.name.clone()
            } else {
                format!("{}/{}", prefix, entry.name)
            };

            match entry.kind {
                NodeKind::Blob => {
                    files.insert(path, entry.hash);
                }
                NodeKind::Tree => {
                    self.collect_tree_files(store, entry.hash, &path, files)?;
                }
            }
        }

        Ok(())
    }

    /// Collect all blob file paths with their hash and mode, recursively.
    fn collect_tree_blobs(
        &self,
        store: &FsStore<'_>,
        tree_hash: B3Hash,
        prefix: &str,
        files: &mut BTreeMap<String, (B3Hash, u32)>,
    ) -> Result<(), WorkspaceError> {
        let tree = store
            .load_tree(tree_hash)
            .map_err(WorkspaceError::FsMerkle)?;

        for entry in &tree.entries {
            let path = if prefix.is_empty() {
                entry.name.clone()
            } else {
                format!("{}/{}", prefix, entry.name)
            };

            match entry.kind {
                NodeKind::Blob => {
                    files.insert(path, (entry.hash, entry.mode));
                }
                NodeKind::Tree => {
                    self.collect_tree_blobs(store, entry.hash, &path, files)?;
                }
            }
        }

        Ok(())
    }

    pub(crate) fn materialize_entry(
        store: &FsStore<'_>,
        work_dir: &Path,
        path: &str,
        hash: B3Hash,
        mode: u32,
    ) -> Result<(), WorkspaceError> {
        let Some(full_path) = writable_worktree_path(work_dir, path)? else {
            return Ok(());
        };
        // A former directory can be replaced once its tracked children
        // are gone. A nonempty directory may contain ignored user files.
        if fs::symlink_metadata(&full_path).is_ok_and(|m| m.is_dir()) {
            fs::remove_dir(&full_path).map_err(|e| io_at(&full_path, e))?;
        }
        if mode != fsmerkle::MODE_SYMLINK && store.is_chunked_blob(hash)? {
            return Self::write_chunked_entry(store, &full_path, hash, mode);
        }
        let (_, content) = store.load_blob(hash)?;
        Self::write_entry(&full_path, &content, mode)
    }

    /// Write a single materialized entry to disk, honoring its file mode:
    /// symlinks become real symlinks, executables get the exec bit set.
    /// On non-unix platforms the content is written as a plain file.
    fn write_entry(
        full_path: &std::path::Path,
        content: &[u8],
        mode: u32,
    ) -> Result<(), WorkspaceError> {
        let is_symlink = fs::symlink_metadata(full_path).is_ok_and(|m| m.file_type().is_symlink());
        #[cfg(unix)]
        if mode == fsmerkle::MODE_SYMLINK {
            use std::os::unix::ffi::OsStrExt;
            let target = std::ffi::OsStr::from_bytes(content);
            if is_symlink && fs::read_link(full_path).is_ok_and(|p| p.as_os_str() == target) {
                return Ok(());
            }
            if fs::symlink_metadata(full_path).is_ok() {
                fs::remove_file(full_path).map_err(|e| io_at(full_path, e))?;
            }
            std::os::unix::fs::symlink(target, full_path).map_err(|e| io_at(full_path, e))?;
            return Ok(());
        }

        if is_symlink {
            fs::remove_file(full_path).map_err(|e| io_at(full_path, e))?;
        }
        if is_symlink || !fs::read(full_path).is_ok_and(|existing| existing == content) {
            write_worktree_file(full_path, content)?;
        }
        #[cfg(unix)]
        set_file_mode(full_path, mode)?;
        #[cfg(not(unix))]
        let _ = mode;
        Ok(())
    }

    /// Like [`Self::write_entry`] for a chunked (large, regular or
    /// executable) file: streamed from the store to disk, and skipped when
    /// the file there already hashes to the same tree.
    fn write_chunked_entry(
        store: &FsStore<'_>,
        full_path: &Path,
        hash: B3Hash,
        mode: u32,
    ) -> Result<(), WorkspaceError> {
        let is_symlink = full_path
            .symlink_metadata()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        let unchanged = !is_symlink
            && match fs::File::open(full_path) {
                Ok(mut file) => {
                    let size = file.metadata().map_err(WorkspaceError::Io)?.len();
                    store.chunks_file(size)
                        && chunk_file(&mut file, size, None, full_path).ok() == Some(hash)
                }
                Err(_) => false,
            };
        if !unchanged {
            if is_symlink {
                fs::remove_file(full_path).map_err(|e| io_at(full_path, e))?;
            }
            let write = |file: &mut fs::File| -> Result<(), WorkspaceError> {
                let mut out = std::io::BufWriter::new(file);
                store.write_blob_to(hash, &mut out).map_err(|e| match e {
                    fsmerkle::FsMerkleError::Cas(CasError::Io(e)) => io_at(full_path, e).into(),
                    other => WorkspaceError::FsMerkle(other),
                })?;
                std::io::Write::flush(&mut out).map_err(|e| io_at(full_path, e))?;
                Ok(())
            };
            match fs::File::create(full_path) {
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    crate::atomic_io::atomic_write_with(full_path, false, write).map_err(|e| {
                        match e {
                            WorkspaceError::Io(e) => WorkspaceError::Io(io_at(full_path, e)),
                            other => other,
                        }
                    })?;
                }
                result => write(&mut result.map_err(|e| io_at(full_path, e))?)?,
            }
        }

        #[cfg(unix)]
        set_file_mode(full_path, mode)?;
        #[cfg(not(unix))]
        let _ = mode;
        Ok(())
    }

    /// Save workspace state to disk.
    pub fn save(&self) -> Result<(), WorkspaceError> {
        self.file_cache.borrow_mut().save(&self.ivaldi_dir);
        self.staging
            .save(&self.ivaldi_dir)
            .map_err(WorkspaceError::Io)
    }

    /// Capture working-tree changes vs `base_tree` for auto-shelving.
    ///
    /// For Modified and Untracked files, the disk content is hashed into the
    /// CAS so the bytes survive a subsequent `materialize` (which will
    /// overwrite the working tree). For Deleted files only the path is
    /// recorded — the original bytes are recoverable from `base_tree` itself.
    pub fn capture_changes(
        &self,
        base_tree: Option<B3Hash>,
        ignore: &PatternCache,
    ) -> Result<Vec<crate::shelf::WorkspaceChange>, WorkspaceError> {
        let store = FsStore::new(self.cas);
        let mut known_blobs: BTreeMap<String, (B3Hash, u32)> = BTreeMap::new();
        if let Some(tree_hash) = base_tree
            && tree_hash != B3Hash::ZERO
        {
            self.collect_tree_blobs(&store, tree_hash, "", &mut known_blobs)?;
        }
        let known_files: BTreeMap<String, B3Hash> = known_blobs
            .iter()
            .map(|(path, &(hash, _))| (path.clone(), hash))
            .collect();

        let (disk_files, _) = self.scan_tracked(ignore, &known_files)?;
        let disk_set: BTreeSet<&str> = disk_files.iter().map(|s| s.as_str()).collect();

        let mut changes = Vec::new();

        for path in &disk_files {
            // Snapshots run this ahead of every workspace-rewriting command,
            // so the common case — an unchanged file — must cost a stat, not
            // a read. Only content that actually has to be saved is loaded.
            let known = known_blobs.get(path.as_str()).copied();
            let (same_content, disk_mode) = match known {
                Some((known_hash, _)) => {
                    let (working_hash, mode) = self.hash_working_entry(path)?;
                    let same =
                        known_hash == working_hash || self.matches_unchunked(path, known_hash)?;
                    (same, mode)
                }
                // Untracked: its bytes are read below anyway, so hashing them
                // here too would read the file twice. One lstat gives the mode.
                None => (false, self.observable(disk_mode(&self.work_dir.join(path)))),
            };
            // The mode to record, if a plain restore would not reproduce it.
            // Content is restored by writing bytes over the base's file (or a
            // fresh plain file), so any non-plain mode alongside new content
            // is recorded; with unchanged content, only an actual chmod is.
            let mode_change = disk_mode.filter(|&mode| {
                let known_mode = known.map_or(fsmerkle::MODE_FILE, |(_, m)| m);
                if same_content {
                    mode != known_mode
                } else {
                    mode != fsmerkle::MODE_FILE || known_mode != fsmerkle::MODE_FILE
                }
            });
            if same_content {
                if let Some(mode) = mode_change {
                    changes.push(crate::shelf::WorkspaceChange::Mode {
                        path: path.clone(),
                        mode,
                    });
                }
                continue;
            }

            let full_path = self.work_dir.join(path);
            let content = read_working_bytes(&full_path).map_err(WorkspaceError::Io)?;
            let current_hash = store
                .blob_hash(&content)
                .map_err(WorkspaceError::FsMerkle)?;

            match known_files.get(path.as_str()) {
                Some(known_hash) if *known_hash == current_hash => {
                    // Unmodified — nothing to capture.
                }
                Some(_) => {
                    // Modified — store blob in CAS so it survives materialize.
                    store.put_blob(&content).map_err(WorkspaceError::FsMerkle)?;
                    changes.push(crate::shelf::WorkspaceChange::Modified {
                        path: path.clone(),
                        hash: current_hash,
                    });
                }
                None => {
                    // Untracked — store blob and record.
                    store.put_blob(&content).map_err(WorkspaceError::FsMerkle)?;
                    changes.push(crate::shelf::WorkspaceChange::Untracked {
                        path: path.clone(),
                        hash: current_hash,
                    });
                }
            }
            // After its content, so a restore writes the bytes first.
            if let Some(mode) = mode_change {
                changes.push(crate::shelf::WorkspaceChange::Mode {
                    path: path.clone(),
                    mode,
                });
            }
        }

        // Files in the base tree but missing from disk are Deleted.
        for path in known_files.keys() {
            if !disk_set.contains(path.as_str()) {
                changes.push(crate::shelf::WorkspaceChange::Deleted { path: path.clone() });
            }
        }

        self.file_cache.borrow_mut().save(&self.ivaldi_dir);
        Ok(changes)
    }

    /// Re-apply previously-captured working-tree changes after switching to
    /// a timeline. Called after `materialize` has written the target tip
    /// tree to disk.
    pub fn apply_changes(
        &self,
        changes: &[crate::shelf::WorkspaceChange],
    ) -> Result<(), WorkspaceError> {
        let store = FsStore::new(self.cas);
        for change in changes {
            match change {
                crate::shelf::WorkspaceChange::Modified { path, hash }
                | crate::shelf::WorkspaceChange::Untracked { path, hash } => {
                    let (_, content) = store.load_blob(*hash).map_err(WorkspaceError::FsMerkle)?;
                    let Some(full_path) = writable_worktree_path(&self.work_dir, path)? else {
                        continue;
                    };
                    // Never write through a link `materialize` just put here:
                    // its target may be outside the working tree. A change
                    // that is itself a link is re-linked by its `Mode` entry.
                    if fs::symlink_metadata(&full_path).is_ok_and(|m| m.file_type().is_symlink()) {
                        fs::remove_file(&full_path).map_err(|e| io_at(&full_path, e))?;
                    }
                    write_worktree_file(&full_path, &content)?;
                }
                crate::shelf::WorkspaceChange::Mode { path, mode } => {
                    if let Some(full_path) = worktree_path(&self.work_dir, path) {
                        apply_mode(&full_path, *mode)?;
                    }
                }
                crate::shelf::WorkspaceChange::Deleted { path } => {
                    remove_worktree_file(&self.work_dir, path)?;
                }
            }
        }
        Ok(())
    }
}

/// Result of a gather operation, separating successfully gathered files
/// from dotfiles that require explicit user confirmation.
#[derive(Debug, Clone)]
pub struct GatherResult {
    /// Files that were successfully staged.
    pub gathered: Vec<String>,
    /// Dotfiles that need explicit user confirmation before staging.
    pub needs_confirmation: Vec<String>,
    /// Explicitly requested paths refused because they are marked with
    /// `ivaldi skip`. Bulk scans exclude skipped paths silently instead.
    pub skipped: Vec<String>,
    /// Tracked protected files (`.env.example`) a bulk gather left alone;
    /// they are staged only when named.
    pub protected: Vec<String>,
}

/// Manages the persistent allowlist of dotfiles the user has explicitly
/// confirmed for staging. Stored in `.ivaldi/dotfile-allowlist`.
pub struct DotfileAllowlist {
    allowed: BTreeSet<String>,
    path: PathBuf,
}

impl DotfileAllowlist {
    pub fn load(ivaldi_dir: &Path) -> Self {
        let path = ivaldi_dir.join("dotfile-allowlist");
        let allowed = match fs::read_to_string(&path) {
            Ok(content) => content
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect(),
            Err(_) => BTreeSet::new(),
        };
        Self { allowed, path }
    }

    pub fn is_allowed(&self, path: &str) -> bool {
        self.allowed.contains(path)
    }

    pub fn allow(&mut self, path: &str) {
        self.allowed.insert(path.to_string());
    }

    pub fn save(&self) -> Result<(), std::io::Error> {
        let content: String = self.allowed.iter().map(|s| format!("{}\n", s)).collect();
        crate::atomic_io::atomic_write(&self.path, content.as_bytes())
    }
}

/// Manages the persistent set of paths temporarily excluded from staging
/// (`ivaldi skip` / `ivaldi unskip`). Stored in `.ivaldi/skipped`, one path
/// per line. The file is repo-local and never committed, so the exclusion
/// never leaks to clones or remotes.
pub struct SkipSet {
    paths: BTreeSet<String>,
    path: PathBuf,
}

impl SkipSet {
    pub fn load(ivaldi_dir: &Path) -> Self {
        let path = ivaldi_dir.join("skipped");
        let paths = match fs::read_to_string(&path) {
            Ok(content) => content
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect(),
            Err(_) => BTreeSet::new(),
        };
        Self { paths, path }
    }

    /// True when `path` is excluded from staging: either an exact entry or
    /// covered by a skipped directory prefix.
    pub fn covers(&self, path: &str) -> bool {
        self.paths
            .iter()
            .any(|entry| path == entry || path.starts_with(&format!("{}/", entry)))
    }

    pub fn add(&mut self, path: &str) {
        self.paths.insert(path.to_string());
    }

    /// Remove a path from the set. Returns true if it was present.
    pub fn remove(&mut self, path: &str) -> bool {
        self.paths.remove(path)
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &String> {
        self.paths.iter()
    }

    pub fn save(&self) -> Result<(), std::io::Error> {
        let content: String = self.paths.iter().map(|s| format!("{}\n", s)).collect();
        crate::atomic_io::atomic_write(&self.path, content.as_bytes())
    }
}

/// Workspace errors.
#[derive(Debug, thiserror::Error)]
pub enum WorkspaceError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("CAS error: {0}")]
    Cas(#[from] CasError),
    #[error("filesystem merkle error: {0}")]
    FsMerkle(#[from] fsmerkle::FsMerkleError),
    #[error("security blocked: {0} matches a protected pattern and cannot be staged")]
    SecurityBlocked(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cas::MemoryCas;
    use crate::ignore::PatternCache;

    fn setup_workspace() -> (tempfile::TempDir, MemoryCas) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".ivaldi")).unwrap();
        (dir, MemoryCas::new())
    }

    fn empty_allowlist(dir: &tempfile::TempDir) -> DotfileAllowlist {
        DotfileAllowlist::load(&dir.path().join(".ivaldi"))
    }

    #[test]
    #[cfg(unix)]
    fn cache_reuses_stable_hash_but_detects_restored_timestamp_edit() {
        let (dir, cas) = setup_workspace();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        // Settle both mtime and ctime beyond the cache's conservative window.
        std::thread::sleep(std::time::Duration::from_secs(4));
        let meta = dir.path().join(".ivaldi");
        let ws = Workspace::new(&cas, dir.path(), &meta);
        let ignore = PatternCache::new(&[]);
        assert_eq!(
            ws.status(None, &ignore).unwrap()[0].hash,
            Some(BlobNode::hash_content(b"old"))
        );
        let cache_path = meta.join("workspace-cache-v1");
        let cache_modified = fs::metadata(&cache_path).unwrap().modified().unwrap();
        let mut ws = Workspace::new(&cas, dir.path(), &meta);
        ws.status(None, &ignore).unwrap();
        assert_eq!(
            fs::metadata(&cache_path).unwrap().modified().unwrap(),
            cache_modified
        );
        // Status did not store a blob: gather must still create the CAS object.
        ws.gather(&["file"], &empty_allowlist(&dir)).unwrap();
        assert!(cas.has(BlobNode::hash_content(b"old")).unwrap());
        fs::write(&path, b"new").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert_eq!(
            ws.status(None, &ignore).unwrap()[0].hash,
            Some(BlobNode::hash_content(b"new"))
        );
        ws.gather(&["file"], &empty_allowlist(&dir)).unwrap();
        assert_eq!(
            ws.staging.staged_files()["file"],
            BlobNode::hash_content(b"new")
        );
    }

    #[test]
    fn explicit_parent_lookup_only_loads_requested_subtrees() {
        let (dir, cas) = setup_workspace();
        let store = FsStore::new(&cas);
        let (wanted, _) = store.put_blob(b"wanted").unwrap();
        let root = store
            .put_tree(vec![
                Entry {
                    name: "wanted".into(),
                    mode: MODE_FILE,
                    kind: NodeKind::Blob,
                    hash: wanted,
                },
                // Deliberately absent subtree: unrelated paths need not be opened.
                Entry {
                    name: "unrelated".into(),
                    mode: MODE_DIR,
                    kind: NodeKind::Tree,
                    hash: B3Hash::digest(b"absent"),
                },
            ])
            .unwrap();
        let ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let files = ws
            .list_tree_files_matching(root, &["wanted".into()])
            .unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files["wanted"], wanted);
    }

    #[test]
    fn repeat_gather_performs_no_cas_puts() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct CountedCas {
            inner: MemoryCas,
            puts: AtomicUsize,
        }
        impl Cas for CountedCas {
            fn put(&self, hash: B3Hash, bytes: &[u8]) -> Result<(), CasError> {
                self.puts.fetch_add(1, Ordering::Relaxed);
                self.inner.put(hash, bytes)
            }
            fn get(&self, hash: B3Hash) -> Result<Vec<u8>, CasError> {
                self.inner.get(hash)
            }
            fn has(&self, hash: B3Hash) -> Result<bool, CasError> {
                self.inner.has(hash)
            }
        }
        let (dir, inner) = setup_workspace();
        let cas = CountedCas {
            inner,
            puts: AtomicUsize::new(0),
        };
        for i in 0..20 {
            fs::write(dir.path().join(format!("f{i}")), format!("contents {i}")).unwrap();
        }
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let ignore = PatternCache::new(&[]);
        ws.gather_all(&ignore).unwrap();
        assert_eq!(cas.puts.swap(0, Ordering::Relaxed), 20);
        let original = ws.staging.staged_files().clone();
        ws.gather_all(&ignore).unwrap();
        assert_eq!(cas.puts.load(Ordering::Relaxed), 0);
        assert_eq!(ws.staging.staged_files(), &original);
    }

    #[test]
    fn staging_area_basic() {
        let mut staging = StagingArea::new();
        assert!(staging.is_empty());

        let hash = B3Hash::digest(b"content");
        staging.stage("file.txt", hash);
        assert_eq!(staging.len(), 1);
        assert!(staging.is_staged("file.txt"));
        assert!(!staging.is_staged("other.txt"));

        staging.unstage("file.txt");
        assert!(staging.is_empty());
    }

    #[test]
    fn staging_area_clear() {
        let mut staging = StagingArea::new();
        staging.stage("a.txt", B3Hash::digest(b"a"));
        staging.stage("b.txt", B3Hash::digest(b"b"));
        assert_eq!(staging.len(), 2);

        staging.clear();
        assert!(staging.is_empty());
    }

    #[test]
    fn staging_area_save_load() {
        let dir = tempfile::tempdir().unwrap();
        let ivaldi_dir = dir.path().join(".ivaldi");
        fs::create_dir_all(&ivaldi_dir).unwrap();

        let mut staging = StagingArea::new();
        staging.stage("file.txt", B3Hash::digest(b"content"));
        staging.stage("src/main.rs", B3Hash::digest(b"fn main()"));
        staging.save(&ivaldi_dir).unwrap();

        let loaded = StagingArea::load(&ivaldi_dir);
        assert_eq!(loaded.len(), 2);
        assert!(loaded.is_staged("file.txt"));
        assert!(loaded.is_staged("src/main.rs"));
    }

    #[test]
    fn staging_area_load_tolerates_truncated_file() {
        // A crash mid-write could historically truncate the stage file.
        // load() must skip bad lines without panicking.
        let dir = tempfile::tempdir().unwrap();
        let ivaldi_dir = dir.path().join(".ivaldi");
        fs::create_dir_all(ivaldi_dir.join("stage")).unwrap();

        let good_hash = B3Hash::digest(b"content");
        let content = format!("{} file.txt\ndel old.txt\nabc12", good_hash);
        fs::write(ivaldi_dir.join("stage/files"), content).unwrap();

        let loaded = StagingArea::load(&ivaldi_dir);
        assert!(loaded.is_staged("file.txt"));
        assert!(loaded.is_staged_for_deletion("old.txt"));
        assert_eq!(loaded.len(), 2);
    }

    #[test]
    fn staging_area_deletion_and_addition_are_mutually_exclusive() {
        let mut staging = StagingArea::new();
        let h = B3Hash::digest(b"x");

        staging.stage("X", h);
        assert!(staging.is_staged("X"));
        assert!(!staging.is_staged_for_deletion("X"));

        staging.stage_deletion("X");
        assert!(!staging.is_staged("X"));
        assert!(staging.is_staged_for_deletion("X"));

        staging.stage("X", h);
        assert!(staging.is_staged("X"));
        assert!(!staging.is_staged_for_deletion("X"));
    }

    #[test]
    fn normalize_rel_path_drops_dot_and_empty_components() {
        assert_eq!(normalize_rel_path("./scripts/bench.sh"), "scripts/bench.sh");
        assert_eq!(normalize_rel_path("a//b/./c/"), "a/b/c");
        assert_eq!(normalize_rel_path("src/main.rs"), "src/main.rs");
        assert_eq!(normalize_rel_path("./"), ".");
        assert_eq!(normalize_rel_path("."), ".");
    }

    #[test]
    fn staging_area_normalizes_dot_slash_paths() {
        let mut staging = StagingArea::new();
        let h = B3Hash::digest(b"x");
        staging.stage("./scripts/bench.sh", h);
        staging.stage("scripts/bench.sh", h);
        assert_eq!(staging.len(), 1);
        assert!(staging.staged_files().contains_key("scripts/bench.sh"));
        assert!(staging.is_staged("./scripts/bench.sh"));
        assert!(staging.unstage("./scripts/bench.sh"));
        assert!(staging.is_empty());
    }

    #[test]
    fn staging_area_load_collapses_dot_slash_duplicates() {
        // Older gathers stored `./path` verbatim beside `path`; seal then
        // failed with `invalid filename: "."`. Loading must heal that.
        let dir = tempfile::tempdir().unwrap();
        let ivaldi_dir = dir.path().join(".ivaldi");
        fs::create_dir_all(ivaldi_dir.join("stage")).unwrap();

        let h = B3Hash::digest(b"content");
        let content = format!("{h} ./scripts/bench.sh\n{h} scripts/bench.sh\ndel ./old.txt\n");
        fs::write(ivaldi_dir.join("stage/files"), content).unwrap();

        let loaded = StagingArea::load(&ivaldi_dir);
        assert_eq!(loaded.len(), 2);
        assert!(loaded.staged_files().contains_key("scripts/bench.sh"));
        assert!(loaded.staged_deletions().contains("old.txt"));
    }

    #[test]
    fn staging_area_unstage_handles_deletion() {
        let mut staging = StagingArea::new();
        staging.stage_deletion("doomed.txt");
        assert!(staging.is_staged_for_deletion("doomed.txt"));
        assert!(staging.unstage("doomed.txt"));
        assert!(staging.is_empty());
    }

    #[test]
    fn staging_area_save_load_round_trips_deletions() {
        let dir = tempfile::tempdir().unwrap();
        let ivaldi_dir = dir.path().join(".ivaldi");
        fs::create_dir_all(&ivaldi_dir).unwrap();

        let mut staging = StagingArea::new();
        staging.stage("file.txt", B3Hash::digest(b"content"));
        staging.stage_deletion("old.txt");
        staging.stage_deletion("legacy/dir.json");
        staging.save(&ivaldi_dir).unwrap();

        let loaded = StagingArea::load(&ivaldi_dir);
        assert_eq!(loaded.len(), 3);
        assert!(loaded.is_staged("file.txt"));
        assert!(loaded.is_staged_for_deletion("old.txt"));
        assert!(loaded.is_staged_for_deletion("legacy/dir.json"));
    }

    #[test]
    fn scan_workspace() {
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join("file.txt"), "hello").unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/main.rs"), "fn main()").unwrap();

        let ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let ignore = PatternCache::new(&[]);
        let files = ws.scan(&ignore).unwrap();

        assert!(files.contains(&"file.txt".to_string()));
        assert!(files.contains(&"src/main.rs".to_string()));
    }

    #[test]
    fn scan_skips_ivaldi_dir() {
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join("file.txt"), "hello").unwrap();
        fs::write(dir.path().join(".ivaldi/config"), "data").unwrap();

        let ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let ignore = PatternCache::new(&[]);
        let files = ws.scan(&ignore).unwrap();

        assert!(files.contains(&"file.txt".to_string()));
        assert!(!files.iter().any(|f| f.starts_with(".ivaldi")));
    }

    #[test]
    fn scan_respects_ignore() {
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join("file.txt"), "hello").unwrap();
        fs::write(dir.path().join("debug.log"), "log data").unwrap();

        let ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let ignore = PatternCache::new(&["*.log"]);
        let files = ws.scan(&ignore).unwrap();

        assert!(files.contains(&"file.txt".to_string()));
        assert!(!files.contains(&"debug.log".to_string()));
    }

    #[test]
    fn gather_files() {
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join("file.txt"), "hello").unwrap();

        let allowlist = empty_allowlist(&dir);
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let result = ws.gather(&["file.txt"], &allowlist).unwrap();

        assert_eq!(result.gathered, vec!["file.txt"]);
        assert!(result.needs_confirmation.is_empty());
        assert!(ws.staging.is_staged("file.txt"));
        assert_eq!(cas.len(), 1); // Content stored in CAS
    }

    #[test]
    fn gather_expands_directory_argument() {
        let (dir, cas) = setup_workspace();
        fs::create_dir_all(dir.path().join("solutions/01_variables")).unwrap();
        fs::write(dir.path().join("solutions/a.oxi"), "a").unwrap();
        fs::write(dir.path().join("solutions/01_variables/b.oxi"), "b").unwrap();
        // A sibling file outside the directory must not be gathered.
        fs::write(dir.path().join("outside.oxi"), "x").unwrap();

        let allowlist = empty_allowlist(&dir);
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        // Trailing slash, as a user would type it, must not corrupt paths.
        let result = ws.gather(&["solutions/"], &allowlist).unwrap();

        assert_eq!(
            result.gathered,
            vec!["solutions/01_variables/b.oxi", "solutions/a.oxi"]
        );
        assert!(ws.staging.is_staged("solutions/a.oxi"));
        assert!(ws.staging.is_staged("solutions/01_variables/b.oxi"));
        assert!(!ws.staging.is_staged("outside.oxi"));
    }

    #[test]
    fn gather_dot_directory_needs_confirmation() {
        let (dir, cas) = setup_workspace();
        fs::create_dir_all(dir.path().join(".github/workflows")).unwrap();
        fs::write(dir.path().join(".github/workflows/ci.yml"), "ci").unwrap();

        let allowlist = empty_allowlist(&dir);
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let result = ws.gather(&[".github/"], &allowlist).unwrap();

        // A dot-directory is held for confirmation, not expanded outright.
        assert!(result.gathered.is_empty());
        assert_eq!(result.needs_confirmation, vec![".github/"]);
        assert!(!ws.staging.is_staged(".github/workflows/ci.yml"));

        // Confirming expands it, staging the non-dot files beneath.
        let confirmed = ws.gather_confirmed(&[".github/"]).unwrap();
        assert_eq!(confirmed, vec![".github/workflows/ci.yml"]);
        assert!(ws.staging.is_staged(".github/workflows/ci.yml"));
    }

    #[test]
    fn gather_with_progress_fires_callback_per_file() {
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join("a.txt"), "aaa").unwrap();
        fs::write(dir.path().join("b.txt"), "bbb").unwrap();
        fs::write(dir.path().join("c.txt"), "ccc").unwrap();

        let allowlist = empty_allowlist(&dir);
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));

        let mut seen = Vec::new();
        let result = ws
            .gather_with_progress(
                &["a.txt", "b.txt", "c.txt", "missing.txt"],
                &allowlist,
                &BTreeMap::new(),
                &mut |p| seen.push(p.to_string()),
            )
            .unwrap();

        // Callback fires exactly once per gathered file; missing files are
        // skipped without a callback.
        assert_eq!(seen, vec!["a.txt", "b.txt", "c.txt"]);
        assert_eq!(result.gathered, seen);
    }

    #[test]
    fn gather_all() {
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join("a.txt"), "aaa").unwrap();
        fs::write(dir.path().join("b.txt"), "bbb").unwrap();

        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let ignore = PatternCache::new(&[]);
        let result = ws.gather_all(&ignore).unwrap();

        assert_eq!(result.gathered.len(), 2);
        assert!(result.needs_confirmation.is_empty());
        assert_eq!(ws.staging.len(), 2);
    }

    #[test]
    fn build_staged_tree() {
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join("file.txt"), "content").unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/main.rs"), "fn main()").unwrap();

        let allowlist = empty_allowlist(&dir);
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        ws.gather(&["file.txt", "src/main.rs"], &allowlist).unwrap();

        let tree_hash = ws.build_staged_tree().unwrap();
        assert_ne!(tree_hash, B3Hash::ZERO);

        let store = FsStore::new(&cas);
        let tree = store.load_tree(tree_hash).unwrap();
        assert_eq!(tree.entries.len(), 2);
    }

    #[test]
    fn build_seal_tree_with_no_parent_matches_staging() {
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join("a.txt"), "aaa").unwrap();
        fs::write(dir.path().join("b.txt"), "bbb").unwrap();

        let allowlist = empty_allowlist(&dir);
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        ws.gather(&["a.txt", "b.txt"], &allowlist).unwrap();

        let tree_hash = ws.build_seal_tree(None).unwrap();
        let store = FsStore::new(&cas);
        let tree = store.load_tree(tree_hash).unwrap();
        let names: Vec<&str> = tree.entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"a.txt"));
        assert!(names.contains(&"b.txt"));
    }

    #[test]
    fn build_seal_tree_inherits_parent_files() {
        // Parent tree has a, b, c. Stage only d. New tree must have a, b, c, d.
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join("a.txt"), "aaa").unwrap();
        fs::write(dir.path().join("b.txt"), "bbb").unwrap();
        fs::write(dir.path().join("c.txt"), "ccc").unwrap();

        let allowlist = empty_allowlist(&dir);
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        ws.gather(&["a.txt", "b.txt", "c.txt"], &allowlist).unwrap();
        let parent_tree = ws.build_seal_tree(None).unwrap();
        ws.staging.clear();

        // Now stage only a brand-new file and "seal" with the parent tree.
        fs::write(dir.path().join("d.txt"), "ddd").unwrap();
        ws.gather(&["d.txt"], &allowlist).unwrap();

        let new_tree = ws.build_seal_tree(Some(parent_tree)).unwrap();
        let mut files = BTreeMap::new();
        ws.collect_tree_files(&FsStore::new(&cas), new_tree, "", &mut files)
            .unwrap();

        assert!(
            files.contains_key("a.txt"),
            "parent file a.txt should survive"
        );
        assert!(
            files.contains_key("b.txt"),
            "parent file b.txt should survive"
        );
        assert!(
            files.contains_key("c.txt"),
            "parent file c.txt should survive"
        );
        assert!(
            files.contains_key("d.txt"),
            "newly staged d.txt should be present"
        );
    }

    #[test]
    fn build_seal_tree_modifies_existing_path() {
        // Parent has X at hash A; stage X at hash B. New tree has X at B.
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join("X"), "old").unwrap();
        let allowlist = empty_allowlist(&dir);
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        ws.gather(&["X"], &allowlist).unwrap();
        let parent_tree = ws.build_seal_tree(None).unwrap();
        ws.staging.clear();

        fs::write(dir.path().join("X"), "new").unwrap();
        ws.gather(&["X"], &allowlist).unwrap();
        let new_tree = ws.build_seal_tree(Some(parent_tree)).unwrap();

        let mut files = BTreeMap::new();
        ws.collect_tree_files(&FsStore::new(&cas), new_tree, "", &mut files)
            .unwrap();
        let new_hash = files.get("X").expect("X should exist in new tree");
        let store = FsStore::new(&cas);
        let (_, content) = store.load_blob(*new_hash).unwrap();
        assert_eq!(content, b"new");
    }

    #[test]
    fn build_seal_tree_omits_staged_deletions() {
        // Parent has a, b, c. Stage deletion of b. New tree has a, c only.
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join("a.txt"), "aaa").unwrap();
        fs::write(dir.path().join("b.txt"), "bbb").unwrap();
        fs::write(dir.path().join("c.txt"), "ccc").unwrap();

        let allowlist = empty_allowlist(&dir);
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        ws.gather(&["a.txt", "b.txt", "c.txt"], &allowlist).unwrap();
        let parent_tree = ws.build_seal_tree(None).unwrap();
        ws.staging.clear();

        ws.staging.stage_deletion("b.txt");
        let new_tree = ws.build_seal_tree(Some(parent_tree)).unwrap();

        let mut files = BTreeMap::new();
        ws.collect_tree_files(&FsStore::new(&cas), new_tree, "", &mut files)
            .unwrap();
        assert!(files.contains_key("a.txt"));
        assert!(
            !files.contains_key("b.txt"),
            "b.txt should have been removed"
        );
        assert!(files.contains_key("c.txt"));
    }

    #[test]
    fn list_tree_files_returns_full_map() {
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join("a.txt"), "aaa").unwrap();
        fs::create_dir_all(dir.path().join("nested")).unwrap();
        fs::write(dir.path().join("nested/b.txt"), "bbb").unwrap();

        let allowlist = empty_allowlist(&dir);
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        ws.gather(&["a.txt", "nested/b.txt"], &allowlist).unwrap();
        let tree = ws.build_seal_tree(None).unwrap();

        let map = ws.list_tree_files(tree).unwrap();
        assert!(map.contains_key("a.txt"));
        assert!(map.contains_key("nested/b.txt"));
        assert_eq!(map.len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn materialize_leaves_an_up_to_date_file_alone_and_replaces_a_read_only_one() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let (dir, cas) = setup_workspace();
        let store = FsStore::new(&cas);
        let (same, _) = store.put_blob(b"same\n").unwrap();
        let (fresh, _) = store.put_blob(b"fresh\n").unwrap();
        let tree = store
            .put_tree(vec![
                Entry {
                    name: "locked.txt".into(),
                    mode: MODE_FILE,
                    kind: NodeKind::Blob,
                    hash: fresh,
                },
                Entry {
                    name: "same.txt".into(),
                    mode: MODE_FILE,
                    kind: NodeKind::Blob,
                    hash: same,
                },
            ])
            .unwrap();
        let same_path = dir.path().join("same.txt");
        let locked_path = dir.path().join("locked.txt");
        fs::write(&same_path, b"same\n").unwrap();
        fs::set_permissions(&same_path, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(&locked_path, b"stale\n").unwrap();
        fs::set_permissions(&locked_path, fs::Permissions::from_mode(0o444)).unwrap();
        let ctime = |p: &Path| {
            let m = fs::metadata(p).unwrap();
            (m.ctime(), m.ctime_nsec())
        };
        let same_before = ctime(&same_path);

        let ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        ws.materialize_with_ignore(None, tree, &PatternCache::new(&[]))
            .unwrap();

        // Already right in content and mode: not even chmod-ed. A chmod of a
        // file someone else owns fails, which is how a sudo-left file broke
        // `oops` with a bare "Operation not permitted".
        assert_eq!(ctime(&same_path), same_before, "same.txt was touched");
        // Read-only and stale: replaced, as Git's checkout would.
        assert_eq!(fs::read(&locked_path).unwrap(), b"fresh\n");
        assert_eq!(
            fs::metadata(&locked_path).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }

    #[test]
    fn worktree_write_errors_name_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no-such-dir/file.txt");
        let err = write_worktree_file(&missing, b"x").unwrap_err();
        assert!(err.to_string().contains("no-such-dir/file.txt"), "{err}");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    #[cfg(unix)]
    #[test]
    fn materialize_applies_exec_bit_and_symlink() {
        use std::os::unix::fs::PermissionsExt;

        let (dir, cas) = setup_workspace();
        let store = FsStore::new(&cas);
        let (regular, _) = store.put_blob(b"plain\n").unwrap();
        let (script, _) = store.put_blob(b"#!/bin/sh\n").unwrap();
        let (link, _) = store.put_blob(b"regular.txt").unwrap();

        let tree = store
            .put_tree(vec![
                Entry {
                    name: "regular.txt".into(),
                    mode: MODE_FILE,
                    kind: NodeKind::Blob,
                    hash: regular,
                },
                Entry {
                    name: "run.sh".into(),
                    mode: crate::fsmerkle::MODE_EXEC,
                    kind: NodeKind::Blob,
                    hash: script,
                },
                Entry {
                    name: "link".into(),
                    mode: crate::fsmerkle::MODE_SYMLINK,
                    kind: NodeKind::Blob,
                    hash: link,
                },
            ])
            .unwrap();

        let ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        ws.materialize_with_ignore(None, tree, &PatternCache::new(&[]))
            .unwrap();

        // Executable bit set on the script.
        let exec = fs::metadata(dir.path().join("run.sh")).unwrap();
        assert!(exec.permissions().mode() & 0o111 != 0, "exec bit set");

        // Symlink created pointing at its target (not a regular file).
        let lmeta = fs::symlink_metadata(dir.path().join("link")).unwrap();
        assert!(lmeta.file_type().is_symlink(), "link is a real symlink");
        assert_eq!(
            fs::read_link(dir.path().join("link"))
                .unwrap()
                .to_str()
                .unwrap(),
            "regular.txt"
        );

        // Regular file is not executable.
        let reg = fs::metadata(dir.path().join("regular.txt")).unwrap();
        assert!(reg.permissions().mode() & 0o111 == 0, "regular not exec");
    }

    #[test]
    fn status_untracked() {
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join("new.txt"), "new file").unwrap();

        let ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let ignore = PatternCache::new(&[]);
        let status = ws.status(None, &ignore).unwrap();

        assert_eq!(status.len(), 1);
        assert_eq!(status[0].path, "new.txt");
        assert_eq!(status[0].state, FileState::Untracked);
    }

    #[test]
    fn status_modified() {
        let (dir, cas) = setup_workspace();

        // Create initial tree with file
        fs::write(dir.path().join("file.txt"), "original").unwrap();
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let ignore = PatternCache::new(&[]);
        ws.gather_all(&ignore).unwrap();
        let tree_hash = ws.build_staged_tree().unwrap();
        ws.staging.clear();

        // Modify the file
        fs::write(dir.path().join("file.txt"), "modified").unwrap();

        let status = ws.status(Some(tree_hash), &ignore).unwrap();
        let file_status = status.iter().find(|f| f.path == "file.txt").unwrap();
        assert_eq!(file_status.state, FileState::Modified);
    }

    #[test]
    fn status_unmodified() {
        let (dir, cas) = setup_workspace();

        fs::write(dir.path().join("file.txt"), "content").unwrap();
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let ignore = PatternCache::new(&[]);
        ws.gather_all(&ignore).unwrap();
        let tree_hash = ws.build_staged_tree().unwrap();
        ws.staging.clear();

        // File unchanged
        let status = ws.status(Some(tree_hash), &ignore).unwrap();
        let file_status = status.iter().find(|f| f.path == "file.txt").unwrap();
        assert_eq!(file_status.state, FileState::Unmodified);
    }

    #[test]
    fn status_deleted() {
        let (dir, cas) = setup_workspace();

        fs::write(dir.path().join("file.txt"), "content").unwrap();
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let ignore = PatternCache::new(&[]);
        ws.gather_all(&ignore).unwrap();
        let tree_hash = ws.build_staged_tree().unwrap();

        // Delete the file
        fs::remove_file(dir.path().join("file.txt")).unwrap();

        let ws2 = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let status = ws2.status(Some(tree_hash), &ignore).unwrap();
        let file_status = status.iter().find(|f| f.path == "file.txt").unwrap();
        assert_eq!(file_status.state, FileState::Deleted);
    }

    /// Seal `files` (path → content) from a clean `.ivaldi` and return the
    /// tree; dotfiles go through the confirmed path like `gather --allow-all`.
    fn seal_files(ws: &mut Workspace<'_>, files: &[(&str, &str)]) -> B3Hash {
        let root = ws.work_dir().to_path_buf();
        for (path, content) in files {
            fs::write(root.join(path), content).unwrap();
        }
        let paths: Vec<&str> = files.iter().map(|(p, _)| *p).collect();
        ws.gather_confirmed(&paths).unwrap();
        let tree = ws.build_seal_tree(None).unwrap();
        ws.staging.clear();
        tree
    }

    #[test]
    fn tracked_dotfile_is_never_phantom_deleted() {
        let (dir, cas) = setup_workspace();
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let ignore = PatternCache::new(&[]);
        let tree = seal_files(
            &mut ws,
            &[(".gitattributes", "*.bin binary\n"), ("a.txt", "a")],
        );

        // Unchanged: clean, not "deleted".
        let status = ws.status(Some(tree), &ignore).unwrap();
        assert!(
            status.iter().all(|f| f.state == FileState::Unmodified),
            "{status:?}"
        );
        assert!(ws.capture_changes(Some(tree), &ignore).unwrap().is_empty());

        // Edited: modified, and the shelf captures the new bytes.
        fs::write(dir.path().join(".gitattributes"), "edited").unwrap();
        let status = ws.status(Some(tree), &ignore).unwrap();
        let attrs = status.iter().find(|f| f.path == ".gitattributes").unwrap();
        assert_eq!(attrs.state, FileState::Modified);
        let changes = ws.capture_changes(Some(tree), &ignore).unwrap();
        assert!(matches!(
            changes.as_slice(),
            [crate::shelf::WorkspaceChange::Modified { path, hash }]
                if path == ".gitattributes" && *hash == BlobNode::hash_content(b"edited")
        ));

        // Really gone: deleted.
        fs::remove_file(dir.path().join(".gitattributes")).unwrap();
        let status = ws.status(Some(tree), &ignore).unwrap();
        let attrs = status.iter().find(|f| f.path == ".gitattributes").unwrap();
        assert_eq!(attrs.state, FileState::Deleted);
    }

    #[test]
    fn gather_all_skips_tracked_security_blocked_file() {
        let (dir, cas) = setup_workspace();
        let store = FsStore::new(&cas);
        let (example, _) = store.put_blob(b"KEY=\n").unwrap();
        let mut parent = BTreeMap::new();
        parent.insert(".env.example".to_string(), example);
        let tree = store.build_tree_from_hash_map(&parent).unwrap();
        fs::write(dir.path().join(".env.example"), "KEY=changed\n").unwrap();
        fs::write(dir.path().join("a.txt"), "a").unwrap();

        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let tracked = ws.list_tree_files(tree).unwrap();
        let result = ws
            .gather_all_with_progress(&PatternCache::new(&[]), &tracked, &mut |_| {})
            .unwrap();
        assert_eq!(result.gathered, vec!["a.txt"]);
        assert_eq!(
            result.protected,
            vec![".env.example"],
            "reported, not silent"
        );
        let status = ws.status(Some(tree), &PatternCache::new(&[])).unwrap();
        let env = status.iter().find(|f| f.path == ".env.example").unwrap();
        assert_eq!(
            env.state,
            FileState::Modified,
            "listed, never phantom-deleted"
        );

        // Named explicitly, the tracked file can be updated...
        let result = ws
            .gather_with_progress(
                &[".env.example"],
                &empty_allowlist(&dir),
                &tracked,
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(result.gathered, vec![".env.example"]);
        // ...but an untracked one, or repository metadata, never.
        fs::write(dir.path().join(".env"), "SECRET=1").unwrap();
        for path in [".env", ".ivaldi/HEAD"] {
            assert!(matches!(
                ws.gather_with_progress(&[path], &empty_allowlist(&dir), &tracked, &mut |_| {}),
                Err(WorkspaceError::SecurityBlocked(_))
            ));
        }
    }

    #[test]
    fn untracked_dotfiles_stay_gated() {
        let (dir, cas) = setup_workspace();
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let tree = seal_files(&mut ws, &[(".gitattributes", "x")]);
        fs::write(dir.path().join(".npmrc"), "secret").unwrap();
        let tracked = ws.list_tree_files(tree).unwrap();
        let (files, dotfiles) = ws.scan_tracked(&PatternCache::new(&[]), &tracked).unwrap();
        assert_eq!(files, vec![".gitattributes"]);
        assert_eq!(dotfiles, vec![".npmrc"]);
    }

    #[test]
    fn materialize_from_removes_dotfile_only_the_old_tree_tracked() {
        let (dir, cas) = setup_workspace();
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let without = seal_files(&mut ws, &[("a.txt", "a")]);
        let with = seal_files(&mut ws, &[(".gitattributes", "x"), ("a.txt", "a")]);
        fs::write(dir.path().join(".untracked-dot"), "keep").unwrap();

        ws.materialize_from(Some(with), without).unwrap();
        assert!(!dir.path().join(".gitattributes").exists());
        assert!(
            dir.path().join(".untracked-dot").exists(),
            "untracked dotfiles survive"
        );

        ws.materialize_from(Some(without), with).unwrap();
        assert_eq!(fs::read(dir.path().join(".gitattributes")).unwrap(), b"x");
    }

    #[test]
    #[cfg(unix)]
    fn symlink_is_sealed_as_a_link_not_its_target() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let (dir, cas) = setup_workspace();
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let ignore = PatternCache::new(&[]);
        fs::write(dir.path().join("a.txt"), "target bytes").unwrap();
        symlink("a.txt", dir.path().join("link")).unwrap();
        fs::write(dir.path().join("run.sh"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(dir.path().join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        ws.gather(&["a.txt", "link", "run.sh"], &empty_allowlist(&dir))
            .unwrap();
        let tree = ws.build_seal_tree(None).unwrap();
        ws.staging.clear();

        let mut blobs = BTreeMap::new();
        ws.collect_tree_blobs(&FsStore::new(&cas), tree, "", &mut blobs)
            .unwrap();
        assert_eq!(
            blobs["link"],
            (BlobNode::hash_content(b"a.txt"), fsmerkle::MODE_SYMLINK)
        );
        assert_eq!(blobs["run.sh"].1, fsmerkle::MODE_EXEC);
        assert_eq!(blobs["a.txt"].1, fsmerkle::MODE_FILE);
        let status = ws.status(Some(tree), &ignore).unwrap();
        assert!(
            status.iter().all(|f| f.state == FileState::Unmodified),
            "{status:?}"
        );

        fs::remove_file(dir.path().join("link")).unwrap();
        ws.materialize(tree).unwrap();
        let meta = fs::symlink_metadata(dir.path().join("link")).unwrap();
        assert!(meta.file_type().is_symlink());
    }

    #[test]
    #[cfg(unix)]
    fn chmod_alone_is_a_change_status_shows_and_shelving_restores() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let (dir, cas) = setup_workspace();
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let ignore = PatternCache::new(&[]);
        fs::write(dir.path().join("tool.sh"), "#!/bin/sh\n").unwrap();
        fs::write(dir.path().join("a.txt"), "a").unwrap();
        symlink("a.txt", dir.path().join("link")).unwrap();
        ws.gather(&["tool.sh", "a.txt", "link"], &empty_allowlist(&dir))
            .unwrap();
        let tree = ws.build_seal_tree(None).unwrap();
        ws.staging.clear();
        let set_mode = |file: &str, mode| {
            fs::set_permissions(dir.path().join(file), fs::Permissions::from_mode(mode)).unwrap()
        };

        set_mode("tool.sh", 0o755);
        fs::remove_file(dir.path().join("link")).unwrap();
        symlink("tool.sh", dir.path().join("link")).unwrap();
        let status = ws.status(Some(tree), &ignore).unwrap();
        let tool = status.iter().find(|f| f.path == "tool.sh").unwrap();
        assert_eq!(tool.state, FileState::Modified, "chmod alone is a change");

        let changes = ws.capture_changes(Some(tree), &ignore).unwrap();
        assert!(changes.contains(&crate::shelf::WorkspaceChange::Mode {
            path: "tool.sh".into(),
            mode: fsmerkle::MODE_EXEC,
        }));
        assert!(changes.contains(&crate::shelf::WorkspaceChange::Mode {
            path: "link".into(),
            mode: fsmerkle::MODE_SYMLINK,
        }));

        // As a switch does: back to the tip, then re-apply the shelf.
        ws.materialize(tree).unwrap();
        assert_eq!(
            fs::metadata(dir.path().join("tool.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o111,
            0
        );
        ws.apply_changes(&changes).unwrap();
        assert_ne!(
            fs::metadata(dir.path().join("tool.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o111,
            0
        );
        assert_eq!(
            fs::read_link(dir.path().join("link")).unwrap(),
            Path::new("tool.sh")
        );
        let status = ws.status(Some(tree), &ignore).unwrap();
        let link = status.iter().find(|f| f.path == "link").unwrap();
        assert_eq!(link.state, FileState::Modified);
    }

    #[test]
    #[cfg(unix)]
    fn chmod_alone_seals_the_new_mode() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, cas) = setup_workspace();
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        fs::write(dir.path().join("tool.sh"), "#!/bin/sh\n").unwrap();
        ws.gather(&["tool.sh"], &empty_allowlist(&dir)).unwrap();
        let parent = ws.build_seal_tree(None).unwrap();
        ws.staging.clear();

        fs::set_permissions(
            dir.path().join("tool.sh"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        ws.gather(&["tool.sh"], &empty_allowlist(&dir)).unwrap();
        assert_eq!(ws.staging.staged_mode("tool.sh"), Some(fsmerkle::MODE_EXEC));
        let tree = ws.build_seal_tree(Some(parent)).unwrap();
        assert_ne!(tree, parent);
        assert_eq!(
            ws.list_tree_blobs(tree).unwrap()["tool.sh"].1,
            fsmerkle::MODE_EXEC
        );
    }

    /// A tree from `path → (content, mode)` (blobs stored).
    fn tree_of(cas: &MemoryCas, files: &[(&str, &str, u32)]) -> B3Hash {
        let store = FsStore::new(cas);
        let entries = files
            .iter()
            .map(|(p, c, m)| (p.to_string(), (store.put_blob(c.as_bytes()).unwrap().0, *m)))
            .collect();
        store.build_tree_from_entries(&entries).unwrap()
    }

    #[test]
    fn repository_metadata_in_a_tree_is_never_written_or_removed() {
        let (dir, cas) = setup_workspace();
        let head = dir.path().join(".ivaldi/HEAD");
        fs::write(&head, "ref: refs/heads/main\n").unwrap();
        let ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let hostile = tree_of(
            &cas,
            &[
                (".ivaldi/HEAD", "evil", MODE_FILE),
                (".Git/config", "x", MODE_FILE),
                ("a.txt", "a", MODE_FILE),
            ],
        );
        let plain = tree_of(&cas, &[("a.txt", "a", MODE_FILE)]);

        ws.materialize(hostile).unwrap();
        assert_eq!(fs::read_to_string(&head).unwrap(), "ref: refs/heads/main\n");
        assert!(!dir.path().join(".Git").exists());
        // Leaving a tree that "tracked" HEAD must not delete the real one.
        ws.materialize_from(Some(hostile), plain).unwrap();
        assert!(head.exists());
        let status = ws.status(Some(hostile), &PatternCache::new(&[])).unwrap();
        assert!(
            status
                .iter()
                .all(|f| !f.path.starts_with(".ivaldi") || f.state == FileState::Deleted),
            "never read as present"
        );
        assert!(matches!(
            Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"))
                .gather(&[".ivaldi/HEAD"], &empty_allowlist(&dir)),
            Err(WorkspaceError::SecurityBlocked(_))
        ));
    }

    #[test]
    #[cfg(unix)]
    fn tracked_path_that_became_a_fifo_reads_as_deleted_without_blocking() {
        let (dir, cas) = setup_workspace();
        let ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let tree = tree_of(&cas, &[("p", "p", MODE_FILE)]);
        let status = std::process::Command::new("mkfifo")
            .arg(dir.path().join("p"))
            .status()
            .unwrap();
        assert!(status.success());
        let status = ws.status(Some(tree), &PatternCache::new(&[])).unwrap();
        assert_eq!(status[0].state, FileState::Deleted);
        assert!(matches!(
            ws.capture_changes(Some(tree), &PatternCache::new(&[]))
                .unwrap()
                .as_slice(),
            [crate::shelf::WorkspaceChange::Deleted { .. }]
        ));
    }

    #[test]
    #[cfg(unix)]
    fn nothing_is_read_written_or_removed_through_a_symlinked_directory() {
        let (dir, cas) = setup_workspace();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("f"), "OUTSIDE").unwrap();
        let ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let ignore = PatternCache::new(&[]);
        let tree = tree_of(&cas, &[("sub/f", "inside", MODE_FILE)]);
        std::os::unix::fs::symlink(outside.path(), dir.path().join("sub")).unwrap();

        // Read side: the tracked file is gone, not "modified" to the
        // outside file's bytes; an explicit gather is refused.
        let status = ws.status(Some(tree), &ignore).unwrap();
        assert_eq!(status[0].state, FileState::Deleted);
        let changes = ws.capture_changes(Some(tree), &ignore).unwrap();
        assert!(matches!(
            changes.as_slice(),
            [crate::shelf::WorkspaceChange::Deleted { .. }]
        ));
        let mut ws_mut = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        assert!(ws_mut.gather(&["sub/f"], &empty_allowlist(&dir)).is_err());

        // Removal side: restoring that deletion leaves the outside file.
        ws.apply_changes(&changes).unwrap();
        assert_eq!(
            fs::read_to_string(outside.path().join("f")).unwrap(),
            "OUTSIDE"
        );

        // Write side: materializing replaces the link with a real directory.
        ws.materialize(tree).unwrap();
        assert!(
            !fs::symlink_metadata(dir.path().join("sub"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("sub/f")).unwrap(),
            "inside"
        );
        assert_eq!(
            fs::read_to_string(outside.path().join("f")).unwrap(),
            "OUTSIDE"
        );
    }

    #[test]
    #[cfg(unix)]
    fn switching_from_a_symlinked_dir_tree_never_writes_outside() {
        // Tree A has `d` as a link; tree B has `d/f`. A hostile history can
        // make this pair to drop a file anywhere the link points.
        let (dir, cas) = setup_workspace();
        let outside = tempfile::tempdir().unwrap();
        let ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let target = outside.path().to_str().unwrap();
        let a = tree_of(&cas, &[("d", target, fsmerkle::MODE_SYMLINK)]);
        let b = tree_of(&cas, &[("d/f", "payload", MODE_FILE)]);
        ws.materialize(a).unwrap();
        ws.materialize_from(Some(a), b).unwrap();
        assert!(!outside.path().join("f").exists());
        assert_eq!(
            fs::read_to_string(dir.path().join("d/f")).unwrap(),
            "payload"
        );
    }

    #[test]
    fn seal_keeps_inherited_modes() {
        let (dir, cas) = setup_workspace();
        let ws_dir = dir.path().join(".ivaldi");
        let store = FsStore::new(&cas);
        let (script, _) = store.put_blob(b"#!/bin/sh\n").unwrap();
        let (target, _) = store.put_blob(b"script.sh").unwrap();
        let mut parent = BTreeMap::new();
        parent.insert("bin/script.sh".to_string(), (script, fsmerkle::MODE_EXEC));
        parent.insert("bin/alias".to_string(), (target, fsmerkle::MODE_SYMLINK));
        let parent_tree = store.build_tree_from_entries(&parent).unwrap();

        fs::write(dir.path().join("new.txt"), "n").unwrap();
        let mut ws = Workspace::new(&cas, dir.path(), &ws_dir);
        ws.gather(&["new.txt"], &empty_allowlist(&dir)).unwrap();
        let tree = ws.build_seal_tree(Some(parent_tree)).unwrap();

        let mut blobs = BTreeMap::new();
        ws.collect_tree_blobs(&store, tree, "", &mut blobs).unwrap();
        assert_eq!(blobs["bin/script.sh"].1, fsmerkle::MODE_EXEC);
        assert_eq!(blobs["bin/alias"].1, fsmerkle::MODE_SYMLINK);
    }

    #[test]
    fn staged_modes_survive_save_and_load() {
        let (dir, _cas) = setup_workspace();
        let ivaldi = dir.path().join(".ivaldi");
        let h = B3Hash::digest(b"x");
        let mut staging = StagingArea::new();
        staging.stage_with_mode("bin/run", h, Some(fsmerkle::MODE_EXEC));
        staging.stage("plain with space", h);
        staging.save(&ivaldi).unwrap();
        let loaded = StagingArea::load(&ivaldi);
        assert_eq!(loaded.staged_mode("bin/run"), Some(fsmerkle::MODE_EXEC));
        assert_eq!(loaded.staged_mode("plain with space"), None);
        assert_eq!(loaded.staged_files().len(), 2);

        // Every entry keeps a plain `<hash> <path>` line, so a binary that
        // predates modes still reads all of it; the mode rides separately.
        let text = fs::read_to_string(ivaldi.join("stage/files")).unwrap();
        assert!(text.contains(&format!("{h} bin/run\n")), "{text}");
        assert!(text.contains("mode 100755 bin/run\n"), "{text}");

        // The interim `mode <octal> <hash> <path>` form still loads.
        fs::write(
            ivaldi.join("stage/files"),
            format!("mode 100755 {h} old/run\n"),
        )
        .unwrap();
        assert_eq!(
            StagingArea::load(&ivaldi).staged_mode("old/run"),
            Some(fsmerkle::MODE_EXEC)
        );
    }

    #[test]
    #[cfg(unix)]
    fn filemode_off_ignores_exec_bits_on_disk() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, cas) = setup_workspace();
        let ivaldi = dir.path().join(".ivaldi");
        let mut cfg = crate::config::Config::new();
        cfg.set("core.filemode", "false");
        cfg.save(&ivaldi.join("config")).unwrap();
        let tree = tree_of(
            &cas,
            &[
                ("plain.txt", "p", MODE_FILE),
                ("run.sh", "r", fsmerkle::MODE_EXEC),
            ],
        );
        let mut ws = Workspace::new(&cas, dir.path(), &ivaldi);
        ws.materialize(tree).unwrap();
        // What exFAT does: every file reads executable, chmod or not.
        for file in ["plain.txt", "run.sh"] {
            fs::set_permissions(dir.path().join(file), fs::Permissions::from_mode(0o777)).unwrap();
        }
        fs::set_permissions(dir.path().join("run.sh"), fs::Permissions::from_mode(0o644)).unwrap();

        let status = ws.status(Some(tree), &PatternCache::new(&[])).unwrap();
        assert!(
            status.iter().all(|f| f.state == FileState::Unmodified),
            "{status:?}"
        );
        // Re-gathering everything keeps the sealed modes.
        ws.gather(&["plain.txt", "run.sh"], &empty_allowlist(&dir))
            .unwrap();
        let sealed = ws
            .list_tree_blobs(ws.build_seal_tree(Some(tree)).unwrap())
            .unwrap();
        assert_eq!(sealed["plain.txt"].1, MODE_FILE);
        assert_eq!(sealed["run.sh"].1, fsmerkle::MODE_EXEC);
    }

    #[test]
    fn status_staged() {
        let (dir, cas) = setup_workspace();

        fs::write(dir.path().join("file.txt"), "content").unwrap();
        let allowlist = empty_allowlist(&dir);
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        ws.gather(&["file.txt"], &allowlist).unwrap();

        let ignore = PatternCache::new(&[]);
        let status = ws.status(None, &ignore).unwrap();
        let file_status = status.iter().find(|f| f.path == "file.txt").unwrap();
        assert_eq!(file_status.state, FileState::Staged);
    }

    #[test]
    fn materialize_tree() {
        let (dir, cas) = setup_workspace();

        // Build a tree with files
        let store = FsStore::new(&cas);
        let (h1, _) = store.put_blob(b"hello world").unwrap();
        let (h2, _) = store.put_blob(b"fn main() {}").unwrap();

        let sub_tree = store
            .put_tree(vec![Entry {
                name: "main.rs".into(),
                mode: MODE_FILE,
                kind: NodeKind::Blob,
                hash: h2,
            }])
            .unwrap();

        let root = store
            .put_tree(vec![
                Entry {
                    name: "README.md".into(),
                    mode: MODE_FILE,
                    kind: NodeKind::Blob,
                    hash: h1,
                },
                Entry {
                    name: "src".into(),
                    mode: MODE_DIR,
                    kind: NodeKind::Tree,
                    hash: sub_tree,
                },
            ])
            .unwrap();

        // Materialize to workspace
        let ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        ws.materialize(root).unwrap();

        // Verify files exist with correct content
        assert_eq!(
            fs::read_to_string(dir.path().join("README.md")).unwrap(),
            "hello world"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("src/main.rs")).unwrap(),
            "fn main() {}"
        );
    }

    #[test]
    fn gather_rejects_env_file() {
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join(".env"), "SECRET=abc").unwrap();

        let allowlist = empty_allowlist(&dir);
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let result = ws.gather(&[".env"], &allowlist);

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(err, WorkspaceError::SecurityBlocked(_)),
            "expected SecurityBlocked, got: {err}"
        );
    }

    #[test]
    fn gather_rejects_env_even_if_allowlisted() {
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join(".env"), "SECRET=abc").unwrap();

        let mut allowlist = empty_allowlist(&dir);
        allowlist.allow(".env"); // try to force-allow it
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let result = ws.gather(&[".env"], &allowlist);

        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            WorkspaceError::SecurityBlocked(_)
        ));
    }

    #[test]
    fn gather_dotfile_needs_confirmation_without_allowlist() {
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join(".prettierrc"), "{}").unwrap();

        let allowlist = empty_allowlist(&dir);
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let result = ws.gather(&[".prettierrc"], &allowlist).unwrap();

        assert!(result.gathered.is_empty());
        assert_eq!(result.needs_confirmation, vec![".prettierrc"]);
        assert!(!ws.staging.is_staged(".prettierrc"));
    }

    #[test]
    fn gather_allows_dotfile_with_allowlist() {
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join(".prettierrc"), "{}").unwrap();

        let mut allowlist = empty_allowlist(&dir);
        allowlist.allow(".prettierrc");
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let result = ws.gather(&[".prettierrc"], &allowlist).unwrap();

        assert_eq!(result.gathered, vec![".prettierrc"]);
        assert!(result.needs_confirmation.is_empty());
        assert!(ws.staging.is_staged(".prettierrc"));
    }

    #[test]
    fn gather_confirmed_stages_dotfile() {
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join(".prettierrc"), "{}").unwrap();

        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let gathered = ws.gather_confirmed(&[".prettierrc"]).unwrap();
        assert_eq!(gathered, vec![".prettierrc"]);
        assert!(ws.staging.is_staged(".prettierrc"));
    }

    #[test]
    fn gather_confirmed_still_rejects_env() {
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join(".env"), "SECRET=abc").unwrap();

        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let result = ws.gather_confirmed(&[".env"]);
        assert!(matches!(
            result.unwrap_err(),
            WorkspaceError::SecurityBlocked(_)
        ));
    }

    #[test]
    fn dotfile_allowlist_persistence() {
        let (dir, _cas) = setup_workspace();
        let ivaldi_dir = dir.path().join(".ivaldi");

        let mut allowlist = DotfileAllowlist::load(&ivaldi_dir);
        assert!(!allowlist.is_allowed(".prettierrc"));

        allowlist.allow(".prettierrc");
        allowlist.allow(".editorconfig");
        allowlist.save().unwrap();

        // Reload from disk
        let reloaded = DotfileAllowlist::load(&ivaldi_dir);
        assert!(reloaded.is_allowed(".prettierrc"));
        assert!(reloaded.is_allowed(".editorconfig"));
        assert!(!reloaded.is_allowed(".npmrc"));
    }

    #[test]
    fn gather_all_skips_dotfiles() {
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join(".npmrc"), "registry=...").unwrap();
        fs::write(dir.path().join("foo.txt"), "hello").unwrap();

        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let ignore = PatternCache::new(&[]);
        let result = ws.gather_all(&ignore).unwrap();

        assert_eq!(result.gathered, vec!["foo.txt"]);
    }

    #[test]
    fn gather_all_reports_skipped_dotfiles() {
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join(".npmrc"), "registry=...").unwrap();
        fs::write(dir.path().join("foo.txt"), "hello").unwrap();

        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let ignore = PatternCache::new(&[]);
        let result = ws.gather_all(&ignore).unwrap();

        assert_eq!(result.gathered, vec!["foo.txt"]);
        assert_eq!(result.needs_confirmation, vec![".npmrc"]);
    }

    #[test]
    fn gather_all_skips_env_from_report() {
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join(".env"), "SECRET=abc").unwrap();
        fs::write(dir.path().join(".npmrc"), "registry=...").unwrap();
        fs::write(dir.path().join("foo.txt"), "hello").unwrap();

        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let ignore = PatternCache::new(&[]);
        let result = ws.gather_all(&ignore).unwrap();

        assert_eq!(result.gathered, vec!["foo.txt"]);
        // .env should NOT appear — it's security-blocked, not just a dotfile
        assert_eq!(result.needs_confirmation, vec![".npmrc"]);
        assert!(!result.needs_confirmation.contains(&".env".to_string()));
    }

    #[test]
    fn find_dotfiles_discovers_hidden_files() {
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join(".prettierrc"), "{}").unwrap();
        fs::write(dir.path().join(".editorconfig"), "[*]").unwrap();
        fs::write(dir.path().join("normal.txt"), "hi").unwrap();
        // .ivaldiignore should NOT be reported
        fs::write(dir.path().join(".ivaldiignore"), "*.log").unwrap();

        let ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let ignore = PatternCache::new(&[]);
        let dotfiles = ws.find_dotfiles(&ignore).unwrap();

        assert!(dotfiles.contains(&".prettierrc".to_string()));
        assert!(dotfiles.contains(&".editorconfig".to_string()));
        assert!(!dotfiles.contains(&"normal.txt".to_string()));
        assert!(!dotfiles.contains(&".ivaldiignore".to_string()));
    }

    #[test]
    fn untracked_dot_directories_await_confirmation_tracked_ones_are_walked() {
        let (dir, cas) = setup_workspace();
        fs::create_dir_all(dir.path().join(".idea")).unwrap();
        fs::create_dir_all(dir.path().join(".github/workflows")).unwrap();
        fs::create_dir_all(dir.path().join("src/.cache")).unwrap();
        fs::write(dir.path().join(".idea/workspace.xml"), "x").unwrap();
        fs::write(dir.path().join(".github/workflows/ci.yml"), "ci").unwrap();
        fs::write(dir.path().join(".github/workflows/new.yml"), "new").unwrap();
        fs::write(dir.path().join("src/.cache/blob"), "b").unwrap();
        fs::write(dir.path().join("src/main.rs"), "fn main() {}").unwrap();

        let ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let ignore = PatternCache::new(&[]);
        let tracked = BTreeMap::from([(
            ".github/workflows/ci.yml".to_string(),
            B3Hash::from_bytes([1; 32]),
        )]);
        let (files, dotfiles) = ws.scan_tracked(&ignore, &tracked).unwrap();

        assert_eq!(
            files,
            [
                ".github/workflows/ci.yml",
                ".github/workflows/new.yml",
                "src/main.rs"
            ]
        );
        assert_eq!(dotfiles, [".idea", "src/.cache"]);
    }

    #[test]
    fn find_dotfiles_skips_dotfiles_the_rules_exclude() {
        let (dir, cas) = setup_workspace();
        fs::write(dir.path().join(".DS_Store"), "x").unwrap();
        fs::write(dir.path().join(".prettierrc"), "{}").unwrap();

        let ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let dotfiles = ws
            .find_dotfiles(&PatternCache::new(&[".DS_Store"]))
            .unwrap();

        assert_eq!(dotfiles, [".prettierrc"]);
    }

    #[test]
    fn materialize_removes_extra_files() {
        let (dir, cas) = setup_workspace();

        // Create an extra file
        fs::write(dir.path().join("extra.txt"), "should be removed").unwrap();

        // Build a tree without extra.txt
        let store = FsStore::new(&cas);
        let (h, _) = store.put_blob(b"keep me").unwrap();
        let root = store
            .put_tree(vec![Entry {
                name: "keep.txt".into(),
                mode: MODE_FILE,
                kind: NodeKind::Blob,
                hash: h,
            }])
            .unwrap();

        let ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        ws.materialize(root).unwrap();

        assert!(dir.path().join("keep.txt").exists());
        assert!(!dir.path().join("extra.txt").exists());
    }

    // ---- Chunked large files (format 3) ----

    /// Distinct content across chunk boundaries, just over the threshold.
    fn large_content(seed: u8) -> Vec<u8> {
        let len = crate::filechunk::CHUNKED_FILE_THRESHOLD as usize + 3 * 1024 * 1024 + 17;
        (0..len)
            .map(|i| (i as u32).wrapping_mul(2_654_435_761).to_le_bytes()[i % 4] ^ seed)
            .collect()
    }

    fn setup_chunked_workspace() -> (tempfile::TempDir, MemoryCas) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".ivaldi")).unwrap();
        (dir, MemoryCas::with_chunked_files())
    }

    #[test]
    fn large_file_is_gathered_as_a_chunk_tree_and_reads_back() {
        let (dir, cas) = setup_chunked_workspace();
        let content = large_content(1);
        fs::write(dir.path().join("big.bin"), &content).unwrap();
        fs::write(dir.path().join("small.txt"), "small").unwrap();

        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let ignore = PatternCache::new(&[]);
        ws.gather_all(&ignore).unwrap();
        let tree = ws.build_seal_tree(None).unwrap();
        ws.staging.clear();

        let store = FsStore::new(&cas);
        let files = ws.list_tree_files(tree).unwrap();
        assert!(store.is_chunked_blob(files["big.bin"]).unwrap());
        assert!(!store.is_chunked_blob(files["small.txt"]).unwrap());
        assert_eq!(files["big.bin"], store.blob_hash(&content).unwrap());
        assert_eq!(store.load_blob(files["big.bin"]).unwrap().1, content);

        // Status hashes the working file the same way: clean.
        let status = ws.status(Some(tree), &ignore).unwrap();
        assert!(status.iter().all(|f| f.state == FileState::Unmodified));
    }

    #[test]
    fn editing_a_large_file_stores_only_the_changed_chunk() {
        let (dir, cas) = setup_chunked_workspace();
        let mut content = large_content(2);
        fs::write(dir.path().join("big.bin"), &content).unwrap();
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let ignore = PatternCache::new(&[]);
        ws.gather_all(&ignore).unwrap();
        let first = ws.build_seal_tree(None).unwrap();
        ws.staging.clear();
        let before = cas.len();

        content[crate::filechunk::CHUNK_SIZE * 2 + 5] ^= 0xFF;
        fs::write(dir.path().join("big.bin"), &content).unwrap();
        let status = ws.status(Some(first), &ignore).unwrap();
        assert_eq!(status[0].state, FileState::Modified);
        ws.gather_all(&ignore).unwrap();
        ws.build_seal_tree(Some(first)).unwrap();

        // New chunk leaf + new root + new tree node.
        assert_eq!(cas.len() - before, 3);
    }

    #[test]
    fn materialize_streams_large_files_and_skips_identical_ones() {
        let (dir, cas) = setup_chunked_workspace();
        let store = FsStore::new(&cas);
        let content = large_content(3);
        let (big, _) = store.put_blob(&content).unwrap();
        let root = store
            .put_tree(vec![Entry {
                name: "tool".into(),
                mode: crate::fsmerkle::MODE_EXEC,
                kind: NodeKind::Blob,
                hash: big,
            }])
            .unwrap();

        let ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        ws.materialize(root).unwrap();
        let path = dir.path().join("tool");
        assert_eq!(fs::read(&path).unwrap(), content);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }

        // Already identical: left alone (mtime unchanged).
        let stamp = fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        ws.materialize(root).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), stamp);

        // Changed on disk and read-only: replace it while streaming the blob.
        fs::write(&path, b"clobbered").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        }
        ws.materialize(root).unwrap();
        assert_eq!(fs::read(&path).unwrap(), content);
    }

    /// A large file sealed as one whole blob before a format-3 migration.
    fn sealed_whole(cas: &MemoryCas, content: &[u8]) -> (B3Hash, B3Hash) {
        let blob = BlobNode::hash_content(content);
        cas.put(blob, &BlobNode::canonical_bytes(content)).unwrap();
        let tree = FsStore::new(cas)
            .put_tree(vec![Entry {
                name: "big.bin".into(),
                mode: MODE_FILE,
                kind: NodeKind::Blob,
                hash: blob,
            }])
            .unwrap();
        (blob, tree)
    }

    #[test]
    fn pre_migration_whole_blob_is_unmodified_not_re_encoded() {
        let (dir, cas) = setup_chunked_workspace();
        let content = large_content(4);
        let (blob, tree) = sealed_whole(&cas, &content);
        fs::write(dir.path().join("big.bin"), &content).unwrap();

        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let ignore = PatternCache::new(&[]);
        let status = ws.status(Some(tree), &ignore).unwrap();
        assert_eq!(status[0].state, FileState::Unmodified);
        assert!(ws.capture_changes(Some(tree), &ignore).unwrap().is_empty());

        // Gathering stages the new encoding, but sealing recognises the same
        // bytes and keeps the tree identical.
        ws.gather_all(&ignore).unwrap();
        assert_ne!(ws.staging.staged_files()["big.bin"], blob);
        assert_eq!(ws.build_seal_tree(Some(tree)).unwrap(), tree);
    }

    #[test]
    #[cfg(unix)]
    fn pre_migration_match_is_cached_so_later_checks_are_a_stat() {
        let (dir, cas) = setup_chunked_workspace();
        let content = large_content(8);
        let (blob, tree) = sealed_whole(&cas, &content);
        fs::write(dir.path().join("big.bin"), &content).unwrap();
        // Settle mtime and ctime beyond the cache's conservative window.
        std::thread::sleep(std::time::Duration::from_secs(4));

        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let ignore = PatternCache::new(&[]);
        assert_eq!(
            ws.status(Some(tree), &ignore).unwrap()[0].state,
            FileState::Unmodified
        );
        assert_eq!(ws.hash_working_entry("big.bin").unwrap().0, blob);
        // Gather takes the cached hash: nothing re-encoded, nothing stored.
        let before = cas.len();
        ws.gather_all(&ignore).unwrap();
        assert_eq!(ws.staging.staged_files()["big.bin"], blob);
        assert_eq!(cas.len(), before);
    }

    #[test]
    fn pre_migration_whole_blob_with_new_content_is_a_real_change() {
        let (dir, cas) = setup_chunked_workspace();
        let (_, tree) = sealed_whole(&cas, &large_content(5));
        let edited = large_content(6);
        fs::write(dir.path().join("big.bin"), &edited).unwrap();

        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        let ignore = PatternCache::new(&[]);
        assert_eq!(
            ws.status(Some(tree), &ignore).unwrap()[0].state,
            FileState::Modified
        );
        ws.gather_all(&ignore).unwrap();
        let next = ws.build_seal_tree(Some(tree)).unwrap();
        let store = FsStore::new(&cas);
        let files = ws.list_tree_files(next).unwrap();
        assert!(store.is_chunked_blob(files["big.bin"]).unwrap());
        assert_eq!(store.load_blob(files["big.bin"]).unwrap().1, edited);
    }

    #[test]
    fn format2_workspace_keeps_large_files_whole() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".ivaldi")).unwrap();
        let cas = MemoryCas::with_hamt_dirs();
        let content = large_content(7);
        fs::write(dir.path().join("big.bin"), &content).unwrap();
        let mut ws = Workspace::new(&cas, dir.path(), dir.path().join(".ivaldi"));
        ws.gather_all(&PatternCache::new(&[])).unwrap();
        let hash = ws.staging.staged_files()["big.bin"];
        assert_eq!(hash, BlobNode::hash_content(&content));
    }
}
