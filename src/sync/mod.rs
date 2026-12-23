//! Sync operations for Ivaldi VCS — download, upload, scout, harvest.
//!
//! Bridges Ivaldi's native BLAKE3 storage with SHA-1 and SHA-256 Git objects.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use rayon::prelude::*;

use crate::atomic_io::atomic_write;
use crate::cas::FileCas;
use crate::fsmerkle::FsStore;
use crate::git_remote::{self, FetchResult, GitRemoteError, Negotiation, SmartHttpClient};
use crate::github::{GitHubClient, GitHubError};
use crate::hash::B3Hash;
use crate::ignore;
use crate::portal::{Portal, Transport};
use crate::remote::{HashMapping, RemoteBranch};
use crate::repo::Repo;
use crate::ssh_transport::SshClient;
use crate::workspace::{Workspace, remove_worktree_file};

pub mod hub;
mod import;
mod relocate;
mod timeline_sync;
mod upload;

pub use import::{ImportResult, import_full_history, parse_iso8601_to_unix};
pub use relocate::{PortalRelocation, refresh_portal};
pub(crate) use timeline_sync::{
    CheckoutJournal, SYNC_CHECKOUT, SYNC_CHECKOUT_PENDING, finish_interrupted_checkout,
};
pub use timeline_sync::{SyncResult, sync_timeline};
pub use upload::{UploadOutcome, upload};

pub use crate::resolve::Collisions;

/// Workspace delta as `(added, modified, deleted)` relative paths.
type WorkspaceDelta = (Vec<String>, Vec<String>, Vec<String>);

/// Read-side dispatch: pick HTTPS or SSH based on a portal's transport, and
/// expose the small surface that `scout` / `harvest` / `sync` need.
///
/// Construct via [`RemoteFetcher::for_portal`]. The HTTPS variant carries an
/// optional auth token (matching `SmartHttpClient::new`), while the SSH
/// variant carries the resolved `SshTarget` from `portal.transport()`.
pub enum RemoteFetcher {
    Https {
        token: Option<String>,
        /// Full smart-HTTP base URL for a generic (non-GitHub) host. When
        /// set, the URL-based client methods are used instead of deriving a
        /// GitHub URL from owner/repo.
        base_url: Option<String>,
    },
    Ssh {
        target: crate::ssh_transport::SshTarget,
    },
}

impl RemoteFetcher {
    /// Build the fetcher matching a portal's transport. The token is used
    /// only by the HTTPS variant.
    pub fn for_portal(portal: &Portal, token: Option<&str>) -> Self {
        match portal.transport() {
            Transport::Ssh(target) => RemoteFetcher::Ssh { target },
            // Generic host: talk to its URL, and resolve auth per-host
            // (the GitHub token passed in doesn't apply).
            Transport::GenericHttps(url) => {
                let host = crate::portal::http_host(&url).unwrap_or_default();
                RemoteFetcher::Https {
                    token: crate::auth::generic_git_token(&host),
                    base_url: Some(url),
                }
            }
            // Peers and hubs speak Ivaldi's own protocol, not Git's: callers
            // send those portals to the `hub` module first.
            Transport::Peer(_) | Transport::Https => RemoteFetcher::Https {
                token: token.map(str::to_string),
                base_url: None,
            },
        }
    }

    /// List branches of the remote, name-only (no SHAs).
    pub fn list_branches(&self, owner: &str, repo_name: &str) -> Result<Vec<String>, SyncError> {
        Ok(self
            .list_branch_refs(owner, repo_name)?
            .into_iter()
            .map(|b| b.name)
            .collect())
    }

    /// List branches with SHAs (for sync-state classification).
    pub fn list_branch_refs(
        &self,
        owner: &str,
        repo_name: &str,
    ) -> Result<Vec<RemoteBranch>, SyncError> {
        match self {
            RemoteFetcher::Https { token, base_url } => {
                let c = SmartHttpClient::new(token.as_deref());
                match base_url {
                    Some(base) => c.list_branch_refs_url(base).map_err(SyncError::from),
                    None => c
                        .list_branch_refs(owner, repo_name)
                        .map_err(SyncError::from),
                }
            }
            RemoteFetcher::Ssh { target } => SshClient::new(target.clone())
                .list_branch_refs()
                .map_err(SyncError::from),
        }
    }

    /// Fetch a branch's pack — all of it, or with a non-empty `negotiation`
    /// only what the local repository lacks. The pack is spooled under
    /// `spool_dir` while it is imported, so pass somewhere on the
    /// repository's disk.
    pub fn fetch_repo(
        &self,
        owner: &str,
        repo_name: &str,
        branch: Option<&str>,
        spool_dir: &Path,
        negotiation: Negotiation,
    ) -> Result<FetchResult, SyncError> {
        match self {
            RemoteFetcher::Https { token, base_url } => {
                let c = SmartHttpClient::new(token.as_deref())
                    .with_spool_dir(spool_dir)
                    .with_negotiation(negotiation);
                match base_url {
                    Some(base) => c.fetch_repo_url(base, branch).map_err(SyncError::from),
                    None => c
                        .fetch_repo(owner, repo_name, branch)
                        .map_err(SyncError::from),
                }
            }
            RemoteFetcher::Ssh { target } => SshClient::new(target.clone())
                .with_spool_dir(spool_dir)
                .with_negotiation(negotiation)
                .fetch_repo(branch)
                .map_err(SyncError::from),
        }
    }
}

/// What a download asks the server for beyond "the branch tip".
///
/// Bundled rather than threaded as loose parameters: every download entry
/// point needs the same pair, and both are requested from the server rather
/// than filtered afterwards.
#[derive(Debug, Clone, Copy, Default)]
pub struct FetchOptions {
    /// Commits of history to keep behind each tip; 0 means all of it.
    pub depth: usize,
    /// Also fetch the objects behind `refs/tags/*`.
    pub include_tags: bool,
}

