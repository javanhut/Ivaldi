//! Smart incremental sync of a local timeline from a remote branch:
//! up-to-date detection, fast-forward import, and diverged auto-fuse.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use crate::atomic_io::atomic_write;
use crate::cas::FileCas;
use crate::fsmerkle::FsStore;
use crate::github::{CommitInfo, GitHubClient};
use crate::hash::B3Hash;
use crate::leaf::Leaf;
use crate::refname::timeline_ref_path;
use crate::remote::HashMapping;
use crate::repo::Repo;
use crate::resolve::Collisions;

use super::import::import_commit_history_into;
use super::{
    SyncError, checkout_tree_delta_to_workspace, checkout_tree_to_workspace, compute_file_changes,
    compute_workspace_delta, get_tree_files,
};

const SYNC_JOURNAL: &str = "sync-journal.json";

/// `.ivaldi/sync-checkout.json`: a fast-forward sync has moved the timeline
/// onto the incoming seals but the working directory has not caught up yet.
/// Written before the head moves, removed once the files match it. While it
/// exists the working tree is mid-transition — `status` would report the
/// incoming changes reversed — so other mutations are refused until
/// `ivaldi sync` finishes the checkout or `ivaldi oops` undoes the sync.
pub(crate) const SYNC_CHECKOUT: &str = "sync-checkout.json";
pub(crate) const SYNC_CHECKOUT_PENDING: &str =
    "a sync checkout is incomplete. Run 'ivaldi sync' to finish it, or 'ivaldi oops' to undo it.";

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct CheckoutJournal {
    timeline: String,
    pub(crate) snapshot_id: u64,
    previous_head: Option<u64>,
    remote_tip: String,
    force: bool,
    undo: Option<CheckoutUndo>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CheckoutUndo {
    redo_head: Option<u64>,
}

impl CheckoutJournal {
    pub(crate) fn load(repo: &Repo) -> Result<Option<Self>, SyncError> {
        let path = repo.ivaldi_dir.join(SYNC_CHECKOUT);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let journal: Self = serde_json::from_slice(&bytes)
            .map_err(|e| SyncError::Other(format!("corrupt sync checkout journal: {e}")))?;
        if repo.current_timeline()? != journal.timeline {
            return Err(SyncError::Other(format!(
                "the interrupted sync belongs to timeline '{}'",
                journal.timeline
            )));
        }
        Ok(Some(journal))
    }

    fn save(&self, repo: &Repo) -> Result<(), SyncError> {
        let bytes = serde_json::to_vec(self)
            .map_err(|e| SyncError::Other(format!("cannot encode sync checkout journal: {e}")))?;
        atomic_write(&repo.ivaldi_dir.join(SYNC_CHECKOUT), &bytes)?;
        Ok(())
    }

    pub(crate) fn clear(repo: &Repo) -> Result<(), SyncError> {
        fs::remove_file(repo.ivaldi_dir.join(SYNC_CHECKOUT))?;
        Ok(())
    }

    pub(crate) fn begin_undo(&mut self, repo: &Repo) -> Result<Option<u64>, SyncError> {
        if let Some(undo) = &self.undo {
            return Ok(undo.redo_head);
        }
        let redo_head = repo.get_timeline_head(&self.timeline)?;
        self.undo = Some(CheckoutUndo { redo_head });
        self.save(repo)?;
        Ok(redo_head)
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SyncJournal {
    timeline: String,
    temp_timeline: String,
    remote_tip_sha: String,
    local_head: u64,
    #[serde(default)]
    remote_head: Option<u64>,
}

/// Result of a sync (delta update) operation.
#[derive(Debug)]
pub struct SyncResult {
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
    pub no_changes: bool,
    pub was_fast_forward: bool,
    pub was_fused: bool,
    pub conflicts: Vec<String>,
}

/// Sync — smart incremental update of a local timeline from remote.
///
/// Detects whether the local and remote have diverged:
/// - **Up to date:** no new remote commits → no-op
/// - **Fast-forward:** remote has new commits, local hasn't diverged → import + advance
/// - **Diverged:** both have new commits → fuse
///
/// Consent-first: fetching and inspecting remote state is free, but once
/// the incoming/local seal counts are known and integration would mutate
/// the timeline, `consent(incoming, local)` is asked exactly once —
/// `false` aborts with [`SyncError::Declined`] and no local mutation.
///
/// `force` is the CLI `--force`: instead of refusing when the working tree
/// has uncommitted changes, sync overwrites them — the integration checkout
/// rewrites the workspace to the incoming tree either way — and drops staged
/// entries gathered against the pre-sync state.
///
/// `collisions` only matters when local and remote have diverged *and* changed
/// the same lines (everything else fuses by itself): see [`Collisions`].
#[allow(clippy::too_many_arguments)]
pub fn sync_timeline(
    client: &GitHubClient,
    repo: &mut Repo,
    owner: &str,
    repo_name: &str,
    timeline: &str,
    consent: &mut dyn FnMut(usize, usize) -> bool,
    force: bool,
    collisions: Collisions<'_>,
) -> Result<SyncResult, SyncError> {
    if repo.current_timeline()? != timeline {
        return Err(SyncError::Other(format!(
            "switch to timeline '{timeline}' before syncing it"
        )));
    }
    recover_interrupted_sync(repo)?;
    if finish_interrupted_checkout(repo)? {
        return Ok(up_to_date_result());
    }
    let mut hash_mapping = HashMapping::new(&repo.ivaldi_dir);

    // Probe only the tip first. The common up-to-date case should be one
    // small request, not a walk of every remote commit and its full tree.
    let Some(remote_tip) = client
        .list_commits(owner, repo_name, timeline, 1)?
        .into_iter()
        .next()
    else {
        return Ok(up_to_date_result());
    };

    // Get local head BEFORE import so we can constrain ancestor search.
    let local_head_idx = repo.get_timeline_head(timeline)?;
    let local_reachable = collect_local_reachable(repo, local_head_idx);
    let reachable_by_hash = index_reachable_hashes(repo, &local_reachable);

    // Most syncs have nothing to do. Imported leaves authenticate the remote
    // SHA in their metadata; native uploaded leaves are validated once and
    // cached in HashMapping. A stale legacy mapping is removed before the
    // full ancestor search.
    if let Some(tip_idx) = hash_mapping
        .get_blake3(&remote_tip.sha)
        .and_then(|hash| reachable_by_hash.get(&hash).copied())
    {
        if !remote_tip_mapping_is_stale(
            client,
            repo,
            owner,
            repo_name,
            &remote_tip,
            tip_idx,
            &mut hash_mapping,
        )? {
            return Ok(up_to_date_result());
        }
        hash_mapping.remove_sha1(&remote_tip.sha);
        hash_mapping.save()?;
    }

    // The tip differs, so fetch history once for ancestor classification and
    // pass the same listing into import if integration proceeds.
    let remote_commits = client.list_commits(owner, repo_name, timeline, 0)?;
    if remote_commits.is_empty() {
        return Ok(up_to_date_result());
    }

    // Older syncs mapped a remote tip to the local fuse seal. Undo that before
    // classifying: the fuse seal is local work the remote does not have, so
    // treating it as the remote tip would misread a diverged timeline as a
    // fast-forward and lose the local side.
    if crate::remote::heal_sync_fuse_aliases(repo, &mut hash_mapping) {
        hash_mapping.save()?;
    }

    // Track commits with stale mappings so we skip them on re-search
    let mut stale_shas: BTreeSet<String> = BTreeSet::new();

    let (mut common_ancestor_sha, mut common_ancestor_idx) = find_common_ancestor(
        &remote_commits,
        &hash_mapping,
        &reachable_by_hash,
        &stale_shas,
    );

    // Stale-mapping detection: when the common ancestor IS the remote tip
    // (i.e., sync would say "up to date"), verify that the local tree
    // actually matches the remote tree.  A mismatch means a previous buggy
    // sync created a wrong fuse commit and mapped the remote tip to it.
    if common_ancestor_sha.as_ref() == Some(&remote_commits[0].sha)
        && let Some(ca_idx) = common_ancestor_idx
        && remote_tip_mapping_is_stale(
            client,
            repo,
            owner,
            repo_name,
            &remote_commits[0],
            ca_idx,
            &mut hash_mapping,
        )?
    {
        // Stale mapping: remove it and re-search for the real ancestor
        let stale_sha = remote_commits[0].sha.clone();
        hash_mapping.remove_sha1(&stale_sha);
        hash_mapping.save()?;
        stale_shas.insert(stale_sha);

        (common_ancestor_sha, common_ancestor_idx) = find_common_ancestor(
            &remote_commits,
            &hash_mapping,
            &reachable_by_hash,
            &stale_shas,
        );
    }

    let new_remote_count =
        count_new_remote_commits(&remote_commits, common_ancestor_sha.as_deref());
    let new_local_count =
        count_new_local_commits(repo, timeline, local_head_idx, common_ancestor_idx)?;

    if new_remote_count == 0 {
        return Ok(up_to_date_result());
    }
    let remote_tip_sha = remote_commits[0].sha.clone();

    integrate(
        repo,
        Incoming {
            timeline,
            remote: &format!("{owner}/{repo_name}"),
            remote_tip: &remote_tip_sha,
            common_ancestor: common_ancestor_idx,
            remote_seals: new_remote_count,
            local_seals: new_local_count as usize,
        },
        |repo, onto| {
            import_commit_history_into(client, repo, owner, repo_name, onto, remote_commits)?;
            Ok(())
        },
        consent,
        force,
        collisions,
    )
}

/// Remote seals about to be integrated into a local timeline.
pub(super) struct Incoming<'a> {
    pub timeline: &'a str,
    /// The remote as shown to the user, e.g. `owner/repo`.
    pub remote: &'a str,
    /// The remote's own id for its tip: a Git commit id, or [`native_tip`].
    pub remote_tip: &'a str,
    pub common_ancestor: Option<u64>,
    pub remote_seals: usize,
    pub local_seals: usize,
}

/// Marks a tip id as an Ivaldi hash, which must never be recorded as a Git id.
const NATIVE_TIP: &str = "b3:";

pub(super) fn native_tip(hash_hex: &str) -> String {
    format!("{NATIVE_TIP}{hash_hex}")
}

/// Fast-forward or fuse `incoming` into the checked-out timeline, asking
/// first. `import` points the timeline it is given at the remote tip.
pub(super) fn integrate(
    repo: &mut Repo,
    incoming: Incoming<'_>,
    import: impl FnOnce(&mut Repo, &str) -> Result<(), SyncError>,
    consent: &mut dyn FnMut(usize, usize) -> bool,
    force: bool,
    collisions: Collisions<'_>,
) -> Result<SyncResult, SyncError> {
    let local_head_idx = repo.get_timeline_head(incoming.timeline)?;

    // Sync rewrites the workspace to match the incoming tree (overwriting and
    // deleting files), so any uncommitted change would be silently lost.
    // Refuse before touching anything if the working tree is dirty — unless
    // forced, since the user has then already consented to the overwrite on
    // the command line.
    if !force {
        ensure_workspace_clean(repo, local_head_idx)?;
    }

    // Consent gate: everything above only fetched and compared; everything
    // below mutates the user's timeline. Ivaldi never integrates remote
    // changes without permission.
    if !consent(incoming.remote_seals, incoming.local_seals) {
        return Err(SyncError::Declined);
    }

    // Sync moves the head and rewrites the working directory. Record both so
    // `ivaldi oops` can take the whole sync back — and, under --force, so the
    // uncommitted work being overwritten is recoverable rather than gone.
    let snapshot = crate::snapshot::take(repo, &repo.cas, "sync")
        .map_err(|e| SyncError::Other(e.to_string()))?;

    if incoming.local_seals == 0 {
        let journal = CheckoutJournal {
            timeline: incoming.timeline.to_string(),
            snapshot_id: snapshot,
            previous_head: local_head_idx,
            remote_tip: incoming.remote_tip.to_string(),
            force,
            undo: None,
        };
        return fast_forward(repo, journal, import);
    }

    if force {
        discard_staged_changes(repo)?;
    }

    let result = sync_diverged(repo, incoming, import, collisions);
    // A sync that backed out integrated nothing, so there is nothing for
    // `oops` to undo — and a snapshot of it would sit in front of the one the
    // user actually wants.
    if matches!(
        result,
        Err(SyncError::Cancelled | SyncError::Collisions(_) | SyncError::Parked { .. })
    ) {
        let _ = crate::snapshot::SnapshotManager::new(&repo.ivaldi_dir).remove(snapshot);
    }
    result
}

/// `checkout_tree_to_workspace` (used by every sync path) makes the workspace
/// exactly match the incoming tree: it overwrites modified files and deletes any
/// on-disk file not in that tree, including untracked ones. That is only safe
/// when the working tree already matches HEAD. Enforce that precondition so sync
/// can never destroy uncommitted work.
fn ensure_workspace_clean(repo: &Repo, local_head_idx: Option<u64>) -> Result<(), SyncError> {
    let head_tree = match local_head_idx {
        Some(idx) => repo.get_leaf(idx)?.map(|l| l.tree_root),
        None => None,
    };

    let cas = FileCas::new(repo.ivaldi_dir.join("objects"))?;
    let ws = crate::workspace::Workspace::new(&cas, &repo.work_dir, &repo.ivaldi_dir);
    let ignore = crate::ignore::load_pattern_cache(&repo.work_dir);
    let dirty: Vec<String> = ws
        .status(head_tree, &ignore)
        .map_err(|e| SyncError::Other(e.to_string()))?
        .into_iter()
        .filter(|f| f.state != crate::workspace::FileState::Unmodified)
        .map(|f| f.path)
        .collect();

    if dirty.is_empty() {
        return Ok(());
    }

    let shown: Vec<String> = dirty.iter().take(10).cloned().collect();
    let more = dirty.len() - shown.len();
    let suffix = if more > 0 {
        format!("\n  ... and {} more", more)
    } else {
        String::new()
    };
    Err(SyncError::Other(format!(
        "you have uncommitted changes that bringing in the remote seals would overwrite:\n  {}{}\n\n\
         Seal them ('ivaldi seal') or throw them away ('ivaldi reverse --all'), then try again.",
        shown.join("\n  "),
        suffix
    )))
}

/// Forced-sync counterpart to [`ensure_workspace_clean`]: drops the uncommitted
/// state the integration checkout cannot fix up itself. Working-tree files are
/// overwritten or deleted by the checkout; staged entries were gathered
/// against the pre-sync state and would otherwise resurrect discarded content
/// in the next seal.
fn discard_staged_changes(repo: &Repo) -> Result<(), SyncError> {
    let cas = FileCas::new(repo.ivaldi_dir.join("objects"))?;
    let mut ws = crate::workspace::Workspace::new(&cas, &repo.work_dir, &repo.ivaldi_dir);
    if !ws.staging.is_empty() {
        ws.staging.clear();
        ws.save().map_err(|e| SyncError::Other(e.to_string()))?;
    }
    Ok(())
}

/// A `SyncResult` for the nothing-to-do case.
pub(super) fn up_to_date_result() -> SyncResult {
    SyncResult {
        added: vec![],
        modified: vec![],
        deleted: vec![],
        no_changes: true,
        was_fast_forward: false,
        was_fused: false,
        conflicts: vec![],
    }
}

/// Sync step 1: build the set of leaf indices reachable from the local
/// timeline head. This prevents matching commits from OTHER timelines that
/// happen to be in the hash_mapping (e.g. after uploading a feature branch
/// whose commits later appear on main via a merge).
fn collect_local_reachable(repo: &Repo, local_head_idx: Option<u64>) -> BTreeSet<u64> {
    let mut reachable = BTreeSet::new();
    if let Some(head) = local_head_idx {
        let mut cur = Some(head);
        while let Some(idx) = cur {
            reachable.insert(idx);
            if let Ok(Some(leaf)) = repo.get_leaf(idx) {
                // Follow both prev_idx and merge parents
                for &midx in &leaf.merge_idxs {
                    // Shallow: just add direct merge parents
                    reachable.insert(midx);
                }
                cur = if leaf.has_parent() {
                    Some(leaf.prev_idx)
                } else {
                    None
                };
            } else {
                break;
            }
        }
    }
    reachable
}

/// Build the hash lookup once for ancestor searches. A repeated linear scan
/// of every leaf for every mapped commit made sync quadratic on long histories.
fn index_reachable_hashes(repo: &Repo, reachable: &BTreeSet<u64>) -> BTreeMap<B3Hash, u64> {
    reachable
        .iter()
        .filter_map(|&idx| {
            repo.get_leaf(idx)
                .ok()
                .flatten()
                .map(|leaf| (leaf.hash(), idx))
        })
        .collect()
}

/// Sync step 2: find the common ancestor — walk remote commits
/// newest→oldest, check the hash mapping, and only accept leaves that are
/// reachable from the local timeline head. Commits in `stale_shas` are
/// skipped (their mappings were found to be wrong).
fn find_common_ancestor(
    remote_commits: &[CommitInfo],
    hash_mapping: &HashMapping,
    reachable_by_hash: &BTreeMap<B3Hash, u64>,
    stale_shas: &BTreeSet<String>,
) -> (Option<String>, Option<u64>) {
    for commit in remote_commits {
        if stale_shas.contains(&commit.sha) {
            continue;
        }
        if let Some(b3) = hash_mapping.get_blake3(&commit.sha)
            && let Some(&idx) = reachable_by_hash.get(&b3)
        {
            return (Some(commit.sha.clone()), Some(idx));
        }
    }
    (None, None)
}

/// Sync step 3: compare the remote tip tree's path set against the local
/// tree at the supposed common ancestor. A mismatch means a previous buggy
/// sync created a wrong fuse commit and mapped the remote tip to it.
fn remote_tip_mapping_is_stale(
    client: &GitHubClient,
    repo: &Repo,
    owner: &str,
    repo_name: &str,
    remote_tip: &CommitInfo,
    ca_idx: u64,
    hash_mapping: &mut HashMapping,
) -> Result<bool, SyncError> {
    let Some(leaf) = repo.get_leaf(ca_idx)? else {
        return Ok(true);
    };
    let authenticated = leaf
        .meta
        .get("sync.remote_tip")
        .or_else(|| crate::remote::imported_id(&leaf));
    if authenticated.map(String::as_str) == Some(remote_tip.sha.as_str())
        || hash_mapping.is_verified(&remote_tip.sha)
    {
        // A fused seal authenticates the remote tip, while an imported seal
        // authenticates its Git identity. Native uploaded seals use the
        // persisted verification cache after their first remote comparison.
        return Ok(false);
    }
    let remote_tree = client.get_tree(owner, repo_name, &remote_tip.commit.tree.sha)?;
    let remote_paths: BTreeSet<&str> = remote_tree
        .tree
        .iter()
        .filter(|e| e.entry_type == "blob")
        .map(|e| e.path.as_str())
        .collect();

    let verify_cas = FileCas::new(repo.ivaldi_dir.join("objects"))?;
    let verify_store = FsStore::new(&verify_cas);
    let local_files = get_tree_files(repo, &verify_store, ca_idx)?;
    let local_paths: BTreeSet<&str> = local_files.keys().map(|s| s.as_str()).collect();

    let stale = remote_paths != local_paths;
    if !stale
        && hash_mapping.mark_verified(&remote_tip.sha)
        && let Err(e) = hash_mapping.save()
    {
        // This is an advisory performance cache. The authenticated map
        // and remote comparison already established correctness, so a
        // cache-write failure must not turn an up-to-date sync into an
        // operational failure.
        crate::logging::warn(&format!("could not cache remote-tip validation: {e}"));
    }
    Ok(stale)
}

/// Sync step 4: count new remote commits (those before the common ancestor
/// in the newest-first list).
fn count_new_remote_commits(remote_commits: &[CommitInfo], ca_sha: Option<&str>) -> usize {
    match ca_sha {
        Some(ca_sha) => remote_commits
            .iter()
            .take_while(|c| c.sha != ca_sha)
            .count(),
        None => remote_commits.len(),
    }
}

/// Sync step 5: count local commits since the common ancestor.
fn count_new_local_commits(
    repo: &Repo,
    timeline: &str,
    local_head_idx: Option<u64>,
    common_ancestor_idx: Option<u64>,
) -> Result<u64, SyncError> {
    match (local_head_idx, common_ancestor_idx) {
        (Some(head), Some(ancestor)) => {
            // Walk from head back to ancestor, counting steps
            let mut count = 0u64;
            let mut cur = Some(head);
            while let Some(idx) = cur {
                if idx == ancestor {
                    break;
                }
                if let Ok(Some(leaf)) = repo.get_leaf(idx) {
                    count += 1;
                    // A fuse seal merged the ancestor in as its second parent:
                    // everything before it on this side is already accounted
                    // for by the merge.
                    if leaf.merge_idxs.contains(&ancestor) {
                        break;
                    }
                    cur = if leaf.has_parent() {
                        Some(leaf.prev_idx)
                    } else {
                        None
                    };
                } else {
                    break;
                }
            }
            Ok(count)
        }
        (Some(_), None) => {
            // No common ancestor: all local commits are "new"
            Ok(repo.walk_history(timeline)?.len() as u64)
        }
        _ => Ok(0),
    }
}

/// Journal the original head and checkout policy before `advance` can move
/// the timeline or a forced sync clears staging, then bring the working
/// directory up to the new head.
fn fast_forward(
    repo: &mut Repo,
    journal: CheckoutJournal,
    advance: impl FnOnce(&mut Repo, &str) -> Result<(), SyncError>,
) -> Result<SyncResult, SyncError> {
    journal.save(repo)?;
    let update = (|| {
        advance(repo, &journal.timeline)?;
        crate::failpoint::fail_point("sync.ff_after_import");
        apply_sync_checkout(repo, &journal)
    })();
    let (added, modified, deleted) = update.map_err(checkout_retry_error)?;
    CheckoutJournal::clear(repo)?;

    Ok(SyncResult {
        added,
        modified,
        deleted,
        no_changes: false,
        was_fast_forward: true,
        was_fused: false,
        conflicts: vec![],
    })
}

/// Land harvested seals, already imported on `scratch`, on the existing local
/// `timeline` without ever dropping a local seal from it.
///
/// Returns the timeline the remote seals stay parked on when the two sides
/// have diverged; `None` when `timeline` now contains everything.
pub(super) fn land_harvest(
    repo: &mut Repo,
    timeline: &str,
    scratch: &str,
    remote_tip: &str,
) -> Result<Option<String>, SyncError> {
    let missing = |name: &str| SyncError::Other(format!("timeline '{name}' has no head"));
    let local = repo
        .get_timeline_head(timeline)?
        .ok_or_else(|| missing(timeline))?;
    let remote = repo
        .get_timeline_head(scratch)?
        .ok_or_else(|| missing(scratch))?;

    if repo.is_ancestor(remote, local)? {
        return Ok(None);
    }
    if !repo.is_ancestor(local, remote)? {
        // Harvesting the same diverged tip again must not pile up timelines.
        let prefix = scratch_name(timeline);
        let earlier = repo
            .list_timelines()?
            .into_iter()
            .find(|(name, head)| *head == remote && name != scratch && name.starts_with(&prefix));
        return Ok(Some(
            earlier.map_or_else(|| scratch.to_string(), |(name, _)| name),
        ));
    }
    if repo.current_timeline()? != timeline {
        repo.set_timeline_head(timeline, remote)?;
        return Ok(None);
    }

    // The checked-out timeline moves together with its files. Moving the head
    // alone would show the harvested changes reversed, and the next seal
    // would undo them.
    ensure_workspace_clean(repo, Some(local))?;
    let snapshot_id = crate::snapshot::take(repo, &repo.cas, "harvest")
        .map_err(|e| SyncError::Other(e.to_string()))?;
    let journal = CheckoutJournal {
        timeline: timeline.to_string(),
        snapshot_id,
        previous_head: Some(local),
        remote_tip: remote_tip.to_string(),
        force: false,
        undo: None,
    };
    fast_forward(repo, journal, |repo, timeline| {
        Ok(repo.set_timeline_head(timeline, remote)?)
    })?;
    Ok(None)
}

fn apply_sync_checkout(
    repo: &Repo,
    journal: &CheckoutJournal,
) -> Result<super::WorkspaceDelta, SyncError> {
    let store = FsStore::new(&repo.cas);
    let timeline = &journal.timeline;
    let (added, modified, deleted) =
        compute_workspace_delta(repo, &store, timeline, journal.previous_head)?;
    if journal.force {
        checkout_tree_to_workspace(repo, &store, timeline, journal.previous_head)?;
        discard_staged_changes(repo)?;
    } else if !(added.is_empty() && modified.is_empty() && deleted.is_empty()) {
        checkout_tree_delta_to_workspace(repo, &store, timeline, &added, &modified, &deleted)?;
    }
    Ok((added, modified, deleted))
}

fn checkout_retry_error(error: SyncError) -> SyncError {
    SyncError::Other(format!(
        "sync stopped before the working directory could be updated:\n  {error}\n\n\
         Fix the cause and run 'ivaldi sync' again to finish, or 'ivaldi oops' to undo the sync."
    ))
}

/// Sync diverged path: import remote commits into a temp timeline, three-way
/// fuse against the common ancestor, then clean up the temp timeline.
fn sync_diverged(
    repo: &mut Repo,
    incoming: Incoming<'_>,
    import: impl FnOnce(&mut Repo, &str) -> Result<(), SyncError>,
    collisions: Collisions<'_>,
) -> Result<SyncResult, SyncError> {
    let Incoming {
        timeline,
        remote,
        remote_tip: remote_tip_sha,
        common_ancestor: common_ancestor_idx,
        ..
    } = incoming;
    // Same value as captured before the ancestor search: nothing between
    // there and here mutates this timeline's head.
    let local_head_idx = repo.get_timeline_head(timeline)?;

    // Never assume that a name which looks internal belongs to sync: older
    // versions allowed users to create `__sync_*` timelines. Select a free
    // scratch name, then publish ownership before creating anything under it.
    let temp_timeline = allocate_temp_timeline(repo, timeline)?;
    let our_head = local_head_idx.unwrap_or(crate::leaf::NO_PARENT);
    write_sync_journal(
        repo,
        &SyncJournal {
            timeline: timeline.to_string(),
            temp_timeline: temp_timeline.clone(),
            remote_tip_sha: remote_tip_sha.to_string(),
            local_head: our_head,
            remote_head: None,
        },
    )?;

    // Create temp timeline pointing at the common ancestor, if known
    if let Some(ancestor_idx) = common_ancestor_idx {
        create_temp_timeline(repo, &temp_timeline, ancestor_idx)?;
    }
    crate::failpoint::fail_point("sync.after_temp_timeline");

    // Import remote history into temp timeline (fetch from real remote branch)
    import(repo, &temp_timeline)?;

    // Get file sets for three-way merge
    let cas = FileCas::new(repo.ivaldi_dir.join("objects"))?;
    let store = FsStore::new(&cas);

    // Each side's tree; the file maps merge content, the trees merge modes.
    let tree_of = |idx: Option<u64>| -> Result<Option<B3Hash>, SyncError> {
        Ok(match idx {
            Some(idx) => Some(
                repo.get_leaf(idx)?
                    .ok_or_else(|| SyncError::Other(format!("leaf {} not found", idx)))?
                    .tree_root,
            ),
            None => None,
        })
    };
    let base_tree = tree_of(common_ancestor_idx)?;
    let our_tree = tree_of(local_head_idx)?;
    let their_head_idx = repo.get_timeline_head(&temp_timeline)?;
    let their_tree = tree_of(their_head_idx)?;
    let base_files = crate::pick::tree_files(&store, base_tree).map_err(SyncError::Other)?;
    let our_files = crate::pick::tree_files(&store, our_tree).map_err(SyncError::Other)?;
    let their_files = crate::pick::tree_files(&store, their_tree).map_err(SyncError::Other)?;

    // Auto-fuse
    let fuse_result = crate::fuse::FuseEngine::fuse(
        &store,
        &base_files,
        &our_files,
        &their_files,
        crate::fuse::Strategy::Auto,
    );

    let mut merged_files = fuse_result.merged_files;
    if !fuse_result.conflicts.is_empty() {
        // Nothing local has moved yet: the remote seals are imported under a
        // scratch timeline and that is all. Backing out is dropping that
        // timeline and the journal that owns it — the same thing
        // `recover_interrupted_sync` does for a sync that never fused.
        let back_out = |repo: &Repo| {
            cleanup_temp_timeline(repo, &temp_timeline);
            let _ = fs::remove_file(repo.ivaldi_dir.join(SYNC_JOURNAL));
        };
        match collisions {
            Collisions::Ask(resolver) => {
                let labels = crate::resolve::Labels {
                    mine: timeline,
                    theirs: remote,
                    on_quit: "cancels the sync; nothing has been integrated",
                };
                for conflict in &fuse_result.conflicts {
                    match crate::resolve::resolve_conflict(&store, conflict, labels, resolver) {
                        Ok(Some(hash)) => {
                            merged_files.insert(conflict.path.clone(), hash);
                        }
                        Ok(None) => {
                            merged_files.remove(&conflict.path);
                        }
                        Err(stop) => {
                            back_out(repo);
                            return Err(match stop {
                                crate::resolve::Stop::Cancelled => SyncError::Cancelled,
                                crate::resolve::Stop::Unresolvable(why) => {
                                    SyncError::Other(format!("{why}\nNothing was integrated."))
                                }
                            });
                        }
                    }
                }
            }
            Collisions::Refuse => {
                let described = crate::resolve::describe_conflicts(&store, &fuse_result.conflicts);
                back_out(repo);
                return Err(SyncError::Collisions(described));
            }
            Collisions::Park => {
                let files = crate::resolve::describe_conflicts(&store, &fuse_result.conflicts);
                // Only the journal goes: it marks a sync in flight and would
                // block every other command. The scratch timeline stays, as
                // an ordinary timeline; fusing it removes it.
                fs::remove_file(repo.ivaldi_dir.join(SYNC_JOURNAL))?;
                return Err(SyncError::Parked {
                    timeline: temp_timeline,
                    files,
                });
            }
            Collisions::Markers => {
                // Conflicts — write both sides into the workspace, save merge state,
                // and report. The timeline head does NOT move: the merge is finished
                // by 'ivaldi fuse --continue', not by sync.
                let (_marked, _binary) = crate::fuse::write_conflict_markers(
                    &store,
                    &repo.work_dir,
                    &fuse_result.conflicts,
                    timeline,
                    &temp_timeline,
                );
                let conflicts: Vec<String> = fuse_result
                    .conflicts
                    .iter()
                    .map(|c| c.path.clone())
                    .collect();
                let result = save_sync_conflicts(repo, &temp_timeline, timeline, conflicts)?;
                // The successfully published merge-state record now owns the temporary
                // timeline. Leaving the sync journal would block `fuse --continue`,
                // which is the command needed to resolve this documented state.
                fs::remove_file(repo.ivaldi_dir.join(SYNC_JOURNAL))?;
                return Ok(result);
            }
        }
    }

    // Build merged tree
    let merged_tree = store.build_merged_tree(&merged_files, base_tree, our_tree, their_tree)?;

    // Create fuse commit
    let their_head = their_head_idx.unwrap_or(crate::leaf::NO_PARENT);

    // The fuse seal is published like any other seal, so it needs a complete
    // "Name <email>" identity; Git hosts reject a commit whose author has no
    // email. Use whoever is running the sync, as `fuse` does.
    let author = repo
        .config()
        .author()
        .unwrap_or_else(|| SYNC_FALLBACK_AUTHOR.to_string());
    let mut fuse_leaf = Leaf::new(
        merged_tree,
        timeline,
        &author,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
        format!("Fused sync from {remote} (branch: {timeline})"),
    );
    fuse_leaf.prev_idx = our_head;
    if their_head != crate::leaf::NO_PARENT {
        fuse_leaf.merge_idxs = vec![their_head];
    }
    fuse_leaf
        .meta
        .insert("sync.remote_tip".into(), remote_tip_sha.to_string());

    // The merged tree nodes were written to the CAS without their directory
    // entries being durable; flush before the commit record references them.
    cas.flush()?;
    write_sync_journal(
        repo,
        &SyncJournal {
            timeline: timeline.to_string(),
            temp_timeline: temp_timeline.clone(),
            remote_tip_sha: remote_tip_sha.to_string(),
            local_head: our_head,
            remote_head: Some(their_head),
        },
    )?;
    repo.commit_raw(fuse_leaf, timeline)?;
    crate::failpoint::fail_point("sync.after_fuse_commit");

    // Update workspace
    checkout_tree_to_workspace(repo, &store, timeline, Some(our_head))?;

    // The next sync recognizes the remote tip through the imported seal that
    // carries its Git identity, which is the fuse seal's merge parent.
    crate::failpoint::fail_point("sync.before_tip_remap");
    map_remote_tip_to_imported_leaf(repo, remote_tip_sha, their_head)?;

    cleanup_temp_timeline(repo, &temp_timeline);
    let _ = fs::remove_file(repo.ivaldi_dir.join(SYNC_JOURNAL));
    crate::failpoint::fail_point("sync.after_cleanup");

    let (added, modified, deleted) = compute_file_changes(&base_files, &merged_files);

    Ok(SyncResult {
        added,
        modified,
        deleted,
        no_changes: false,
        was_fast_forward: false,
        was_fused: true,
        conflicts: vec![],
    })
}

/// Finish or roll back the small cross-file window around a diverged sync.
/// The append-only fuse transaction is authoritative only when its parents
/// exactly match the journal; otherwise no fuse landed and the temp state is
/// discarded. Repeating this recovery is harmless.
pub(super) fn recover_interrupted_sync(repo: &mut Repo) -> Result<(), SyncError> {
    let path = repo.ivaldi_dir.join(SYNC_JOURNAL);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let journal: SyncJournal = serde_json::from_slice(&bytes)
        .map_err(|e| SyncError::Other(format!("corrupt sync journal: {e}")))?;
    crate::refname::validate_timeline_name(&journal.timeline)
        .map_err(|e| SyncError::Other(format!("unsafe sync journal timeline: {e}")))?;
    crate::refname::validate_timeline_name(&journal.temp_timeline)
        .map_err(|e| SyncError::Other(format!("unsafe sync journal temp timeline: {e}")))?;

    let landed = if let Some(remote_head) = journal.remote_head {
        if let Some(idx) = repo.get_timeline_head(&journal.timeline)? {
            repo.get_leaf(idx)?.filter(|leaf| {
                leaf.prev_idx == journal.local_head && leaf.merge_idxs.contains(&remote_head)
            })
        } else {
            None
        }
    } else {
        None
    };
    if let (Some(_), Some(remote_head)) = (&landed, journal.remote_head) {
        map_remote_tip_to_imported_leaf(repo, &journal.remote_tip_sha, remote_head)?;
        let cas = FileCas::new(repo.ivaldi_dir.join("objects"))?;
        let store = FsStore::new(&cas);
        checkout_tree_to_workspace(repo, &store, &journal.timeline, Some(journal.local_head))?;
    }
    cleanup_temp_timeline(repo, &journal.temp_timeline);
    fs::remove_file(&path)?;
    Ok(())
}

/// Complete the local checkout before contacting the remote. If import
/// stopped at an intermediate seal, the next sync still checks for arrivals.
pub(crate) fn finish_interrupted_checkout(repo: &Repo) -> Result<bool, SyncError> {
    let Some(journal) = CheckoutJournal::load(repo)? else {
        return Ok(false);
    };
    if journal.undo.is_some() {
        return Err(SyncError::Other(
            "an undo of the interrupted sync is in progress; run 'ivaldi oops' again".into(),
        ));
    }
    let Some(head) = repo.get_timeline_head(&journal.timeline)? else {
        CheckoutJournal::clear(repo)?;
        return Ok(false);
    };
    let leaf = repo
        .get_leaf(head)?
        .ok_or_else(|| SyncError::Other(format!("leaf {head} not found")))?;
    let reached_tip = crate::remote::imported_id(&leaf) == Some(&journal.remote_tip)
        || HashMapping::new(&repo.ivaldi_dir).get_blake3(&journal.remote_tip) == Some(leaf.hash());
    if Some(head) != journal.previous_head || reached_tip {
        apply_sync_checkout(repo, &journal).map_err(checkout_retry_error)?;
    }
    CheckoutJournal::clear(repo)?;
    Ok(reached_tip)
}

fn write_sync_journal(repo: &Repo, journal: &SyncJournal) -> Result<(), SyncError> {
    let journal_bytes = serde_json::to_vec(journal)
        .map_err(|e| SyncError::Other(format!("cannot encode sync journal: {e}")))?;
    atomic_write(&repo.ivaldi_dir.join(SYNC_JOURNAL), &journal_bytes)?;
    Ok(())
}

/// Scratch timeline for remote seals; `fuse` drops timelines named like this
/// once a merge references them.
fn scratch_name(timeline: &str) -> String {
    format!("__sync_{timeline}")
}

/// Choose a scratch timeline without claiming any pre-existing user name.
/// The repository process lock serializes CLI callers between this check and
/// journal publication; direct library callers must provide the same writer
/// isolation required by every other mutating repository operation.
pub(super) fn allocate_temp_timeline(repo: &Repo, timeline: &str) -> Result<String, SyncError> {
    let base = scratch_name(timeline);
    for suffix in 0..=10_000u32 {
        let candidate = if suffix == 0 {
            base.clone()
        } else {
            format!("{base}_{suffix}")
        };
        let ref_path = timeline_ref_path(&repo.ivaldi_dir, &candidate)
            .map_err(|e| SyncError::Other(e.to_string()))?;
        if repo.get_timeline_head(&candidate)?.is_none() && !ref_path.exists() {
            return Ok(candidate);
        }
    }
    Err(SyncError::Other(format!(
        "cannot allocate a temporary timeline for {timeline:?}: all candidate names are occupied"
    )))
}

/// Create the temp sync timeline pointing at the common ancestor.
fn create_temp_timeline(
    repo: &Repo,
    temp_timeline: &str,
    ancestor_idx: u64,
) -> Result<(), SyncError> {
    let ref_path = timeline_ref_path(&repo.ivaldi_dir, temp_timeline)
        .map_err(|e| SyncError::Other(e.to_string()))?;
    if let Some(parent) = ref_path.parent() {
        fs::create_dir_all(parent)?;
    }
    atomic_write(&ref_path, b"")?;
    repo.store.set_timeline_head(temp_timeline, ancestor_idx)?;
    Ok(())
}

/// Best-effort removal of the temp sync timeline (head entry + ref file).
pub(super) fn cleanup_temp_timeline(repo: &Repo, temp_timeline: &str) {
    let _ = repo.store.remove_timeline_head(temp_timeline);
    if let Ok(path) = timeline_ref_path(&repo.ivaldi_dir, temp_timeline) {
        let _ = fs::remove_file(path);
    }
}

/// Author recorded on a fuse seal when `user.name`/`user.email` are not set.
const SYNC_FALLBACK_AUTHOR: &str = "ivaldi-sync <ivaldi-sync@localhost>";

/// Point the remote tip SHA at the imported seal that IS that commit.
///
/// The fuse seal must never take the tip's SHA: it is a different commit (it
/// also carries the local side), and push treats a mapped SHA the server
/// advertises as proof the server already holds that seal and every tree and
/// blob in it — so the files only the fuse produced would never be sent.
fn map_remote_tip_to_imported_leaf(
    repo: &Repo,
    remote_tip_sha: &str,
    imported_tip_idx: u64,
) -> Result<(), SyncError> {
    if imported_tip_idx == crate::leaf::NO_PARENT || remote_tip_sha.starts_with(NATIVE_TIP) {
        return Ok(());
    }
    let Some(imported_tip) = repo.get_leaf(imported_tip_idx)? else {
        return Ok(());
    };
    let mut hash_mapping = HashMapping::new(&repo.ivaldi_dir);
    if hash_mapping.get_blake3(remote_tip_sha) != Some(imported_tip.hash()) {
        hash_mapping.insert(remote_tip_sha, imported_tip.hash());
        hash_mapping.save()?;
    }
    Ok(())
}

/// Save merge state for a conflicted sync so the user can resolve and
/// continue.
fn save_sync_conflicts(
    repo: &Repo,
    temp_timeline: &str,
    timeline: &str,
    conflicts: Vec<String>,
) -> Result<SyncResult, SyncError> {
    let merge_state = crate::repo::MergeState {
        source_timeline: temp_timeline.to_string(),
        target_timeline: timeline.to_string(),
        strategy: "auto".into(),
        conflicts: conflicts.clone(),
    };
    repo.save_merge_state(&merge_state)?;

    Ok(SyncResult {
        added: vec![],
        modified: vec![],
        deleted: vec![],
        no_changes: false,
        was_fast_forward: false,
        was_fused: false,
        conflicts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::{AuthorInfo, CommitDetail, ParentRef, TreeRef};
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn commit_info(sha: &str, parents: &[&str]) -> CommitInfo {
        CommitInfo {
            sha: sha.to_string(),
            commit: CommitDetail {
                message: "msg".into(),
                author: AuthorInfo {
                    name: "A".into(),
                    email: "a@x".into(),
                    date: None,
                },
                tree: TreeRef { sha: "t".into() },
            },
            parents: parents
                .iter()
                .map(|p| ParentRef { sha: p.to_string() })
                .collect(),
        }
    }

    /// Forge a repo with a 3-seal chain on main; returns the repo.
    fn repo_with_chain() -> (tempfile::TempDir, Repo) {
        let dir = tempfile::tempdir().unwrap();
        crate::forge::forge(dir.path()).unwrap();
        let mut repo = Repo::open(dir.path()).unwrap();
        let cas = FileCas::new(dir.path().join(".ivaldi/objects")).unwrap();
        let store = FsStore::new(&cas);
        for i in 0..3u8 {
            let (blob, _) = store.put_blob(&[i]).unwrap();
            use crate::fsmerkle::{Entry, MODE_FILE, NodeKind};
            let tree = store
                .put_tree(vec![Entry {
                    name: "f".into(),
                    mode: MODE_FILE,
                    kind: NodeKind::Blob,
                    hash: blob,
                }])
                .unwrap();
            repo.commit(tree, "t <t@x>", &format!("c{}", i)).unwrap();
        }
        (dir, repo)
    }

    #[test]
    fn count_new_remote_commits_stops_at_common_ancestor() {
        let commits = vec![
            commit_info("tip", &["mid"]),
            commit_info("mid", &["base"]),
            commit_info("base", &[]),
        ];
        assert_eq!(count_new_remote_commits(&commits, Some("mid")), 1);
        assert_eq!(count_new_remote_commits(&commits, Some("tip")), 0);
        assert_eq!(count_new_remote_commits(&commits, None), 3);
        assert_eq!(count_new_remote_commits(&commits, Some("unknown")), 3);
    }

    #[test]
    fn collect_local_reachable_walks_prev_chain() {
        let (_dir, repo) = repo_with_chain();
        let reachable = collect_local_reachable(&repo, Some(2));
        assert!(reachable.contains(&0) && reachable.contains(&1) && reachable.contains(&2));
        assert_eq!(collect_local_reachable(&repo, None).len(), 0);
    }

    #[test]
    fn count_new_local_commits_counts_steps_to_ancestor() {
        let (_dir, repo) = repo_with_chain();
        assert_eq!(
            count_new_local_commits(&repo, "main", Some(2), Some(0)).unwrap(),
            2
        );
        assert_eq!(
            count_new_local_commits(&repo, "main", Some(2), Some(2)).unwrap(),
            0
        );
        // No common ancestor: every local commit is new.
        assert_eq!(
            count_new_local_commits(&repo, "main", Some(2), None).unwrap(),
            3
        );
    }

    #[test]
    fn find_common_ancestor_skips_stale_and_unreachable() {
        let (_dir, repo) = repo_with_chain();
        let mut mapping = HashMapping::new(&repo.ivaldi_dir);
        let leaf1 = repo.get_leaf(1).unwrap().unwrap();
        mapping.insert("remote-mid", leaf1.hash());
        // Also map the tip to a leaf NOT reachable from the searched head.
        let leaf2 = repo.get_leaf(2).unwrap().unwrap();
        mapping.insert("remote-tip", leaf2.hash());

        let commits = vec![
            commit_info("remote-tip", &["remote-mid"]),
            commit_info("remote-mid", &["remote-base"]),
        ];
        // Reachable set limited to leaves 0-1: the tip's mapping (leaf 2) is
        // outside it, so the mid commit must win.
        let reachable: BTreeSet<u64> = [0u64, 1].into();
        let reachable_by_hash = index_reachable_hashes(&repo, &reachable);
        let (sha, idx) =
            find_common_ancestor(&commits, &mapping, &reachable_by_hash, &BTreeSet::new());
        assert_eq!(sha.as_deref(), Some("remote-mid"));
        assert_eq!(idx, Some(1));

        // Marking the mid stale skips it entirely.
        let stale: BTreeSet<String> = ["remote-mid".to_string(), "remote-tip".to_string()].into();
        let (sha, idx) = find_common_ancestor(&commits, &mapping, &reachable_by_hash, &stale);
        assert_eq!(sha, None);
        assert_eq!(idx, None);
    }

    #[test]
    fn up_to_date_sync_uses_one_tip_request() {
        const TIP: &str = "1111111111111111111111111111111111111111";
        const TREE: &str = "2222222222222222222222222222222222222222";

        let dir = tempfile::tempdir().unwrap();
        crate::forge::forge(dir.path()).unwrap();
        let mut repo = Repo::open(dir.path()).unwrap();
        let cas = FileCas::new(dir.path().join(".ivaldi/objects")).unwrap();
        let store = FsStore::new(&cas);
        let tree = store.build_tree_from_map(&BTreeMap::new()).unwrap();
        cas.flush().unwrap();
        let mut leaf = Leaf::new(tree, "main", "Remote", 1, "tip");
        leaf.meta.insert("git.sha1".into(), TIP.into());
        let committed = repo.commit_raw(leaf, "main").unwrap();
        let mut mapping = HashMapping::new(&repo.ivaldi_dir);
        mapping.insert(TIP, committed.hash);
        mapping.save().unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 4096];
            let read = stream.read(&mut request).unwrap();
            let first = String::from_utf8_lossy(&request[..read]);
            let path = first
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap()
                .to_string();
            let body = format!(
                r#"[{{"sha":"{TIP}","commit":{{"message":"tip","author":{{"name":"Remote","email":"r@example.com"}},"tree":{{"sha":"{TREE}"}}}},"parents":[]}}]"#
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
            path
        });

        let base = format!("http://{address}");
        let client = GitHubClient::with_base_urls(&base, &base);
        let result = sync_timeline(
            &client,
            &mut repo,
            "owner",
            "repo",
            "main",
            &mut |_, _| panic!("up-to-date sync must not request consent"),
            false,
            Collisions::Refuse,
        )
        .unwrap();
        let path = server.join().unwrap();

        assert!(result.no_changes);
        assert!(
            path.contains("/commits?sha=main&per_page=1&page=1"),
            "{path}"
        );
    }

    /// Sync must refuse when the workspace has uncommitted changes, since the
    /// checkout would overwrite modified files and delete untracked ones.
    #[test]
    fn ensure_workspace_clean_refuses_uncommitted_changes() {
        let dir = tempfile::tempdir().unwrap();
        crate::forge::forge(dir.path()).unwrap();
        let mut repo = Repo::open(dir.path()).unwrap();
        let cas = FileCas::new(dir.path().join(".ivaldi/objects")).unwrap();
        let store = FsStore::new(&cas);

        let mut files = BTreeMap::new();
        files.insert("a.txt".to_string(), b"hello".to_vec());
        let tree = store.build_tree_from_map(&files).unwrap();
        repo.commit(tree, "author", "init").unwrap();
        let head = repo.get_timeline_head("main").unwrap();

        // Make the workspace match HEAD, then it must pass.
        checkout_tree_to_workspace(&repo, &store, "main", None).unwrap();
        assert!(ensure_workspace_clean(&repo, head).is_ok());

        // An uncommitted edit must block sync, naming the file.
        fs::write(dir.path().join("a.txt"), b"local edit").unwrap();
        let err = ensure_workspace_clean(&repo, head).unwrap_err();
        assert!(
            err.to_string().contains("a.txt"),
            "error should name the dirty file: {err}"
        );

        // An untracked file must also block sync (it would be deleted).
        fs::write(dir.path().join("a.txt"), b"hello").unwrap();
        fs::write(dir.path().join("new.txt"), b"local only").unwrap();
        assert!(ensure_workspace_clean(&repo, head).is_err());
    }

    /// Forced sync drops staged entries gathered against the pre-sync state;
    /// the clear must persist so a reloaded workspace stays clean.
    #[test]
    fn discard_staged_changes_clears_staging() {
        let dir = tempfile::tempdir().unwrap();
        crate::forge::forge(dir.path()).unwrap();
        let repo = Repo::open(dir.path()).unwrap();
        let cas = FileCas::new(dir.path().join(".ivaldi/objects")).unwrap();
        let store = FsStore::new(&cas);
        let (blob, _) = store.put_blob(b"staged body").unwrap();

        let mut ws = crate::workspace::Workspace::new(&cas, dir.path(), &repo.ivaldi_dir);
        ws.staging.stage("a.txt", blob);
        ws.save().unwrap();
        assert!(!ws.staging.is_empty());

        discard_staged_changes(&repo).unwrap();

        let ws = crate::workspace::Workspace::new(&cas, dir.path(), &repo.ivaldi_dir);
        assert!(ws.staging.is_empty(), "staging must stay cleared on reload");

        // Nothing staged is not an error.
        discard_staged_changes(&repo).unwrap();
    }

    /// A stranded `__sync_<name>` timeline from a crashed sync must be
    /// removable, and cleanup must leave the repo fully consistent.
    #[test]
    fn stranded_temp_timeline_cleanup_is_safe() {
        let (dir, repo) = repo_with_chain();
        create_temp_timeline(&repo, "__sync_main", 1).unwrap();
        assert_eq!(repo.get_timeline_head("__sync_main").unwrap(), Some(1));

        cleanup_temp_timeline(&repo, "__sync_main");
        assert!(repo.get_timeline_head("__sync_main").unwrap().is_none());
        assert!(
            !timeline_ref_path(&repo.ivaldi_dir, "__sync_main")
                .unwrap()
                .exists()
        );
        drop(repo);
        let report = crate::verify::verify(dir.path(), true);
        assert!(report.ok, "verify --full failed: {:?}", report.checks);
    }

    const DIVERGED_BASE_COMMIT: &str = "1111111111111111111111111111111111111111";
    const DIVERGED_REMOTE_TIP: &str = "2222222222222222222222222222222222222222";
    const DIVERGED_BASE_TREE: &str = "3333333333333333333333333333333333333333";
    const DIVERGED_TIP_TREE: &str = "4444444444444444444444444444444444444444";
    const DIVERGED_BASE_BLOB: &str = "5555555555555555555555555555555555555555";
    const DIVERGED_REMOTE_BLOB: &str = "6666666666666666666666666666666666666666";

    /// A remote "main" of base → tip (tip adds remote.txt) and a local main
    /// of base → local seal (adds local.txt), so the two have diverged.
    fn diverged_repo() -> (tempfile::TempDir, Repo) {
        use crate::fsmerkle::{Entry, MODE_FILE, NodeKind};
        let dir = tempfile::tempdir().unwrap();
        crate::forge::forge(dir.path()).unwrap();
        let mut repo = Repo::open(dir.path()).unwrap();
        let cas = FileCas::new(dir.path().join(".ivaldi/objects")).unwrap();
        let store = FsStore::new(&cas);
        let (base_blob, _) = store.put_blob(b"base\n").unwrap();
        let base_entry = Entry {
            name: "base.txt".into(),
            mode: MODE_FILE,
            kind: NodeKind::Blob,
            hash: base_blob,
        };
        let base_tree = store.put_tree(vec![base_entry.clone()]).unwrap();
        let mut base_leaf = Leaf::new(base_tree, "main", "Remote <r@example.com>", 1, "base");
        base_leaf
            .meta
            .insert("git.sha1".into(), DIVERGED_BASE_COMMIT.into());
        cas.flush().unwrap();
        let base = repo.commit_raw(base_leaf, "main").unwrap();

        let (local_blob, _) = store.put_blob(b"local\n").unwrap();
        let local_tree = store
            .put_tree(vec![
                base_entry,
                Entry {
                    name: "local.txt".into(),
                    mode: MODE_FILE,
                    kind: NodeKind::Blob,
                    hash: local_blob,
                },
            ])
            .unwrap();
        cas.flush().unwrap();
        repo.commit(local_tree, "Local <l@example.com>", "local change")
            .unwrap();
        let mut mapping = HashMapping::new(&repo.ivaldi_dir);
        mapping.insert(DIVERGED_BASE_COMMIT, base.hash);
        mapping.insert(DIVERGED_BASE_BLOB, base_blob);
        mapping.save().unwrap();
        std::fs::write(dir.path().join("base.txt"), b"base\n").unwrap();
        std::fs::write(dir.path().join("local.txt"), b"local\n").unwrap();
        (dir, repo)
    }

    fn diverged_mock_response(path: &str) -> String {
        if path.contains("/commits?") {
            return format!(
                r#"[
{{"sha":"{DIVERGED_REMOTE_TIP}","commit":{{"message":"remote change","author":{{"name":"Remote","email":"r@example.com","date":"2024-01-02T00:00:00Z"}},"tree":{{"sha":"{DIVERGED_TIP_TREE}"}}}},"parents":[{{"sha":"{DIVERGED_BASE_COMMIT}"}}]}},
{{"sha":"{DIVERGED_BASE_COMMIT}","commit":{{"message":"base","author":{{"name":"Remote","email":"r@example.com","date":"2024-01-01T00:00:00Z"}},"tree":{{"sha":"{DIVERGED_BASE_TREE}"}}}},"parents":[]}}
]"#
            );
        }
        if path.contains(&format!("/git/trees/{DIVERGED_TIP_TREE}")) {
            return format!(
                r#"{{"sha":"{DIVERGED_TIP_TREE}","truncated":false,"tree":[
{{"path":"base.txt","mode":"100644","type":"blob","size":5,"sha":"{DIVERGED_BASE_BLOB}"}},
{{"path":"remote.txt","mode":"100644","type":"blob","size":7,"sha":"{DIVERGED_REMOTE_BLOB}"}}
]}}"#
            );
        }
        if path.ends_with("/remote.txt") {
            return "remote\n".into();
        }
        format!(r#"{{"message":"unexpected mock path: {path}"}}"#)
    }

    /// Run one sync of `main` against a mock GitHub serving the remote side
    /// of [`diverged_repo`].
    fn sync_diverged_against_mock(repo: &mut Repo) -> SyncResult {
        sync_against_mock(repo).unwrap()
    }

    /// [`diverged_repo`] without the local seal: the remote is simply ahead.
    fn fast_forward_repo() -> (tempfile::TempDir, Repo) {
        use crate::fsmerkle::{Entry, MODE_FILE, NodeKind};
        let dir = tempfile::tempdir().unwrap();
        crate::forge::forge(dir.path()).unwrap();
        let mut repo = Repo::open(dir.path()).unwrap();
        let cas = FileCas::new(dir.path().join(".ivaldi/objects")).unwrap();
        let store = FsStore::new(&cas);
        let (base_blob, _) = store.put_blob(b"base\n").unwrap();
        let base_tree = store
            .put_tree(vec![Entry {
                name: "base.txt".into(),
                mode: MODE_FILE,
                kind: NodeKind::Blob,
                hash: base_blob,
            }])
            .unwrap();
        let mut base_leaf = Leaf::new(base_tree, "main", "Remote <r@example.com>", 1, "base");
        base_leaf
            .meta
            .insert("git.sha1".into(), DIVERGED_BASE_COMMIT.into());
        cas.flush().unwrap();
        let base = repo.commit_raw(base_leaf, "main").unwrap();
        let mut mapping = HashMapping::new(&repo.ivaldi_dir);
        mapping.insert(DIVERGED_BASE_COMMIT, base.hash);
        mapping.insert(DIVERGED_BASE_BLOB, base_blob);
        mapping.save().unwrap();
        std::fs::write(dir.path().join("base.txt"), b"base\n").unwrap();
        (dir, repo)
    }

    /// Make the working directory unwritable so a checkout into it fails, as
    /// one did over files a `sudo` run had left owned by root. `None` when
    /// running as root, which no permission stops.
    #[cfg(unix)]
    fn lock_work_dir(dir: &std::path::Path) -> Option<()> {
        use std::os::unix::fs::PermissionsExt;
        if rustix::process::geteuid().is_root() {
            return None;
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
        Some(())
    }

    #[cfg(unix)]
    fn unlock_work_dir(dir: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A fast-forward whose file updates fail has already moved the head.
    /// It must say so and leave a journal, and the next sync must bring the
    /// files up to the head — not report "up to date" over a working tree
    /// that still holds the old seal.
    #[cfg(unix)]
    #[test]
    fn failed_fast_forward_checkout_is_finished_by_the_next_sync() {
        let (dir, mut repo) = fast_forward_repo();
        if lock_work_dir(dir.path()).is_none() {
            return;
        }
        let err = sync_against_mock(&mut repo).unwrap_err().to_string();
        unlock_work_dir(dir.path());

        assert!(
            err.contains("remote.txt"),
            "error must name the file: {err}"
        );
        assert!(err.contains("run 'ivaldi sync' again"), "{err}");
        assert!(repo.ivaldi_dir.join(SYNC_CHECKOUT).exists());
        assert!(!dir.path().join("remote.txt").exists());

        let again = sync_against_mock(&mut repo).unwrap();
        assert!(again.no_changes);
        assert_eq!(
            fs::read(dir.path().join("remote.txt")).unwrap(),
            b"remote\n"
        );
        assert!(!repo.ivaldi_dir.join(SYNC_CHECKOUT).exists());
        let head = repo.get_timeline_head("main").unwrap();
        assert!(ensure_workspace_clean(&repo, head).is_ok());
    }

    /// `oops` after such a failure puts head and files back together, which
    /// leaves the sync nothing to finish.
    #[cfg(unix)]
    #[test]
    fn oops_after_a_failed_fast_forward_checkout_clears_its_journal() {
        let (dir, mut repo) = fast_forward_repo();
        let before = repo.get_timeline_head("main").unwrap();
        if lock_work_dir(dir.path()).is_none() {
            return;
        }
        sync_against_mock(&mut repo).unwrap_err();
        unlock_work_dir(dir.path());

        let snapshot = crate::snapshot::SnapshotManager::new(&repo.ivaldi_dir)
            .latest()
            .unwrap()
            .unwrap();
        let mut journal = CheckoutJournal::load(&repo).unwrap().unwrap();
        assert_eq!(journal.snapshot_id, snapshot.id);
        journal.begin_undo(&repo).unwrap();
        crate::snapshot::restore(&repo, &repo.cas, &snapshot).unwrap();
        CheckoutJournal::clear(&repo).unwrap();

        assert_eq!(repo.get_timeline_head("main").unwrap(), before);
        assert!(!repo.ivaldi_dir.join(SYNC_CHECKOUT).exists());
        assert!(ensure_workspace_clean(&repo, before).is_ok());
    }

    fn sync_against_mock(repo: &mut Repo) -> Result<SyncResult, SyncError> {
        with_mock_github(|client| {
            sync_timeline(
                client,
                repo,
                "o",
                "r",
                "main",
                &mut |_, _| true,
                false,
                Collisions::Refuse,
            )
        })
    }

    /// Run `f` with a client for a mock GitHub serving
    /// [`diverged_mock_response`].
    fn with_mock_github<T>(f: impl FnOnce(&GitHubClient) -> T) -> T {
        with_mock_responses(diverged_mock_response, f)
    }

    fn with_mock_responses<T>(
        respond: fn(&str) -> String,
        f: impl FnOnce(&GitHubClient) -> T,
    ) -> T {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let server_done = Arc::clone(&done);
        let server = std::thread::spawn(move || {
            while !server_done.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut request = [0u8; 8192];
                        let read = stream.read(&mut request).unwrap_or(0);
                        let first = String::from_utf8_lossy(&request[..read]);
                        let path = first
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/")
                            .to_string();
                        let body = respond(&path);
                        let status = if body.contains("unexpected mock path") {
                            "404 Not Found"
                        } else {
                            "200 OK"
                        };
                        let response = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                    Err(error) => panic!("mock server failed: {error}"),
                }
            }
        });
        let base = format!("http://{address}");
        let client = GitHubClient::with_base_urls(&base, &base);
        let result = f(&client);
        done.store(true, Ordering::Release);
        server.join().unwrap();
        result
    }

    /// Repositories older than format 4 used to flatten these on sync, and the
    /// next upload then published the loss.
    #[cfg(unix)]
    #[test]
    fn sync_keeps_exec_bits_and_symlinks_in_every_repository_format() {
        use crate::fsmerkle::{MODE_EXEC, MODE_FILE, MODE_SYMLINK};
        use std::os::unix::fs::PermissionsExt;

        fn respond(path: &str) -> String {
            if path.contains(&format!("/git/trees/{DIVERGED_TIP_TREE}")) {
                return format!(
                    r#"{{"sha":"{DIVERGED_TIP_TREE}","truncated":false,"tree":[
{{"path":"base.txt","mode":"100644","type":"blob","size":5,"sha":"{DIVERGED_BASE_BLOB}"}},
{{"path":"bin","mode":"040000","type":"tree","sha":"{}"}},
{{"path":"bin/run.sh","mode":"100755","type":"blob","size":10,"sha":"{DIVERGED_REMOTE_BLOB}"}},
{{"path":"link","mode":"120000","type":"blob","size":8,"sha":"{}"}}
]}}"#,
                    "8".repeat(40),
                    "7".repeat(40)
                );
            }
            if path.ends_with("/bin/run.sh") {
                return "#!/bin/sh\n".into();
            }
            if path.ends_with("/link") {
                return "base.txt".into();
            }
            diverged_mock_response(path)
        }

        for format in [3, 4] {
            let (dir, mut repo) = fast_forward_repo();
            fs::write(
                repo.ivaldi_dir.join("FORMAT"),
                format!("format = {format}\nmin_ivaldi = 0.1.2\nfeatures =\n"),
            )
            .unwrap();
            let result = with_mock_responses(respond, |client| {
                sync_timeline(
                    client,
                    &mut repo,
                    "o",
                    "r",
                    "main",
                    &mut |_, _| true,
                    false,
                    Collisions::Refuse,
                )
            })
            .unwrap();
            assert!(result.was_fast_forward);

            let head = repo.get_timeline_head("main").unwrap().unwrap();
            let tree = repo.get_leaf(head).unwrap().unwrap().tree_root;
            let files = FsStore::new(&repo.cas).tree_blobs(Some(tree)).unwrap();
            assert_eq!(files["base.txt"].1, MODE_FILE);
            assert_eq!(files["bin/run.sh"].1, MODE_EXEC, "format {format}");
            assert_eq!(files["link"].1, MODE_SYMLINK, "format {format}");
            let script = fs::metadata(dir.path().join("bin/run.sh")).unwrap();
            assert_eq!(script.permissions().mode() & 0o111, 0o111);
            assert!(dir.path().join("link").is_symlink());
            assert!(ensure_workspace_clean(&repo, Some(head)).is_ok());
        }
    }

    fn plan_push_over_remote_tip(repo: &Repo) -> crate::git_remote::PushPlan {
        let head = repo.get_timeline_head("main").unwrap().unwrap();
        let advertised = vec![crate::git_remote::AdvertisedRef {
            id: DIVERGED_REMOTE_TIP.into(),
            name: "refs/heads/main".into(),
        }];
        let mapping = HashMapping::new(&repo.ivaldi_dir);
        crate::git_remote::plan_push(repo, "main", head, &advertised, &mapping, false, false)
            .unwrap()
    }

    fn assert_push_carries_the_local_side(plan: &crate::git_remote::PushPlan) {
        use crate::git_remote::{GitObjectKind, git_object_id};
        let local_blob = git_object_id(GitObjectKind::Blob, b"local\n");
        assert!(
            plan.objects
                .keys()
                .any(|sha| hex::encode(sha) == local_blob),
            "the pack leaves out local.txt, which the server has never seen"
        );
        let fuse = plan
            .objects
            .values()
            .find(|object| {
                object.kind == GitObjectKind::Commit
                    && String::from_utf8_lossy(&object.body).contains("Fused sync")
            })
            .expect("the fuse seal is not in the pack");
        let body = String::from_utf8_lossy(&fuse.body);
        assert!(
            body.contains(&format!("parent {DIVERGED_REMOTE_TIP}")),
            "the fuse commit does not merge the remote tip:\n{body}"
        );
        assert_eq!(body.lines().filter(|l| l.starts_with("parent ")).count(), 2);
        let author = body.lines().find(|l| l.starts_with("author ")).unwrap();
        assert!(
            author.contains('<') && author.contains('>'),
            "the fuse commit has no author email: {author}"
        );
    }

    #[test]
    fn diverged_sync_keeps_the_remote_tip_on_the_imported_seal() {
        let (_dir, mut repo) = diverged_repo();
        let result = sync_diverged_against_mock(&mut repo);
        assert!(result.was_fused);

        let head = repo.get_timeline_head("main").unwrap().unwrap();
        let fuse = repo.get_leaf(head).unwrap().unwrap();
        let mapping = HashMapping::new(&repo.ivaldi_dir);
        let mapped = mapping.get_blake3(DIVERGED_REMOTE_TIP).unwrap();
        assert_ne!(
            mapped,
            fuse.hash(),
            "the remote tip was mapped to the fuse seal"
        );
        let imported_tip = repo.get_leaf(fuse.merge_idxs[0]).unwrap().unwrap();
        assert_eq!(mapped, imported_tip.hash());
        assert_eq!(
            imported_tip.meta.get("git.sha1").map(String::as_str),
            Some(DIVERGED_REMOTE_TIP)
        );
        assert_eq!(mapping.get_sha1(fuse.hash()), None);
        assert!(fuse.author.contains('<'), "fuse author: {}", fuse.author);

        assert_push_carries_the_local_side(&plan_push_over_remote_tip(&repo));
    }

    #[test]
    fn push_repairs_a_remote_tip_mapped_to_a_fuse_seal_by_an_older_sync() {
        let (dir, mut repo) = diverged_repo();
        sync_diverged_against_mock(&mut repo);

        // What older syncs left behind: the remote tip claims to be the fuse
        // seal, which made push skip every file the fuse seal produced.
        let head = repo.get_timeline_head("main").unwrap().unwrap();
        let fuse = repo.get_leaf(head).unwrap().unwrap();
        let mut mapping = HashMapping::new(&repo.ivaldi_dir);
        mapping.insert(DIVERGED_REMOTE_TIP, fuse.hash());
        mapping.save().unwrap();

        assert_push_carries_the_local_side(&plan_push_over_remote_tip(&repo));
        let repaired = HashMapping::new(&repo.ivaldi_dir);
        assert_ne!(repaired.get_blake3(DIVERGED_REMOTE_TIP), Some(fuse.hash()));

        // A later sync of the unchanged remote is still a no-op.
        let again = sync_diverged_against_mock(&mut repo);
        assert!(again.no_changes);
        drop(repo);
        assert!(crate::verify::verify(dir.path(), true).ok);
    }

    #[test]
    fn sync_after_an_older_fuse_does_not_mistake_local_work_for_the_remote() {
        let (_dir, mut repo) = diverged_repo();
        sync_diverged_against_mock(&mut repo);
        let head = repo.get_timeline_head("main").unwrap().unwrap();
        let fuse = repo.get_leaf(head).unwrap().unwrap();
        let mut mapping = HashMapping::new(&repo.ivaldi_dir);
        mapping.insert(DIVERGED_REMOTE_TIP, fuse.hash());
        mapping.save().unwrap();

        assert!(crate::remote::heal_sync_fuse_aliases(&repo, &mut mapping));
        assert_eq!(
            mapping.get_blake3(DIVERGED_REMOTE_TIP),
            Some(repo.get_leaf(fuse.merge_idxs[0]).unwrap().unwrap().hash())
        );
        assert_eq!(mapping.get_sha1(fuse.hash()), None);
        assert!(!crate::remote::heal_sync_fuse_aliases(&repo, &mut mapping));
        assert_eq!(
            count_new_local_commits(&repo, "main", Some(head), Some(fuse.merge_idxs[0])).unwrap(),
            1,
            "only the fuse seal is local work on top of the imported remote tip"
        );
    }

    /// Upload `main` to a remote sitting at [`DIVERGED_REMOTE_TIP`], through
    /// the real fast-forward check. Returns the outcome and the head each
    /// accepted push would have sent.
    fn upload_against_mock(
        repo: &mut Repo,
        timeline: &str,
    ) -> (Result<super::super::UploadOutcome, SyncError>, Vec<u64>) {
        let mut pushed = Vec::new();
        let outcome = with_mock_github(|client| {
            super::super::upload::upload_with(
                client,
                repo,
                "o",
                "r",
                timeline,
                false,
                Collisions::Refuse,
                |repo| {
                    let head = repo.get_timeline_head(timeline).unwrap().unwrap();
                    let mapping = HashMapping::new(&repo.ivaldi_dir);
                    crate::git_remote::check_push_fast_forward(
                        repo,
                        &mapping,
                        timeline,
                        DIVERGED_REMOTE_TIP,
                        head,
                        false,
                    )?;
                    pushed.push(head);
                    Ok(crate::git_remote::PushReport {
                        unpack_ok: true,
                        unpack_error: None,
                        refs: vec![],
                        skipped_tags: vec![],
                    })
                },
            )
        });
        (outcome, pushed)
    }

    /// Harvest `main` from the mock onto the existing local timeline.
    fn harvest_against_mock(repo: &mut Repo) -> Result<Option<String>, SyncError> {
        let branch = crate::remote::RemoteBranch {
            name: "main".into(),
            sha1: DIVERGED_REMOTE_TIP.into(),
        };
        with_mock_github(|client| {
            super::super::land_branch(repo, &branch.name, |repo, onto| {
                let commits = client.list_commits("o", "r", "main", 0)?;
                let import = import_commit_history_into(client, repo, "o", "r", onto, commits)?;
                Ok((import, branch.sha1.clone()))
            })
        })
        .map(|(_, parked)| parked)
    }

    /// A CI commit lands on the remote after every push; the next upload must
    /// fuse it in and go through on the first attempt.
    #[test]
    fn upload_fuses_incoming_seals_and_pushes_in_one_go() {
        let (dir, mut repo) = diverged_repo();
        let sealed = repo.get_timeline_head("main").unwrap().unwrap();

        let (outcome, pushed) = upload_against_mock(&mut repo, "main");
        let outcome = outcome.unwrap();

        assert!(outcome.integrated.unwrap().was_fused);
        assert!(outcome.report.is_some());
        let head = repo.get_timeline_head("main").unwrap().unwrap();
        assert_eq!(pushed, vec![head]);
        assert!(repo.is_ancestor(sealed, head).unwrap());
        assert_push_carries_the_local_side(&plan_push_over_remote_tip(&repo));
        for file in ["base.txt", "local.txt", "remote.txt"] {
            assert!(dir.path().join(file).exists(), "{file} is missing");
        }
        assert!(ensure_workspace_clean(&repo, Some(head)).is_ok());
    }

    #[test]
    fn upload_with_nothing_local_only_fast_forwards() {
        let (dir, mut repo) = fast_forward_repo();
        let (outcome, pushed) = upload_against_mock(&mut repo, "main");
        let outcome = outcome.unwrap();
        assert!(outcome.integrated.unwrap().was_fast_forward);
        assert!(outcome.report.is_none());
        assert!(pushed.is_empty());
        assert!(dir.path().join("remote.txt").exists());
    }

    #[test]
    fn upload_never_integrates_over_unsealed_work_or_another_timeline() {
        let (dir, mut repo) = diverged_repo();
        let head = repo.get_timeline_head("main").unwrap();
        fs::write(dir.path().join("local.txt"), b"unsealed\n").unwrap();

        let (outcome, pushed) = upload_against_mock(&mut repo, "main");
        assert!(outcome.unwrap_err().to_string().contains("local.txt"));
        assert!(pushed.is_empty());

        repo.create_timeline("other", None).unwrap();
        repo.switch_timeline("other").unwrap();
        let (outcome, pushed) = upload_against_mock(&mut repo, "main");
        assert!(matches!(
            outcome,
            Err(SyncError::GitRemote(
                crate::git_remote::GitRemoteError::NonFastForward { .. }
            ))
        ));
        assert!(pushed.is_empty());

        assert_eq!(repo.get_timeline_head("main").unwrap(), head);
        assert_eq!(
            fs::read(dir.path().join("local.txt")).unwrap(),
            b"unsealed\n"
        );
    }

    /// Harvest used to point the timeline at the remote tip whatever it held,
    /// leaving local seals on a leaf no timeline reached.
    #[test]
    fn harvest_keeps_local_seals_when_the_remote_diverged() {
        let (dir, mut repo) = diverged_repo();
        let sealed = repo.get_timeline_head("main").unwrap();

        let parked = harvest_against_mock(&mut repo).unwrap().unwrap();
        assert_eq!(repo.get_timeline_head("main").unwrap(), sealed);
        assert!(dir.path().join("local.txt").exists());

        // Again: same answer, no second scratch timeline.
        assert_eq!(
            harvest_against_mock(&mut repo).unwrap(),
            Some(parked.clone())
        );
        assert_eq!(repo.list_timelines().unwrap().len(), 2);

        // The advice harvest gives leads to an accepted upload.
        let crate::fuse_op::Planned::Plan(plan) =
            crate::fuse_op::plan(&repo, &parked, crate::fuse::Strategy::Auto).unwrap()
        else {
            panic!("the parked seals are not in main yet");
        };
        assert!(plan.conflicts.is_empty());
        crate::fuse_op::seal(&mut repo, &plan).unwrap();
        assert_eq!(repo.list_timelines().unwrap().len(), 1);
        let (outcome, pushed) = upload_against_mock(&mut repo, "main");
        assert!(outcome.unwrap().integrated.is_none());
        assert_eq!(pushed.len(), 1);

        // And with everything already in, harvest leaves the head alone.
        assert_eq!(harvest_against_mock(&mut repo).unwrap(), None);
        assert_eq!(repo.get_timeline_head("main").unwrap(), Some(pushed[0]));
        drop(repo);
        assert!(crate::verify::verify(dir.path(), true).ok);
    }

    /// Moving the checked-out head without its files showed the harvested
    /// changes reversed, so the next seal undid them.
    #[test]
    fn harvest_fast_forward_moves_the_files_with_the_head() {
        let (dir, mut repo) = fast_forward_repo();
        let before = repo.get_timeline_head("main").unwrap();

        fs::write(dir.path().join("base.txt"), b"unsealed\n").unwrap();
        assert!(harvest_against_mock(&mut repo).is_err());
        assert_eq!(repo.get_timeline_head("main").unwrap(), before);
        assert_eq!(repo.list_timelines().unwrap().len(), 1);

        fs::write(dir.path().join("base.txt"), b"base\n").unwrap();
        assert_eq!(harvest_against_mock(&mut repo).unwrap(), None);
        let head = repo.get_timeline_head("main").unwrap();
        assert_ne!(head, before);
        assert_eq!(
            fs::read(dir.path().join("remote.txt")).unwrap(),
            b"remote\n"
        );
        assert!(ensure_workspace_clean(&repo, head).is_ok());
        assert!(!repo.ivaldi_dir.join(SYNC_CHECKOUT).exists());
    }
}