/// Result of a download (clone) operation.
#[derive(Debug)]
pub struct DownloadResult {
    pub files_downloaded: usize,
    pub commits_imported: usize,
    pub timelines_created: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteTimelineState {
    NotDownloaded,
    UpToDate,
    OutOfSync,
    LocalOnly,
}

#[derive(Debug, Clone)]
pub struct RemoteTimelineInfo {
    pub name: String,
    pub remote_sha: String,
    pub state: RemoteTimelineState,
}

/// Download a repository from GitHub into a local Ivaldi repo.
///
/// `depth` truncates history to that many commits behind the branch tip
/// (0 = full history); the truncation is requested from the server, so a
/// shallow download transfers a smaller pack rather than discarding one.
pub fn download(
    client: &GitHubClient,
    owner: &str,
    repo_name: &str,
    target_dir: &Path,
    branch: Option<&str>,
    options: FetchOptions,
) -> Result<DownloadResult, SyncError> {
    download_with_fetch(
        target_dir,
        owner,
        repo_name,
        None,
        |branch| {
            SmartHttpClient::new(client.token())
                .with_depth(options.depth)
                .with_tags(options.include_tags)
                .with_spool_dir(target_dir)
                .fetch_repo(owner, repo_name, branch)
                .map_err(SyncError::from)
        },
        branch,
    )
}

/// Clone from an arbitrary Git smart-HTTP URL (AUR, Gitea, cgit, self-hosted,
/// ...). `owner`/`repo_name` are display/portal labels derived from the URL;
/// `base_url` is passed verbatim to the smart-HTTP client. `token` is used for
/// hosts that require Basic auth (public repos pass `None`).
pub fn download_url(
    base_url: &str,
    owner: &str,
    repo_name: &str,
    target_dir: &Path,
    token: Option<&str>,
    branch: Option<&str>,
    options: FetchOptions,
) -> Result<DownloadResult, SyncError> {
    let base = base_url.to_string();
    let tok = token.map(str::to_string);
    let spool_dir = target_dir.to_path_buf();
    download_with_fetch(
        target_dir,
        owner,
        repo_name,
        Some(base_url),
        move |branch| {
            SmartHttpClient::new(tok.as_deref())
                .with_depth(options.depth)
                .with_tags(options.include_tags)
                .with_spool_dir(&spool_dir)
                .fetch_repo_url(&base, branch)
                .map_err(SyncError::from)
        },
        branch,
    )
}

/// Download a repository from any SSH-reachable Git host into a local
/// Ivaldi repo. `display_name` is used for "Downloading X..." messaging
/// and the local portal entry (e.g. `git@github.com:owner/repo.git`).
pub fn download_ssh(
    target: &crate::ssh_transport::SshTarget,
    target_dir: &Path,
    branch: Option<&str>,
    options: FetchOptions,
) -> Result<DownloadResult, SyncError> {
    let (owner, repo_name) = derive_owner_repo_from_path(&target.repo_path);
    let target_clone = target.clone();
    let spool_dir = target_dir.to_path_buf();
    download_with_fetch(
        target_dir,
        &owner,
        &repo_name,
        None,
        move |branch| {
            crate::ssh_transport::SshClient::new(target_clone.clone())
                .with_depth(options.depth)
                .with_tags(options.include_tags)
                .with_spool_dir(&spool_dir)
                .fetch_repo(branch)
                .map_err(SyncError::from)
        },
        branch,
    )
}

/// Best-effort split of a remote repo path like `owner/repo.git` into
/// (owner, repo). For paths that don't fit `owner/repo` (e.g. nested
/// subgroups like `team/subteam/repo.git` on GitLab), we keep the last two
/// segments as (owner, repo) and discard the prefix — Ivaldi's local model
/// is two-level only, and the portal entry will round-trip the original
/// path.
fn derive_owner_repo_from_path(path: &str) -> (String, String) {
    let trimmed = path.trim_start_matches('/').trim_end_matches('/');
    let stripped = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let parts: Vec<&str> = stripped.split('/').filter(|s| !s.is_empty()).collect();
    match parts.as_slice() {
        [] => ("local".to_string(), "repo".to_string()),
        [single] => ("local".to_string(), (*single).to_string()),
        many => (
            many[many.len() - 2].to_string(),
            many[many.len() - 1].to_string(),
        ),
    }
}

/// Common orchestration: ensure target dir, run the supplied fetch closure,
/// import the resulting `FetchResult`, materialize, return DownloadResult.
fn download_with_fetch<F>(
    target_dir: &Path,
    owner: &str,
    repo_name: &str,
    remote_url: Option<&str>,
    fetch: F,
    branch: Option<&str>,
) -> Result<DownloadResult, SyncError>
where
    F: FnOnce(Option<&str>) -> Result<crate::git_remote::FetchResult, SyncError>,
{
    if target_dir.exists()
        && target_dir
            .read_dir()
            .map(|mut d| d.next().is_some())
            .unwrap_or(false)
    {
        return Err(SyncError::Other(format!(
            "directory '{}' already exists and is not empty",
            target_dir.display()
        )));
    }
    let created_target = ensure_download_target(target_dir)?;

    eprintln!("Downloading {}/{}...", owner, repo_name);
    let result = (|| -> Result<DownloadResult, SyncError> {
        let remote = fetch(branch)?;

        crate::forge::forge(target_dir)?;
        let ivaldi_dir = target_dir.join(".ivaldi");

        let portal_mgr = crate::portal::PortalManager::new(&ivaldi_dir);
        let mut portal = crate::portal::Portal::parse(&format!("{}/{}", owner, repo_name))
            .ok_or_else(|| SyncError::Other(format!("invalid portal '{}/{}'", owner, repo_name)))?;
        // Generic (non-GitHub) clones record their smart-HTTP URL so the portal
        // round-trips the real remote instead of a bogus GitHub owner/repo.
        // `Portal::parse` on a bare owner/repo always says GitHub, so correct
        // the platform from the URL too — otherwise `ivaldi portal list` shows
        // a GitLab clone labelled "github".
        if let Some(url) = remote_url {
            portal = portal.with_base_url(url);
            if crate::portal::http_host(url).is_some_and(|h| crate::gitlab::is_gitlab_host(&h)) {
                portal = portal.with_platform(crate::portal::Platform::GitLab);
            }
        }
        let _ = portal_mgr.add(&portal);

        let mut cfg = crate::config::Config::new();
        cfg.set("portal.default", &format!("{}/{}", owner, repo_name));
        cfg.save(&ivaldi_dir.join("config")).ok();

        let mut repo = Repo::open(target_dir)?;
        let import = git_remote::import_fetch_result(&mut repo, &remote)?;

        // forge() initialised HEAD to a hardcoded "main"; point it at the
        // branch we actually fetched so `whereami` and `timeline list` agree
        // with the working tree. Also materialise the on-disk ref file so the
        // timeline shows up in tools that scan refs/heads.
        let ref_path = crate::refname::timeline_ref_path(&ivaldi_dir, &remote.branch)
            .map_err(|e| SyncError::Other(e.to_string()))?;
        if let Some(parent) = ref_path.parent() {
            fs::create_dir_all(parent)?;
        }
        if !ref_path.exists() {
            atomic_write(&ref_path, b"")?;
        }
        crate::forge::write_head(
            &ivaldi_dir,
            &crate::forge::HeadRef::Timeline(remote.branch.clone()),
        )?;

        let cas = FileCas::new(ivaldi_dir.join("objects"))?;
        let store = FsStore::new(&cas);
        let file_count = if repo.get_timeline_head(&remote.branch)?.is_some() {
            checkout_tree_to_workspace(&repo, &store, &remote.branch, None)?
        } else {
            0
        };

        eprintln!(
            "Downloaded {} files, imported {} commits from {}/{}",
            file_count, import.commits_imported, owner, repo_name
        );
        if import.tags_imported > 0 {
            eprintln!("Imported {} tag(s)", import.tags_imported);
        }
        // Never let a truncated clone look like a complete one — the oldest
        // seals here are not the start of the project's history.
        if !remote.shallow.is_empty() {
            eprintln!(
                "Shallow: history truncated at {} seal(s); earlier work was not downloaded",
                remote.shallow.len()
            );
        }

        Ok(DownloadResult {
            files_downloaded: file_count,
            commits_imported: import.commits_imported,
            timelines_created: vec![remote.branch],
        })
    })();

    if result.is_err() && created_target {
        cleanup_failed_download_target(target_dir);
    }
    result
}

fn ensure_download_target(target_dir: &Path) -> Result<bool, SyncError> {
    if target_dir.exists() {
        return Ok(false);
    }
    fs::create_dir_all(target_dir)?;
    Ok(true)
}

fn cleanup_failed_download_target(target_dir: &Path) {
    let _ = fs::remove_dir_all(target_dir);
}

/// Scout — list remote branches without downloading. Routes through the
/// portal's transport (HTTPS or SSH).
pub fn scout(client: &GitHubClient, portal: &Portal) -> Result<Vec<String>, SyncError> {
    RemoteFetcher::for_portal(portal, client.token()).list_branches(&portal.owner, &portal.repo)
}

pub fn scout_with_status(
    client: &GitHubClient,
    repo: &Repo,
    portal: &Portal,
) -> Result<Vec<RemoteTimelineInfo>, SyncError> {
    let branches = RemoteFetcher::for_portal(portal, client.token())
        .list_branch_refs(&portal.owner, &portal.repo)?;
    let mapping = HashMapping::new(&repo.ivaldi_dir);

    Ok(branches
        .into_iter()
        .map(|branch| RemoteTimelineInfo {
            name: branch.name.clone(),
            remote_sha: branch.sha1.clone(),
            state: timeline_sync_state(repo, &mapping, &branch),
        })
        .collect())
}

/// One timeline brought in by [`harvest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Harvested {
    pub timeline: String,
    /// Set when the local timeline has seals the remote lacks and vice versa:
    /// the local timeline was left alone and the remote seals are on this
    /// scratch timeline, ready to be fused.
    pub parked_on: Option<String>,
}

/// Harvest — bring specific remote branches into local timelines.
///
/// A timeline that already exists locally only ever moves forward. Local
/// seals the remote does not have are never dropped from it; see
/// [`Harvested::parked_on`].
///
/// Only what is missing is transferred: the seals already held are offered
/// to the server as `have`s, and a branch whose tip is already sealed here
/// costs no fetch at all.
pub fn harvest(
    client: &GitHubClient,
    repo: &mut Repo,
    portal: &Portal,
    timeline_names: &[String],
) -> Result<Vec<Harvested>, SyncError> {
    let fetcher = RemoteFetcher::for_portal(portal, client.token());
    let branches = fetcher.list_branch_refs(&portal.owner, &portal.repo)?;

    let mut harvested = Vec::new();

    for target_name in timeline_names {
        let branch = branches
            .iter()
            .find(|b| &b.name == target_name)
            .ok_or_else(|| {
                SyncError::Other(format!("remote timeline '{}' not found", target_name))
            })?;

        // Reloaded per timeline: each import below extends the mapping on
        // disk, and the next branch should negotiate with those seals too.
        let mapping = HashMapping::new(&repo.ivaldi_dir);

        eprintln!("Harvesting timeline '{}'...", target_name);
        match timeline_sync_state(repo, &mapping, branch) {
            RemoteTimelineState::NotDownloaded => eprintln!("  Local state: not downloaded"),
            RemoteTimelineState::UpToDate => eprintln!("  Local state: up to date"),
            RemoteTimelineState::OutOfSync => eprintln!("  Local state: out of sync"),
            RemoteTimelineState::LocalOnly => eprintln!("  Local state: local only"),
        }

        let (import, parked_on) = land_branch(repo, &branch.name, |repo, onto| {
            let import = harvest_branch(&fetcher, repo, portal, branch, &mapping, onto)?;
            Ok((import, branch.sha1.clone()))
        })?;
        if import.commits_skipped > 0 {
            eprintln!(
                "  {} new commits imported ({} already present)",
                import.commits_imported, import.commits_skipped
            );
        } else {
            eprintln!("  {} commits imported", import.commits_imported);
        }

        harvested.push(Harvested {
            timeline: target_name.clone(),
            parked_on,
        });
    }

    Ok(harvested)
}

/// Run `import` for a remote timeline and land the result on the local one of
/// the same name. `import` also returns the remote's id for the tip. It points the timeline it is given at the remote tip,
/// so an existing timeline is never handed to it directly: the seals go to a
/// scratch timeline first and [`timeline_sync::land_harvest`] reconciles.
fn land_branch<T>(
    repo: &mut Repo,
    timeline: &str,
    import: impl FnOnce(&mut Repo, &str) -> Result<(T, String), SyncError>,
) -> Result<(T, Option<String>), SyncError> {
    if repo.get_timeline_head(timeline)?.is_none() {
        return Ok((import(repo, timeline)?.0, None));
    }
    let scratch = timeline_sync::allocate_temp_timeline(repo, timeline)?;
    let landed = import(repo, &scratch).and_then(|(imported, tip)| {
        let parked = timeline_sync::land_harvest(repo, timeline, &scratch, &tip)?;
        Ok((imported, parked))
    });
    if !matches!(&landed, Ok((_, Some(parked))) if *parked == scratch) {
        timeline_sync::cleanup_temp_timeline(repo, &scratch);
    }
    landed
}

/// Fetch one branch and import it onto the local timeline `onto`,
/// transferring as little as possible.
fn harvest_branch(
    fetcher: &RemoteFetcher,
    repo: &mut Repo,
    portal: &Portal,
    branch: &RemoteBranch,
    mapping: &HashMapping,
    onto: &str,
) -> Result<ImportResult, SyncError> {
    let local = local_git_history(repo, mapping);

    // The tip is already sealed here: there is nothing to download. The
    // import still runs, on an empty fetch, because it is what points the
    // timeline at that seal.
    if local.sealed.contains(&branch.sha1) {
        let nothing = FetchResult {
            branch: onto.to_string(),
            head_sha: branch.sha1.clone(),
            refs: Vec::new(),
            objects: Default::default(),
            pack: None,
            shallow: Default::default(),
        };
        return Ok(git_remote::import_fetch_result(repo, &nothing)?);
    }

    let negotiated = !local.negotiation.is_empty();
    let mut fetch = fetcher.fetch_repo(
        &portal.owner,
        &portal.repo,
        Some(&branch.name),
        &repo.ivaldi_dir,
        local.negotiation,
    )?;
    fetch.branch = onto.to_string();
    match git_remote::import_fetch_result(repo, &fetch) {
        // Our haves promised objects the local store turned out not to hold
        // (pruned by gc, or sealed by a build that didn't record them). The
        // import checks for that before it writes any seal, so starting over
        // with a complete pack is safe.
        Err(GitRemoteError::MissingObject { kind, sha }) if negotiated => {
            crate::logging::warn(&format!(
                "local history is missing {} {} — downloading the full timeline instead",
                kind, sha
            ));
            drop(fetch);
            let mut full = fetcher.fetch_repo(
                &portal.owner,
                &portal.repo,
                Some(&branch.name),
                &repo.ivaldi_dir,
                Negotiation::default(),
            )?;
            full.branch = onto.to_string();
            Ok(git_remote::import_fetch_result(repo, &full)?)
        }
        other => Ok(other?),
    }
}

/// The git commits this repository holds, as the server needs to hear them.
struct LocalGitHistory {
    negotiation: Negotiation,
    /// Every git commit id with a seal here.
    sealed: std::collections::HashSet<String>,
}

/// Collect the git identity of every local seal: timeline heads first, then
/// newest to oldest, so that if the have list is capped it keeps the commits
/// most likely to be the fork point.
///
/// Imported seals carry their id as authenticated Git identity metadata;
/// natively sealed, uploaded ones are known through the mapping.
fn local_git_history(repo: &Repo, mapping: &HashMapping) -> LocalGitHistory {
    let mut haves = Vec::new();
    let mut shallow = Vec::new();
    let mut sealed = std::collections::HashSet::new();

    let heads = repo.list_timelines().unwrap_or_default();
    let indices = heads
        .iter()
        .map(|(_, idx)| *idx)
        .chain((0..repo.commit_count()).rev());
    for idx in indices {
        let Ok(Some(leaf)) = repo.get_leaf(idx) else {
            continue;
        };
        let hash = leaf.hash();
        let ids = match crate::remote::imported_id(&leaf) {
            Some(id) => [Some(id.as_str()), None],
            None => [mapping.get_git_id(hash, 40), mapping.get_git_id(hash, 64)],
        };
        for sha in ids.into_iter().flatten() {
            if !sealed.insert(sha.to_owned()) {
                continue;
            }
            // The server must stop at truncated history boundaries.
            if leaf.meta.contains_key("git.shallow") {
                shallow.push(sha.to_owned());
            }
            haves.push(sha.to_owned());
        }
    }

    LocalGitHistory {
        negotiation: Negotiation { haves, shallow },
        sealed,
    }
}

fn timeline_sync_state(
    repo: &Repo,
    mapping: &HashMapping,
    branch: &RemoteBranch,
) -> RemoteTimelineState {
    let Ok(Some(head_idx)) = repo.get_timeline_head(&branch.name) else {
        return RemoteTimelineState::NotDownloaded;
    };
    let Ok(Some(head_leaf)) = repo.get_leaf(head_idx) else {
        return RemoteTimelineState::LocalOnly;
    };

    match mapping.get_git_id(head_leaf.hash(), branch.sha1.len()) {
        Some(sha) if sha == branch.sha1 => RemoteTimelineState::UpToDate,
        Some(_) => RemoteTimelineState::OutOfSync,
        None => RemoteTimelineState::LocalOnly,
    }
}

// Helper to collect files from tree
fn collect_tree_files(
    store: &FsStore<'_>,
    tree_hash: B3Hash,
    prefix: &str,
    files: &mut BTreeMap<String, B3Hash>,
) -> Result<(), crate::fsmerkle::FsMerkleError> {
    let tree = store.load_tree(tree_hash)?;
    for entry in &tree.entries {
        let path = if prefix.is_empty() {
            entry.name.clone()
        } else {
            format!("{}/{}", prefix, entry.name)
        };
        match entry.kind {
            crate::fsmerkle::NodeKind::Blob => {
                files.insert(path, entry.hash);
            }
            crate::fsmerkle::NodeKind::Tree => {
                collect_tree_files(store, entry.hash, &path, files)?;
            }
        }
    }
    Ok(())
}

/// Get the file set (path → B3Hash) from a leaf's tree.
fn get_tree_files(
    repo: &Repo,
    store: &FsStore<'_>,
    leaf_idx: u64,
) -> Result<BTreeMap<String, B3Hash>, SyncError> {
    let leaf = repo
        .get_leaf(leaf_idx)?
        .ok_or_else(|| SyncError::Other(format!("leaf {} not found", leaf_idx)))?;

    let mut files = BTreeMap::new();
    collect_tree_files(store, leaf.tree_root, "", &mut files)?;
    Ok(files)
}

/// Compute workspace delta between current head and a prior ancestor.
fn compute_workspace_delta(
    repo: &Repo,
    store: &FsStore<'_>,
    timeline: &str,
    ancestor_idx: Option<u64>,
) -> Result<WorkspaceDelta, SyncError> {
    let old_files = store.tree_blobs(seal_tree(repo, ancestor_idx)?)?;
    let new_files = store.tree_blobs(seal_tree(repo, repo.get_timeline_head(timeline)?)?)?;
    Ok(compute_file_changes(&old_files, &new_files))
}

fn seal_tree(repo: &Repo, head: Option<u64>) -> Result<Option<B3Hash>, SyncError> {
    head.map(|idx| {
        repo.get_leaf(idx)?
            .map(|leaf| leaf.tree_root)
            .ok_or_else(|| SyncError::Other(format!("leaf {idx} not found")))
    })
    .transpose()
}

/// Compute added/modified/deleted file lists between two file sets.
fn compute_file_changes<T: PartialEq>(
    old: &BTreeMap<String, T>,
    new: &BTreeMap<String, T>,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut added = Vec::new();
    let mut modified = Vec::new();
    let mut deleted = Vec::new();

    for (path, hash) in new {
        match old.get(path) {
            None => added.push(path.clone()),
            Some(old_hash) if old_hash != hash => modified.push(path.clone()),
            _ => {}
        }
    }
    for path in old.keys() {
        if !new.contains_key(path) {
            deleted.push(path.clone());
        }
    }

    added.sort();
    modified.sort();
    deleted.sort();
    (added, modified, deleted)
}

/// Apply an already-computed clean-workspace delta without rereading and
/// comparing every unchanged file. Forced sync and crash recovery still use
/// the full checkout below because they must remove arbitrary untracked state.
fn checkout_tree_delta_to_workspace(
    repo: &Repo,
    store: &FsStore<'_>,
    timeline: &str,
    added: &[String],
    modified: &[String],
    deleted: &[String],
) -> Result<(), SyncError> {
    let head_idx = repo
        .get_timeline_head(timeline)?
        .ok_or_else(|| SyncError::Other("no head to checkout".into()))?;
    let head_leaf = repo
        .get_leaf(head_idx)?
        .ok_or_else(|| SyncError::Other("corrupt head leaf".into()))?;
    let files = store.tree_blobs(Some(head_leaf.tree_root))?;

    for path in deleted {
        remove_worktree_file(&repo.work_dir, path)?;
    }

    let changed: Vec<_> = added.iter().chain(modified).collect();
    changed.par_iter().try_for_each(|path| {
        let &(hash, mode) = files.get(path.as_str()).ok_or_else(|| {
            SyncError::Other(format!("updated path '{path}' is absent from the new tree"))
        })?;
        Workspace::materialize_entry(store, &repo.work_dir, path, hash, mode)?;
        Ok(())
    })
}

/// Checkout the tip tree of a timeline, including its modes and symlinks.
/// Only files visible to the workspace scan or tracked by the old head
/// are candidates for removal.
fn checkout_tree_to_workspace(
    repo: &Repo,
    store: &FsStore<'_>,
    timeline: &str,
    previous_head: Option<u64>,
) -> Result<usize, SyncError> {
    let head = repo.get_timeline_head(timeline)?;
    let target =
        seal_tree(repo, head)?.ok_or_else(|| SyncError::Other("no head to checkout".into()))?;
    let from = seal_tree(
        repo,
        previous_head.filter(|&idx| idx != crate::leaf::NO_PARENT),
    )?;
    let files = store.tree_blobs(Some(target))?;
    let previous = crate::pick::tree_files(store, from).map_err(SyncError::Other)?;
    let ignore = ignore::load_pattern_cache(&repo.work_dir);
    let ws = Workspace::new(store.cas(), &repo.work_dir, &repo.ivaldi_dir);
    let (current, _) = ws.scan_tracked(&ignore, &previous)?;
    let candidates: BTreeSet<_> = current.iter().chain(previous.keys()).collect();
    for path in candidates {
        if !files.contains_key(path) {
            remove_worktree_file(&repo.work_dir, path)?;
        }
    }
    files.par_iter().try_for_each(|(path, &(hash, mode))| {
        Workspace::materialize_entry(store, &repo.work_dir, path, hash, mode)
    })?;
    Ok(files.len())
}

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error(transparent)]
    Workspace(#[from] crate::workspace::WorkspaceError),
    #[error("GitHub error: {0}")]
    GitHub(#[from] GitHubError),
    #[error("repo error: {0}")]
    Repo(#[from] crate::repo::RepoError),
    #[error("forge error: {0}")]
    Forge(#[from] crate::forge::ForgeError),
    #[error("git remote error: {0}")]
    GitRemote(#[from] crate::git_remote::GitRemoteError),
    #[error("CAS error: {0}")]
    Cas(#[from] crate::cas::CasError),
    #[error("merkle tree error: {0}")]
    FsMerkle(#[from] crate::fsmerkle::FsMerkleError),
    #[error("remote mapping error: {0}")]
    Remote(#[from] crate::remote::RemoteError),
    #[error(transparent)]
    P2p(#[from] crate::p2p::P2pError),
    #[error("{0}")]
    Store(#[from] crate::store::StoreError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// The user declined to integrate incoming changes. Not a failure —
    /// nothing was mutated.
    #[error("sync declined; no changes were made")]
    Declined,
    /// The user backed out while settling collisions. Nothing was integrated.
    #[error("sync cancelled; nothing was integrated")]
    Cancelled,
    /// Local and remote seals collide and there was nobody to ask. Nothing
    /// was integrated. One entry per file: path and kind of collision.
    #[error("local and remote changes collide in {} file(s); nothing was integrated", .0.len())]
    Collisions(Vec<String>),
    /// As [`SyncError::Collisions`], but the fetched remote seals were kept
    /// on scratch timeline `timeline`, ready to be fused from there.
    #[error(
        "local and remote changes collide in {} file(s); nothing was integrated. \
         The remote seals are on timeline '{timeline}'", .files.len()
    )]
    Parked {
        timeline: String,
        files: Vec<String>,
    },
    #[error("{0}")]
    Other(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::B3Hash;
    use crate::leaf::Leaf;
    use std::fs;

    // -- ISO 8601 parsing tests --

    #[test]
    fn parse_iso8601_utc() {
        let ts = parse_iso8601_to_unix("2024-01-15T10:30:00Z").unwrap();
        assert_eq!(ts, 1705314600);
    }

    #[test]
    fn parse_iso8601_positive_offset() {
        let ts = parse_iso8601_to_unix("2024-01-15T10:30:00+05:30").unwrap();
        // 10:30 at +05:30 = 05:00 UTC → 1705314600 - 5*3600 - 30*60
        assert_eq!(ts, 1705294800);
    }

    #[test]
    fn ensure_download_target_creates_missing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("clone-target");
        assert!(!target.exists());

        let created = ensure_download_target(&target).unwrap();

        assert!(created);
        assert!(target.exists());
    }

    #[test]
    fn ensure_download_target_keeps_existing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("existing");
        fs::create_dir_all(&target).unwrap();

        let created = ensure_download_target(&target).unwrap();

        assert!(!created);
        assert!(target.exists());
    }

    #[test]
    fn cleanup_failed_download_target_removes_directory_tree() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("partial");
        fs::create_dir_all(target.join(".ivaldi")).unwrap();
        fs::write(target.join(".ivaldi").join("config"), "partial").unwrap();

        cleanup_failed_download_target(&target);

        assert!(!target.exists());
    }

    #[test]
    fn parse_iso8601_negative_offset() {
        let ts = parse_iso8601_to_unix("2024-01-15T10:30:00-05:00").unwrap();
        // 10:30 at -05:00 = 15:30 UTC → 1705314600 + 5*3600
        assert_eq!(ts, 1705332600);
    }

    #[test]
    fn parse_iso8601_epoch() {
        let ts = parse_iso8601_to_unix("1970-01-01T00:00:00Z").unwrap();
        assert_eq!(ts, 0);
    }

    #[test]
    fn parse_iso8601_invalid() {
        assert!(parse_iso8601_to_unix("not a date").is_none());
        assert!(parse_iso8601_to_unix("").is_none());
    }

    // -- ImportResult structure test --

    #[test]
    fn import_result_structure() {
        let r = ImportResult {
            commits_imported: 50,
            commits_skipped: 5,
            blobs_downloaded: 200,
            timeline: "main".into(),
            tags_imported: 2,
        };
        assert_eq!(r.commits_imported, 50);
        assert_eq!(r.timeline, "main");
    }

    // -- SyncResult new fields --

    #[test]
    fn sync_result_new_fields() {
        let r = SyncResult {
            added: vec![],
            modified: vec![],
            deleted: vec![],
            no_changes: true,
            was_fast_forward: false,
            was_fused: false,
            conflicts: vec![],
        };
        assert!(r.no_changes);
        assert!(!r.was_fast_forward);
        assert!(!r.was_fused);
        assert!(r.conflicts.is_empty());
    }

    #[test]
    fn download_result_structure() {
        let r = DownloadResult {
            files_downloaded: 10,
            commits_imported: 1,
            timelines_created: vec!["main".into()],
        };
        assert_eq!(r.files_downloaded, 10);
    }

    // -- checkout_tree_to_workspace regression tests --

    /// Helper: build a tree in the CAS from a map of path→content, commit it,
    /// and return the repo + CAS for checkout testing.
    fn setup_checkout_repo(dir: &Path, files: &BTreeMap<String, Vec<u8>>) -> (Repo, FileCas) {
        crate::forge::forge(dir).unwrap();
        let mut repo = Repo::open(dir).unwrap();
        let ivaldi_dir = dir.join(".ivaldi");
        let cas = FileCas::new(ivaldi_dir.join("objects")).unwrap();
        let store = FsStore::new(&cas);
        let tree_hash = store.build_tree_from_map(files).unwrap();
        repo.commit(tree_hash, "test-author", "test commit")
            .unwrap();
        (repo, cas)
    }

    #[test]
    fn checkout_writes_new_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut files = BTreeMap::new();
        files.insert("a.txt".into(), b"hello a".to_vec());
        files.insert("b.txt".into(), b"hello b".to_vec());
        let (repo, cas) = setup_checkout_repo(dir.path(), &files);
        let store = FsStore::new(&cas);

        let count = checkout_tree_to_workspace(&repo, &store, "main", None).unwrap();
        assert_eq!(count, 2);
        assert_eq!(
            fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "hello a"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("b.txt")).unwrap(),
            "hello b"
        );
    }

    #[test]
    fn parallel_checkout_creates_shared_parent_directories() {
        let dir = tempfile::tempdir().unwrap();
        let mut files = BTreeMap::new();
        for parent in 0..32 {
            for file in 0..16 {
                let path = format!("core/src/module-{parent:02}/file-{file:02}.txt");
                let content = format!("file-{file:02}\n").into_bytes();
                files.insert(path, content);
            }
        }
        let (repo, cas) = setup_checkout_repo(dir.path(), &files);
        fs::create_dir(dir.path().join("core")).unwrap();
        let store = FsStore::new(&cas);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();

        let count = pool
            .install(|| checkout_tree_to_workspace(&repo, &store, "main", None))
            .unwrap();

        assert_eq!(count, files.len());
        for (path, content) in files {
            assert_eq!(fs::read(dir.path().join(path)).unwrap(), content);
        }
    }

    #[test]
    fn checkout_deletes_removed_files() {
        let dir = tempfile::tempdir().unwrap();

        // Initial commit with A, B, C
        let mut files = BTreeMap::new();
        files.insert("a.txt".into(), b"aaa".to_vec());
        files.insert("b.txt".into(), b"bbb".to_vec());
        files.insert("c.txt".into(), b"ccc".to_vec());
        let (mut repo, cas) = setup_checkout_repo(dir.path(), &files);
        let store = FsStore::new(&cas);

        // Checkout first commit — all three files present
        checkout_tree_to_workspace(&repo, &store, "main", None).unwrap();
        assert!(dir.path().join("c.txt").exists());

        // Second commit with only A, B (C removed)
        let mut files2 = BTreeMap::new();
        files2.insert("a.txt".into(), b"aaa".to_vec());
        files2.insert("b.txt".into(), b"bbb".to_vec());
        let tree2 = store.build_tree_from_map(&files2).unwrap();
        repo.commit(tree2, "test-author", "remove c").unwrap();

        // Checkout second commit — C should be deleted
        let count = checkout_tree_to_workspace(&repo, &store, "main", None).unwrap();
        assert_eq!(count, 2);
        assert!(dir.path().join("a.txt").exists());
        assert!(dir.path().join("b.txt").exists());
        assert!(
            !dir.path().join("c.txt").exists(),
            "c.txt should be deleted"
        );
    }

    #[test]
    fn checkout_deletes_a_tracked_dotfile_but_keeps_untracked_ones() {
        let dir = tempfile::tempdir().unwrap();
        let mut files = BTreeMap::new();
        files.insert("a.txt".into(), b"aaa".to_vec());
        files.insert(".editorconfig".into(), b"root = true".to_vec());
        let (mut repo, cas) = setup_checkout_repo(dir.path(), &files);
        let store = FsStore::new(&cas);
        checkout_tree_to_workspace(&repo, &store, "main", None).unwrap();
        let before = repo.get_timeline_head("main").unwrap();
        fs::write(dir.path().join(".npmrc"), "token").unwrap();

        files.remove(".editorconfig");
        let tree2 = store.build_tree_from_map(&files).unwrap();
        repo.commit(tree2, "test-author", "drop editorconfig")
            .unwrap();
        checkout_tree_to_workspace(&repo, &store, "main", before).unwrap();

        assert!(!dir.path().join(".editorconfig").exists());
        assert!(dir.path().join(".npmrc").exists(), "never tracked");
        assert!(dir.path().join("a.txt").exists());
    }

    #[test]
    fn checkout_handles_modified_files() {
        let dir = tempfile::tempdir().unwrap();

        // Initial commit
        let mut files = BTreeMap::new();
        files.insert("doc.txt".into(), b"version 1".to_vec());
        let (mut repo, cas) = setup_checkout_repo(dir.path(), &files);
        let store = FsStore::new(&cas);
        checkout_tree_to_workspace(&repo, &store, "main", None).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("doc.txt")).unwrap(),
            "version 1"
        );

        // Second commit with modified content
        let mut files2 = BTreeMap::new();
        files2.insert("doc.txt".into(), b"version 2".to_vec());
        let tree2 = store.build_tree_from_map(&files2).unwrap();
        repo.commit(tree2, "test-author", "update doc").unwrap();

        checkout_tree_to_workspace(&repo, &store, "main", None).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("doc.txt")).unwrap(),
            "version 2"
        );
    }

    #[test]
    fn delta_checkout_applies_only_the_computed_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut original = BTreeMap::new();
        original.insert("same.txt".into(), b"same".to_vec());
        original.insert("changed.txt".into(), b"old".to_vec());
        original.insert("old/deleted.txt".into(), b"gone".to_vec());
        let (mut repo, cas) = setup_checkout_repo(dir.path(), &original);
        let store = FsStore::new(&cas);
        checkout_tree_to_workspace(&repo, &store, "main", None).unwrap();

        let mut updated = BTreeMap::new();
        updated.insert("same.txt".into(), b"same".to_vec());
        updated.insert("changed.txt".into(), b"new".to_vec());
        updated.insert("new/added.txt".into(), b"added".to_vec());
        let tree = store.build_tree_from_map(&updated).unwrap();
        repo.commit(tree, "test-author", "delta").unwrap();

        checkout_tree_delta_to_workspace(
            &repo,
            &store,
            "main",
            &["new/added.txt".into()],
            &["changed.txt".into()],
            &["old/deleted.txt".into()],
        )
        .unwrap();

        assert_eq!(fs::read(dir.path().join("same.txt")).unwrap(), b"same");
        assert_eq!(fs::read(dir.path().join("changed.txt")).unwrap(), b"new");
        assert_eq!(
            fs::read(dir.path().join("new/added.txt")).unwrap(),
            b"added"
        );
        assert!(!dir.path().join("old/deleted.txt").exists());
        assert!(!dir.path().join("old").exists());
    }

    #[cfg(unix)]
    #[test]
    fn delta_checkout_retries_file_directory_transitions_and_applies_mode_only_changes() {
        use crate::fsmerkle::{MODE_EXEC, MODE_FILE, MODE_SYMLINK};
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let original = BTreeMap::from([
            ("script".into(), b"script".to_vec()),
            ("path".into(), b"file".to_vec()),
            ("former-dir/child".into(), b"child".to_vec()),
        ]);
        let (mut repo, cas) = setup_checkout_repo(dir.path(), &original);
        let store = FsStore::new(&cas);
        checkout_tree_to_workspace(&repo, &store, "main", None).unwrap();
        let before = repo.get_timeline_head("main").unwrap();
        let script = store.put_blob(b"script").unwrap().0;
        let body = store.put_blob(b"body").unwrap().0;
        let link = store.put_blob(b"script").unwrap().0;
        let target = store
            .build_tree_from_entries(&BTreeMap::from([
                ("script".into(), (script, MODE_EXEC)),
                ("path/child".into(), (body, MODE_FILE)),
                ("former-dir".into(), (body, MODE_FILE)),
                ("link".into(), (link, MODE_SYMLINK)),
            ]))
            .unwrap();
        cas.flush().unwrap();
        repo.commit(target, "test-author", "updated tree").unwrap();

        let (added, modified, deleted) =
            compute_workspace_delta(&repo, &store, "main", before).unwrap();
        assert_eq!(modified, ["script"]);
        for _ in 0..2 {
            checkout_tree_delta_to_workspace(&repo, &store, "main", &added, &modified, &deleted)
                .unwrap();
            assert_eq!(fs::read(dir.path().join("path/child")).unwrap(), b"body");
            assert_eq!(fs::read(dir.path().join("former-dir")).unwrap(), b"body");
            assert_eq!(
                fs::read_link(dir.path().join("link")).unwrap(),
                Path::new("script")
            );
            assert_eq!(
                fs::metadata(dir.path().join("script"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o755
            );
        }
    }

    #[test]
    fn checkout_preserves_ignored_files() {
        let dir = tempfile::tempdir().unwrap();

        // Create .ivaldiignore before forging so it's present
        let ignore_path = dir.path().join(".ivaldiignore");
        fs::write(&ignore_path, "secret.key\n").unwrap();

        // Initial commit with one tracked file
        let mut files = BTreeMap::new();
        files.insert("a.txt".into(), b"tracked".to_vec());
        let (repo, cas) = setup_checkout_repo(dir.path(), &files);
        let store = FsStore::new(&cas);

        // Place an ignored file in the workspace
        fs::write(dir.path().join("secret.key"), "private data").unwrap();

        // Re-write .ivaldiignore (forge may overwrite)
        fs::write(&ignore_path, "secret.key\n").unwrap();

        checkout_tree_to_workspace(&repo, &store, "main", None).unwrap();

        // Ignored file should still be there
        assert!(
            dir.path().join("secret.key").exists(),
            "ignored file should not be deleted by checkout"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("secret.key")).unwrap(),
            "private data"
        );
    }

    #[test]
    fn checkout_cleans_empty_parent_dirs() {
        let dir = tempfile::tempdir().unwrap();

        // Commit with a file in a subdirectory
        let mut files = BTreeMap::new();
        files.insert("a.txt".into(), b"root file".to_vec());
        files.insert("sub/deep.txt".into(), b"deep file".to_vec());
        let (mut repo, cas) = setup_checkout_repo(dir.path(), &files);
        let store = FsStore::new(&cas);
        checkout_tree_to_workspace(&repo, &store, "main", None).unwrap();
        assert!(dir.path().join("sub/deep.txt").exists());

        // Second commit without the subdirectory file
        let mut files2 = BTreeMap::new();
        files2.insert("a.txt".into(), b"root file".to_vec());
        let tree2 = store.build_tree_from_map(&files2).unwrap();
        repo.commit(tree2, "test-author", "remove sub/deep.txt")
            .unwrap();

        checkout_tree_to_workspace(&repo, &store, "main", None).unwrap();
        assert!(!dir.path().join("sub/deep.txt").exists());
        assert!(
            !dir.path().join("sub").exists(),
            "empty sub/ dir should be cleaned up"
        );
    }

    #[test]
    fn local_git_history_offers_heads_first_and_flags_shallow_roots() {
        let dir = tempfile::tempdir().unwrap();
        crate::forge::forge(dir.path()).unwrap();
        let mut repo = Repo::open(dir.path()).unwrap();
        let sha = |c: char| c.to_string().repeat(40);

        // main: an imported shallow root, an imported seal, then a native
        // seal that was uploaded (its git id lives only in the mapping).
        let mut root = Leaf::new(B3Hash::digest(b"t0"), "main", "a", 1000, "root");
        root.prev_idx = crate::leaf::NO_PARENT;
        root.meta.insert("git.sha1".into(), sha('a'));
        root.meta.insert("git.shallow".into(), "1".into());
        let root_idx = repo.commit_raw(root, "main").unwrap().index;
        let mut imported = Leaf::new(B3Hash::digest(b"t1"), "main", "a", 1001, "imported");
        imported.prev_idx = root_idx;
        imported.meta.insert("git.sha1".into(), sha('b'));
        let imported_idx = repo.commit_raw(imported, "main").unwrap().index;
        let mut native = Leaf::new(B3Hash::digest(b"t2"), "main", "a", 1002, "native");
        native.prev_idx = imported_idx;
        let native_result = repo.commit_raw(native, "main").unwrap();
        // A seal that never left this machine has no git identity to offer.
        let mut private = Leaf::new(B3Hash::digest(b"t3"), "wip", "a", 1003, "private");
        private.prev_idx = imported_idx;
        repo.commit_raw(private, "wip").unwrap();

        let mut mapping = HashMapping::new(&repo.ivaldi_dir);
        mapping.insert(&sha('c'), native_result.hash);

        let local = local_git_history(&repo, &mapping);
        assert_eq!(local.negotiation.haves[0], sha('c'), "timeline head first");
        assert_eq!(
            local.negotiation.haves.len(),
            3,
            "no duplicates, no private seal"
        );
        assert_eq!(local.negotiation.shallow, vec![sha('a')]);
        assert!(local.sealed.contains(&sha('b')));
        assert!(!local.sealed.contains(&sha('d')));
    }

    #[test]
    fn compute_delta_ignores_cross_timeline_ancestors() {
        // Regression: when a feature branch was uploaded and later merged on
        // GitHub, sync_timeline would pick the feature branch commit as the
        // common ancestor.  Because that leaf lives on a different local
        // timeline, the divergence detector would over-count local commits,
        // falsely triggering a fuse that deleted the merged files.
        //
        // The fix constrains the common-ancestor search to leaves reachable
        // from the LOCAL timeline's head.
        let dir = tempfile::tempdir().unwrap();
        crate::forge::forge(dir.path()).unwrap();
        let mut repo = Repo::open(dir.path()).unwrap();

        // Commit on main (simulates the initial synced state)
        let main_tree = B3Hash::digest(b"main-tree");
        repo.commit(main_tree, "author", "initial main").unwrap();
        let main_head = repo.get_timeline_head("main").unwrap().unwrap();

        // Create a feature timeline with a different commit
        let feat_tree = B3Hash::digest(b"feat-tree");
        let mut feat_leaf = Leaf::new(feat_tree, "feature", "author", 2000, "feat work");
        feat_leaf.prev_idx = crate::leaf::NO_PARENT;
        let feat_result = repo.commit_raw(feat_leaf, "feature").unwrap();

        // Map both to fake GitHub SHAs (simulating upload of both)
        let mut mapping = HashMapping::new(&repo.ivaldi_dir);
        let main_sha = "aaaa111122223333444455556666777788889999";
        let feat_sha = "bbbb111122223333444455556666777788889999";
        let main_leaf = repo.get_leaf(main_head).unwrap().unwrap();
        mapping.insert(main_sha, main_leaf.hash());
        let feat_leaf_stored = repo.get_leaf(feat_result.index).unwrap().unwrap();
        mapping.insert(feat_sha, feat_leaf_stored.hash());

        // Build local_reachable from main's head
        let local_reachable: BTreeSet<u64> = {
            let mut reachable = BTreeSet::new();
            let mut cur = Some(main_head);
            while let Some(idx) = cur {
                reachable.insert(idx);
                if let Ok(Some(leaf)) = repo.get_leaf(idx) {
                    cur = if leaf.has_parent() {
                        Some(leaf.prev_idx)
                    } else {
                        None
                    };
                } else {
                    break;
                }
            }
            reachable
        };

        // Feature leaf should NOT be in main's reachable set
        assert!(
            !local_reachable.contains(&feat_result.index),
            "feature commit must not be reachable from main"
        );
        // Main leaf SHOULD be reachable
        assert!(
            local_reachable.contains(&main_head),
            "main head must be in its own reachable set"
        );
    }
}
