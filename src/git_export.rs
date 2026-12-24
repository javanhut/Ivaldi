//! Translate an Ivaldi history slice into git-format objects + packfile.
//!
//! HTTPS and SSH push use the advertised object format throughout export.
//! N is the raw ID width (20 for SHA-1 or 32 for SHA-256). The legacy
//! public SHA-1 entry points default to 20 bytes.
//!
//! Three translations happen here:
//!
//! 1. **Blob**. Ivaldi blob CAS bytes are *literally* `"blob <size>\0<content>"`
//!    — the same canonical envelope git uses. We strip the header to get the
//!    raw body for packing; the Git object ID is over the full envelope.
//!
//! 2. **Tree**. Ivaldi trees use a custom uvarint encoding. We load each
//!    Ivaldi tree, recursively translate every entry, and emit the git tree
//!    body (`<mode> <name>\0<binary-object-id>` per entry, sorted by name).
//!
//! 3. **Commit**. Ivaldi `Leaf` doesn't map 1:1 to a git commit. We mint a
//!    canonical git commit body from the leaf's fields:
//!
//!    ```text
//!    tree <object-id-hex>\n
//!    parent <object-id-hex>\n  (zero or more, in prev_idx + merge_idxs order)
//!    author <Name> <<email>> <unix-secs> <±HHMM>\n
//!    committer <Name> <<email>> <unix-secs> <±HHMM>\n
//!    \n
//!    <message>
//!    ```
//!
//!    For leaves originally imported from git (the `download` path stashes
//!    `git.committer`, `git.committer_time`, `git.committer_tz`,
//!    `git.author_tz` in `leaf.meta`), we faithfully reconstruct the
//!    committer line, which means the round-tripped commit hashes match
//!    the originals byte-for-byte.

use std::collections::{BTreeMap, BTreeSet};

use crate::cas::FileCas;
use crate::fsmerkle::{self, FsStore, NodeKind};
use crate::git_remote::{GitObjectKind, object_digest};
use crate::hash::B3Hash;
use crate::leaf::{Leaf, NO_PARENT};
use crate::repo::Repo;

/// One git object ready to be packed.
#[derive(Debug, Clone)]
pub struct GitObject<const N: usize = 20> {
    pub sha1: [u8; N],
    pub kind: GitObjectKind,
    /// Raw object body (no `<type> <size>\0` envelope — the pack writer
    /// adds its own framing).
    pub body: Vec<u8>,
}

/// Result of translating an Ivaldi commit chain to git.
#[derive(Debug)]
pub struct ExportResult<const N: usize = 20> {
    /// Every distinct git object we need to send (commits + trees + blobs).
    /// Keyed + deduped by Git object ID.
    pub objects: BTreeMap<[u8; N], GitObject<N>>,
    /// Git object ID of the new tip commit (the value `git-receive-pack`
    /// expects on the right-hand side of its update command).
    pub tip_sha1: [u8; N],
    /// Seal index → Git object ID for every leaf that now has one, whether it was
    /// translated here or already mapped. Lets a caller name a seal in a ref
    /// update without re-deriving the translation.
    pub leaf_to_git: BTreeMap<u64, [u8; N]>,
}

/// Translate every commit reachable from `head_idx` along `prev_idx +
/// merge_idxs` into git objects.
///
/// `server_has_sha1` is the set of Git object IDs the *target* server already
/// advertised — only commits whose mapped object ID is in this set are
/// skipped (i.e. their tree+blob translation is also skipped, since the
/// server already has them). Pass an empty set for an empty remote.
///
/// A seal that already is a Git commit — imported or exported
/// before (`known_mapping`) — keeps that exact ID. It is never minted
/// again: it is sent only when its bytes reproduce byte-for-byte, and is
/// otherwise referenced as a parent the server must already hold. Minting a
/// fresh commit for it would put a second, parallel copy of history on the
/// portal. Only seals with no Git identity get new commits.
pub fn export_chain(
    repo: &Repo,
    head_idx: u64,
    known_mapping: &crate::remote::HashMapping,
    server_has_sha1: &BTreeSet<[u8; 20]>,
) -> Result<ExportResult, ExportError> {
    export_roots(repo, &[head_idx], known_mapping, server_has_sha1)
}

/// Translate the history reachable from several seals at once.
///
/// `roots[0]` is the primary — its Git object ID becomes `tip_sha1`. Extra roots
/// exist so a push can carry tags whose targets sit off the branch being
/// pushed: their commits have to reach the server too, and sharing one
/// traversal keeps the tree/blob translation caches (and the O(leaves) seed
/// scan) from being repeated per tag.
pub fn export_roots(
    repo: &Repo,
    roots: &[u64],
    known_mapping: &crate::remote::HashMapping,
    server_has_sha1: &BTreeSet<[u8; 20]>,
) -> Result<ExportResult, ExportError> {
    export_roots_incremental(repo, roots, known_mapping, server_has_sha1, &[])
}

/// A commit the server advertised: the local leaf it maps to, and its Git ID.
pub(crate) type RemoteTip<const N: usize> = (u64, [u8; N]);

/// Translate several seals while omitting filesystem objects known to be
/// reachable from the remote's advertised tips.
///
/// Commit reachability and filesystem-object reachability are deliberately
/// separate. `server_has_sha1` controls where history traversal stops;
/// `remote_tips` controls which tree/blob bodies may be left out of the pack,
/// and only once [`proven_remote_objects`] has checked them.
pub(crate) fn export_roots_incremental<const N: usize>(
    repo: &Repo,
    roots: &[u64],
    known_mapping: &crate::remote::HashMapping,
    server_has_sha1: &BTreeSet<[u8; N]>,
    remote_tips: &[RemoteTip<N>],
) -> Result<ExportResult<N>, ExportError> {
    let primary = *roots
        .first()
        .ok_or_else(|| ExportError::Other("export needs at least one root".into()))?;
    let cas = FileCas::new(repo.ivaldi_dir.join("objects"))
        .map_err(|e| ExportError::Other(format!("cas: {}", e)))?;
    let store = FsStore::new(&cas);

    // Per-translation state.
    let mut objects: BTreeMap<[u8; N], GitObject<N>> = BTreeMap::new();
    let mut leaf_to_git: BTreeMap<u64, [u8; N]> = BTreeMap::new();
    let mut tree_translation_cache: BTreeMap<B3Hash, [u8; N]> = BTreeMap::new();
    // Reload independently so identities computed during this export can be
    // persisted without changing the caller's remote-state snapshot. The map
    // records deterministic object identity, not proof that any one portal
    // has the object.
    let mut identity_mapping = crate::remote::HashMapping::new(&repo.ivaldi_dir);
    let identity_count_before = identity_mapping.len();

    // Seals the server holds a commit for, by whatever SHA it advertised.
    // With a map that is already many-to-one (one seal, two Git commits) this
    // is how the copy the server actually has is preferred.
    let server_leaves = server_leaves(known_mapping, server_has_sha1);
    let identity = |leaf: &Leaf| seal_git_identity_on(leaf, known_mapping, &server_leaves);

    // A Git receiver already has every tree/blob reachable from each
    // advertised commit. Built on first use: an up-to-date timeline never
    // needs it.
    let mut remote_objects: Option<BTreeMap<B3Hash, [u8; N]>> = None;

    // Walk back from the roots. A seal that already has a Git identity is
    // never re-minted: it either reproduces that exact commit (and is sent,
    // with its ancestry walked further) or it is referenced by SHA as a
    // boundary. Only seals with no identity at all get new commits.
    let mut order: Vec<u64> = Vec::new();
    let mut boundaries: Vec<(u64, [u8; N])> = Vec::new();
    let mut visited: BTreeSet<u64> = BTreeSet::new();
    let mut stack: Vec<u64> = roots.to_vec();
    while let Some(idx) = stack.pop() {
        if !visited.insert(idx) {
            continue;
        }
        let Some(leaf) = repo
            .get_leaf(idx)
            .map_err(|e| ExportError::Other(e.to_string()))?
        else {
            continue;
        };
        let Some(sha1) = identity(&leaf) else {
            order.push(idx);
            stack.extend(leaf.all_parents());
            continue;
        };
        leaf_to_git.insert(idx, sha1);
        if server_has_sha1.contains(&sha1) {
            continue;
        }
        let parent_shas: Option<Vec<[u8; N]>> = leaf
            .all_parents()
            .into_iter()
            .map(|p| {
                repo.get_leaf(p)
                    .ok()
                    .flatten()
                    .and_then(|parent| identity(&parent))
            })
            .collect();
        // A shallow boundary lost its parents locally, so it can never
        // reproduce its commit; it stays a reference to the original.
        let reproduced = match parent_shas {
            Some(parents) if !leaf.meta.contains_key("git.shallow") => {
                let remote = remote_objects.get_or_insert_with(|| {
                    proven_remote_objects(repo, &store, remote_tips, &identity_mapping, &identity)
                });
                reproduce_commit(
                    &store,
                    &leaf,
                    sha1,
                    &dedup_parents(parents),
                    &mut tree_translation_cache,
                    &mut objects,
                    remote,
                    &mut identity_mapping,
                )?
            }
            _ => false,
        };
        if reproduced {
            stack.extend(leaf.all_parents());
        } else {
            boundaries.push((idx, sha1));
        }
    }
    // Indices are monotonic in commit order, so ascending is
    // parents-before-children.
    order.sort_unstable();

    // A shallow-boundary leaf is a root only because `--depth` told the server
    // to withhold its ancestry. Exporting one mints a parentless git commit,
    // so publishing it would replace the remote's real history with a
    // truncated copy — and `--force` would make that stick. Reaching one here
    // means the server does NOT already have it, so this only fires when the
    // push would actually rewrite history, not when adding work on top of a
    // shallow clone.
    for idx in &order {
        if let Ok(Some(leaf)) = repo.get_leaf(*idx)
            && leaf.meta.contains_key("git.shallow")
        {
            return Err(ExportError::Other(format!(
                "seal {} came from a shallow download and its ancestry was never fetched — \
                 pushing it would truncate the remote's history; \
                 re-download without --depth/--skip-history to push this timeline",
                leaf.hash().short8()
            )));
        }
    }

    // An empty portal has none of the referenced commits, so a boundary there
    // can only end in a rejected pack. Say why instead.
    if server_has_sha1.is_empty()
        && let Some(&(idx, sha1)) = boundaries.first()
    {
        let short = repo
            .get_leaf(idx)
            .ok()
            .flatten()
            .map(|l| l.hash().short8())
            .unwrap_or_default();
        return Err(ExportError::Other(format!(
            "seal {short} is git commit {}, which this portal does not have, and that commit \
             cannot be reproduced exactly from the local seal (import does not keep every \
             dotfile); push this history to the new portal with git from a clone of the \
             original, then upload on top of it",
            hex::encode(sha1)
        )));
    }

    refuse_reminted_copies(repo, &order, &server_leaves)?;

    for idx in &order {
        let leaf = repo
            .get_leaf(*idx)
            .map_err(|e| ExportError::Other(e.to_string()))?
            .ok_or_else(|| ExportError::Other(format!("leaf {} vanished", idx)))?;

        // Translate the tree first — commit body needs the tree ID.
        let remote = remote_objects.get_or_insert_with(|| {
            proven_remote_objects(repo, &store, remote_tips, &identity_mapping, &identity)
        });
        let tree_sha1 = translate_tree_incremental(
            &store,
            leaf.tree_root,
            &BTreeMap::new(),
            &mut tree_translation_cache,
            &mut objects,
            remote,
            &mut identity_mapping,
        )?;

        // Every parent is either minted earlier in `order` or has an identity.
        let mut parents: Vec<[u8; N]> = Vec::new();
        for p in leaf.all_parents() {
            if let Some(sha) = leaf_to_git.get(&p).copied() {
                parents.push(sha);
            }
        }
        let parents = dedup_parents(parents);

        let body = mint_git_commit_body(&leaf, &tree_sha1, &parents);
        let sha1 = object_digest::<N>(GitObjectKind::Commit, &body);
        objects.insert(
            sha1,
            GitObject {
                sha1,
                kind: GitObjectKind::Commit,
                body,
            },
        );
        leaf_to_git.insert(*idx, sha1);
        identity_mapping.insert_identity(&hex::encode(sha1), leaf.hash());
    }

    // This cache is an optimization and every entry is reproducible from the
    // authenticated local object, so a cache-write failure must not turn an
    // otherwise valid upload into a failure.
    if identity_mapping.len() != identity_count_before
        && let Err(e) = identity_mapping.save()
    {
        crate::logging::warn(&format!("could not persist Git object identities: {e}"));
    }

    // Name the primary explicitly rather than trusting traversal order: with
    // several roots the last translated commit is not necessarily the branch
    // tip, and a root the server already had is never translated at all.
    let tip_sha1 = leaf_to_git
        .get(&primary)
        .copied()
        .ok_or_else(|| ExportError::Other(format!("seal {primary} has no git identity to push")))?;

    Ok(ExportResult {
        objects,
        tip_sha1,
        leaf_to_git,
    })
}

/// The trees and blobs the server is proven to hold, as Ivaldi hash → Git ID.
///
/// A seal mapped to an advertised commit does not have to hold the same files:
/// an import may have dropped entries or modes. So each tip's Git tree ID is
/// recomputed from its seal and compared with the real one. Git IDs are
/// Merkle hashes, so a matching root proves every ID below it. A tip that
/// does not match proves nothing, and its objects are sent like any others.
fn proven_remote_objects<const N: usize>(
    repo: &Repo,
    store: &FsStore<'_>,
    remote_tips: &[RemoteTip<N>],
    mapping: &crate::remote::HashMapping,
    identity: &dyn Fn(&Leaf) -> Option<[u8; N]>,
) -> BTreeMap<B3Hash, [u8; N]> {
    let mut computed = BTreeMap::new();
    let mut proven = BTreeMap::new();
    for &(idx, commit_id) in remote_tips {
        let Ok(Some(leaf)) = repo.get_leaf(idx) else {
            continue;
        };
        if proven.contains_key(&leaf.tree_root) {
            continue;
        }
        // Leaving objects out is an optimization: a snapshot that cannot be
        // read here is simply not proven.
        let Ok(tree_id) = git_tree_id(store, leaf.tree_root, mapping, &mut computed) else {
            continue;
        };
        if is_commit_tree(repo, &leaf, commit_id, &tree_id, identity) {
            // Cannot fail: every tree below was just read and identified.
            let _ = collect_identified(store, leaf.tree_root, &computed, &mut proven);
        }
    }
    proven
}

/// Whether `tree_id` is the tree of the Git commit `commit_id` that `leaf`
/// stands for: by the tree recorded at import, or by rebuilding the commit.
fn is_commit_tree<const N: usize>(
    repo: &Repo,
    leaf: &Leaf,
    commit_id: [u8; N],
    tree_id: &[u8; N],
    identity: &dyn Fn(&Leaf) -> Option<[u8; N]>,
) -> bool {
    let imported_as = crate::remote::imported_id(leaf).and_then(|id| decode_oid::<N>(id));
    if imported_as == Some(commit_id)
        && let Some(recorded) = leaf.meta.get("git.tree")
    {
        return decode_oid::<N>(recorded).as_ref() == Some(tree_id);
    }
    let parents: Option<Vec<[u8; N]>> = leaf
        .all_parents()
        .into_iter()
        .map(|p| repo.get_leaf(p).ok().flatten().and_then(|l| identity(&l)))
        .collect();
    parents.is_some_and(|parents| {
        let body = mint_git_commit_body(leaf, tree_id, &dedup_parents(parents));
        object_digest::<N>(GitObjectKind::Commit, &body) == commit_id
    })
}

/// Git ID of an Ivaldi tree, always computed from its entries. Blob IDs may
/// come from `mapping`, which saves reading file contents; a wrong one there
/// only makes the resulting tree ID match nothing.
fn git_tree_id<const N: usize>(
    store: &FsStore<'_>,
    tree_hash: B3Hash,
    mapping: &crate::remote::HashMapping,
    computed: &mut BTreeMap<B3Hash, [u8; N]>,
) -> Result<[u8; N], ExportError> {
    if let Some(id) = computed.get(&tree_hash) {
        return Ok(*id);
    }
    let tree = store
        .load_tree(tree_hash)
        .map_err(|e| ExportError::Other(e.to_string()))?;
    let body = git_tree_body(&tree.entries, |entry| match entry.kind {
        NodeKind::Tree => git_tree_id(store, entry.hash, mapping, computed),
        NodeKind::Blob => {
            if let Some(id) = computed.get(&entry.hash) {
                return Ok(*id);
            }
            let id = match mapping.get_git_id(entry.hash, N * 2).and_then(decode_oid) {
                Some(id) => id,
                None => {
                    let (_, content) = store
                        .load_blob(entry.hash)
                        .map_err(|e| ExportError::Other(e.to_string()))?;
                    object_digest::<N>(GitObjectKind::Blob, &content)
                }
            };
            computed.insert(entry.hash, id);
            Ok(id)
        }
    })?;
    let id = object_digest::<N>(GitObjectKind::Tree, &body);
    computed.insert(tree_hash, id);
    Ok(id)
}

/// Copy the IDs of `tree_hash` and everything below it into `out`.
fn collect_identified<const N: usize>(
    store: &FsStore<'_>,
    tree_hash: B3Hash,
    computed: &BTreeMap<B3Hash, [u8; N]>,
    out: &mut BTreeMap<B3Hash, [u8; N]>,
) -> Result<(), ExportError> {
    let mut stack = vec![tree_hash];
    while let Some(tree_hash) = stack.pop() {
        if out.contains_key(&tree_hash) {
            continue;
        }
        let tree = store
            .load_tree(tree_hash)
            .map_err(|e| ExportError::Other(e.to_string()))?;
        for entry in tree.entries {
            match entry.kind {
                NodeKind::Blob => {
                    if let Some(id) = computed.get(&entry.hash) {
                        out.insert(entry.hash, *id);
                    }
                }
                NodeKind::Tree => stack.push(entry.hash),
            }
        }
        if let Some(id) = computed.get(&tree_hash) {
            out.insert(tree_hash, *id);
        }
    }
    Ok(())
}

/// One ref `git-receive-pack` should be told to update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefUpdate<const N: usize = 20> {
    /// Full ref name, e.g. `refs/tags/v1.0`.
    pub name: String,
    /// What the ref should point at afterwards.
    pub new_sha1: [u8; N],
}

/// Mint the git side of a set of tags, appending any new objects to `objects`.
///
/// A lightweight tag's ref points straight at the target commit. An annotated
/// one needs a tag object, which is minted here byte-for-byte the way git
/// would — the identity, timestamp and UTC offset all feed its object ID, which is
/// why a downloaded tag round-trips to the same object it arrived as.
///
/// Every target must already appear in `leaf_to_git`; callers get that by
/// passing the tag targets to [`export_roots`] as extra roots.
pub fn export_tags<const N: usize>(
    tags: &[crate::tags::Tag],
    leaf_to_git: &BTreeMap<u64, [u8; N]>,
    objects: &mut BTreeMap<[u8; N], GitObject<N>>,
) -> Result<Vec<RefUpdate<N>>, ExportError> {
    if !matches!(N, 20 | 32) {
        return Err(ExportError::Other("unsupported Git object ID width".into()));
    }
    let mut updates = Vec::with_capacity(tags.len());
    for tag in tags {
        let target = leaf_to_git.get(&tag.target_index).copied().ok_or_else(|| {
            ExportError::Other(format!(
                "tag '{}' names seal {} which has no git identity to push",
                tag.name, tag.target_index
            ))
        })?;

        let new_sha1 = match tag.kind {
            crate::tags::TagKind::Lightweight => target,
            crate::tags::TagKind::Annotated => {
                let body = mint_git_tag_body(tag, &target);
                let sha1 = object_digest::<N>(GitObjectKind::Tag, &body);
                objects.insert(
                    sha1,
                    GitObject {
                        sha1,
                        kind: GitObjectKind::Tag,
                        body,
                    },
                );
                sha1
            }
        };
        updates.push(RefUpdate {
            name: format!("refs/tags/{}", tag.name),
            new_sha1,
        });
    }
    Ok(updates)
}

/// Canonical git annotated-tag body.
fn mint_git_tag_body<const N: usize>(tag: &crate::tags::Tag, target: &[u8; N]) -> Vec<u8> {
    use std::fmt::Write;
    let mut s = String::new();
    let _ = writeln!(s, "object {}", hex::encode(target));
    let _ = writeln!(s, "type commit");
    let _ = writeln!(s, "tag {}", tag.name);
    let _ = writeln!(
        s,
        "tagger {} {} {}",
        tag.tagger.as_deref().unwrap_or("unknown <unknown>"),
        tag.timestamp.unwrap_or(0),
        tag.tagger_tz.as_deref().unwrap_or("+0000"),
    );
    s.push('\n');
    s.push_str(tag.message.as_deref().unwrap_or(""));
    s.into_bytes()
}

// =====================================================================
// Topological traversal
// =====================================================================

/// The Git commit a seal already is, if any.
///
/// An imported seal's authenticated source ID wins: it is the commit the
/// seal was made from, and the hash map may also name re-minted copies of it.
/// Otherwise the identity export recorded in the hash map is used.
pub(crate) fn seal_git_identity<const N: usize>(
    leaf: &Leaf,
    mapping: &crate::remote::HashMapping,
) -> Option<[u8; N]> {
    seal_git_identity_on(leaf, mapping, &BTreeMap::new())
}

/// [`seal_git_identity`], preferring a commit the server advertised for the
/// seal over the map's reverse entry when the seal has no imported identity.
fn seal_git_identity_on<const N: usize>(
    leaf: &Leaf,
    mapping: &crate::remote::HashMapping,
    server_leaves: &BTreeMap<B3Hash, [u8; N]>,
) -> Option<[u8; N]> {
    if let Some(sha) = crate::remote::imported_id(leaf).and_then(|s| decode_oid(s)) {
        return Some(sha);
    }
    if let Some(sha) = server_leaves.get(&leaf.hash()) {
        return Some(*sha);
    }
    mapping.get_git_id(leaf.hash(), N * 2).and_then(decode_oid)
}

/// Seal hash → a commit the server has for it, read through the SHA1 → BLAKE3
/// direction of the map, which stays right even where the reverse direction
/// has been overwritten by a duplicate.
fn server_leaves<const N: usize>(
    mapping: &crate::remote::HashMapping,
    server_has: &BTreeSet<[u8; N]>,
) -> BTreeMap<B3Hash, [u8; N]> {
    let mut out = BTreeMap::new();
    for sha in server_has {
        if let Some(b3) = mapping.get_blake3(&hex::encode(sha)) {
            out.entry(b3).or_insert(*sha);
        }
    }
    out
}

/// Last line of defence against duplicated history: refuse to mint a commit
/// for a seal that is already a Git commit, either because it was imported
/// or because the server holds a commit for it. Export never chooses to do
/// that; this keeps a future regression from reaching a portal.
fn refuse_reminted_copies<const N: usize>(
    repo: &Repo,
    order: &[u64],
    server_leaves: &BTreeMap<B3Hash, [u8; N]>,
) -> Result<(), ExportError> {
    for idx in order {
        let Some(leaf) = repo
            .get_leaf(*idx)
            .map_err(|e| ExportError::Other(e.to_string()))?
        else {
            continue;
        };
        if let Some(id) = crate::remote::imported_id(&leaf)
            && id.len() != N * 2
        {
            return Err(ExportError::Other(format!(
                "cannot preserve imported Git commit {id} on a portal with a different object format"
            )));
        }
        let existing = crate::remote::imported_id(&leaf)
            .cloned()
            .or_else(|| server_leaves.get(&leaf.hash()).map(hex::encode));
        if let Some(existing) = existing {
            return Err(ExportError::Other(format!(
                "refusing to upload: seal {} is already git commit {existing}, and pushing would \
                 create a second copy of it on the portal",
                leaf.hash().short8()
            )));
        }
    }
    Ok(())
}

fn dedup_parents<const N: usize>(parents: Vec<[u8; N]>) -> Vec<[u8; N]> {
    let mut out: Vec<[u8; N]> = Vec::with_capacity(parents.len());
    for p in parents {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// Rebuild the commit a seal already is. When the bytes hash to `expected`,
/// its objects join the pack and `true` is returned; otherwise nothing is
/// kept, since sending a different commit would duplicate history.
///
/// Import's dotfile policy (see `imported_entry_name` in `git_remote`) is why
/// this can fail for an imported seal: the original tree held files the seal
/// does not.
#[allow(clippy::too_many_arguments)]
fn reproduce_commit<const N: usize>(
    store: &FsStore<'_>,
    leaf: &Leaf,
    expected: [u8; N],
    parents: &[[u8; N]],
    cache: &mut BTreeMap<B3Hash, [u8; N]>,
    objects: &mut BTreeMap<[u8; N], GitObject<N>>,
    remote_objects: &BTreeMap<B3Hash, [u8; N]>,
    identity_mapping: &mut crate::remote::HashMapping,
) -> Result<bool, ExportError> {
    let mut scratch_cache = BTreeMap::new();
    let mut scratch_objects = BTreeMap::new();
    let tree_sha1 = translate_tree_incremental(
        store,
        leaf.tree_root,
        cache,
        &mut scratch_cache,
        &mut scratch_objects,
        remote_objects,
        identity_mapping,
    )?;
    let body = mint_git_commit_body(leaf, &tree_sha1, parents);
    if object_digest::<N>(GitObjectKind::Commit, &body) != expected {
        return Ok(false);
    }
    cache.extend(scratch_cache);
    for (sha, object) in scratch_objects {
        objects.entry(sha).or_insert(object);
    }
    objects.insert(
        expected,
        GitObject {
            sha1: expected,
            kind: GitObjectKind::Commit,
            body,
        },
    );
    Ok(true)
}

// =====================================================================
// Tree translation (Ivaldi → git)
// =====================================================================

/// `known` holds translations whose objects are already in the pack being
/// built; `cache` receives this call's own. They are separate so a trial
/// translation (see [`reproduce_commit`]) can be thrown away whole.
fn translate_tree_incremental<const N: usize>(
    store: &FsStore<'_>,
    tree_hash: B3Hash,
    known: &BTreeMap<B3Hash, [u8; N]>,
    cache: &mut BTreeMap<B3Hash, [u8; N]>,
    objects: &mut BTreeMap<[u8; N], GitObject<N>>,
    remote_objects: &BTreeMap<B3Hash, [u8; N]>,
    identity_mapping: &mut crate::remote::HashMapping,
) -> Result<[u8; N], ExportError> {
    if let Some(s) = known
        .get(&tree_hash)
        .or_else(|| cache.get(&tree_hash))
        // Proven to be on the server: neither its metadata nor any descendant
        // content needs to be read or sent.
        .or_else(|| remote_objects.get(&tree_hash))
        .copied()
    {
        return Ok(s);
    }
    let tree = store
        .load_tree(tree_hash)
        .map_err(|e| ExportError::Other(e.to_string()))?;

    let body = git_tree_body(&tree.entries, |entry| match entry.kind {
        NodeKind::Blob => {
            translate_blob(store, entry.hash, objects, remote_objects, identity_mapping)
        }
        NodeKind::Tree => translate_tree_incremental(
            store,
            entry.hash,
            known,
            cache,
            objects,
            remote_objects,
            identity_mapping,
        ),
    })?;

    let sha1 = object_digest::<N>(GitObjectKind::Tree, &body);
    identity_mapping.insert_identity(&hex::encode(sha1), tree_hash);
    objects.insert(
        sha1,
        GitObject {
            sha1,
            kind: GitObjectKind::Tree,
            body,
        },
    );
    cache.insert(tree_hash, sha1);
    Ok(sha1)
}

/// Canonical Git tree body for `entries`, with each child's Git ID supplied
/// by `child_id`.
fn git_tree_body<const N: usize>(
    entries: &[fsmerkle::Entry],
    mut child_id: impl FnMut(&fsmerkle::Entry) -> Result<[u8; N], ExportError>,
) -> Result<Vec<u8>, ExportError> {
    // Git orders tree entries by name, but compares a directory as though its
    // name carried a trailing '/'. A plain byte sort disagrees whenever a
    // directory name is a prefix of a sibling file's name — e.g. `build` (dir)
    // vs `build.sh` (file): git wants `build.sh` first because '/' (0x2f) is
    // greater than '.' (0x2e). Emitting the wrong order produces a tree the
    // remote's receive fsck rejects with the opaque "unpack index-pack
    // failed". Sort exactly the way git's base_name_compare does.
    let mut entries: Vec<&fsmerkle::Entry> = entries.iter().collect();
    entries.sort_by(|a, b| git_tree_entry_order(a, b));

    let mut body: Vec<u8> = Vec::new();
    for entry in entries {
        // Emit the git mode that matches the stored Ivaldi mode so the
        // round-trip preserves executable bits and symlinks (which are
        // part of the git tree object and therefore its object ID).
        let mode = match (entry.kind, entry.mode) {
            (NodeKind::Tree, _) => "40000",
            (NodeKind::Blob, fsmerkle::MODE_EXEC) => "100755",
            (NodeKind::Blob, fsmerkle::MODE_SYMLINK) => "120000",
            (NodeKind::Blob, _) => "100644",
        };
        body.extend_from_slice(mode.as_bytes());
        body.push(b' ');
        body.extend_from_slice(entry.name.as_bytes());
        body.push(0);
        body.extend_from_slice(&child_id(entry)?);
    }
    Ok(body)
}

#[cfg(test)]
fn translate_tree(
    store: &FsStore<'_>,
    tree_hash: B3Hash,
    cache: &mut BTreeMap<B3Hash, [u8; 20]>,
    objects: &mut BTreeMap<[u8; 20], GitObject>,
) -> Result<[u8; 20], ExportError> {
    let dir = tempfile::tempdir().map_err(|e| ExportError::Other(e.to_string()))?;
    let mut mapping = crate::remote::HashMapping::new(dir.path());
    translate_tree_incremental(
        store,
        tree_hash,
        &BTreeMap::new(),
        cache,
        objects,
        &BTreeMap::new(),
        &mut mapping,
    )
}

fn translate_blob<const N: usize>(
    store: &FsStore<'_>,
    blob_hash: B3Hash,
    objects: &mut BTreeMap<[u8; N], GitObject<N>>,
    remote_objects: &BTreeMap<B3Hash, [u8; N]>,
    identity_mapping: &mut crate::remote::HashMapping,
) -> Result<[u8; N], ExportError> {
    if let Some(sha1) = remote_objects.get(&blob_hash) {
        return Ok(*sha1);
    }
    // `load_blob` returns (BlobNode, raw_content). We want the raw content
    // for the git pack body; the Git object ID is over `blob <len>\0<content>`,
    // which is exactly the Ivaldi blob CAS canonical form.
    let (_, content) = store
        .load_blob(blob_hash)
        .map_err(|e| ExportError::Other(e.to_string()))?;
    let sha1 = object_digest::<N>(GitObjectKind::Blob, &content);
    identity_mapping.insert_identity(&hex::encode(sha1), blob_hash);
    objects.entry(sha1).or_insert(GitObject {
        sha1,
        kind: GitObjectKind::Blob,
        body: content,
    });
    Ok(sha1)
}

// =====================================================================
// Commit body minting
// =====================================================================

fn mint_git_commit_body<const N: usize>(
    leaf: &Leaf,
    tree_sha1: &[u8; N],
    parents: &[[u8; N]],
) -> Vec<u8> {
    use std::fmt::Write;
    let mut s = String::new();
    let _ = writeln!(s, "tree {}", hex::encode(tree_sha1));
    for p in parents {
        let _ = writeln!(s, "parent {}", hex::encode(p));
    }

    let author_tz = leaf
        .meta
        .get("git.author_tz")
        .map(String::as_str)
        .unwrap_or("+0000");
    let author = git_identity(&leaf.author);
    let _ = writeln!(s, "author {} {} {}", author, leaf.time_unix, author_tz);

    let (committer_line, committer_time, committer_tz) = match (
        leaf.meta.get("git.committer"),
        leaf.meta.get("git.committer_time"),
    ) {
        (Some(c), Some(t)) => {
            let time = t.parse::<i64>().unwrap_or(leaf.time_unix);
            let tz = leaf
                .meta
                .get("git.committer_tz")
                .map(String::as_str)
                .unwrap_or("+0000");
            (c.clone(), time, tz.to_string())
        }
        _ => (author, leaf.time_unix, author_tz.to_string()),
    };
    let _ = writeln!(
        s,
        "committer {} {} {}",
        committer_line, committer_time, committer_tz
    );
    s.push('\n');
    s.push_str(&leaf.message);
    // Do NOT auto-append a trailing newline. git's canonical commit bytes
    // preserve the message verbatim — appending here would change the
    // SHA-1 for any commit whose original message didn't end with `\n`.
    s.into_bytes()
}

// =====================================================================
// Helpers
// =====================================================================

/// A seal author as a Git identity line. Git requires "Name <email>" and
/// receivers reject a commit without the angle brackets (fsck
/// `missingEmail`, reported as "index-pack failed"). Older fuse seals were
/// authored as a bare name; give those an empty email rather than refuse to
/// publish them. Authors that already have an email are written unchanged, so
/// the Git identity of every other seal stays the same.
fn git_identity(author: &str) -> String {
    let author = author.trim();
    if author.contains('<') && author.ends_with('>') {
        return author.to_string();
    }
    format!("{author} <>")
}

/// Order two tree entries the way git canonicalizes a tree object: by name,
/// but with a directory compared as though its name ended in '/' (git's
/// `base_name_compare`). Receivers run fsck on push and reject — with the
/// opaque "unpack index-pack failed" — any tree whose entries aren't in this
/// exact order, so a plain `name.cmp(&name)` is not enough.
fn git_tree_entry_order(a: &fsmerkle::Entry, b: &fsmerkle::Entry) -> std::cmp::Ordering {
    let an = a.name.as_bytes();
    let bn = b.name.as_bytes();
    let common = an.len().min(bn.len());
    match an[..common].cmp(&bn[..common]) {
        std::cmp::Ordering::Equal => {}
        ord => return ord,
    }
    // Names share a prefix and one ran out: compare the byte just past it,
    // substituting '/' for the end of a directory's name.
    let next = |name: &[u8], is_dir: bool| -> u8 {
        name.get(common)
            .copied()
            .unwrap_or(if is_dir { b'/' } else { 0 })
    };
    let a_dir = matches!(a.kind, NodeKind::Tree);
    let b_dir = matches!(b.kind, NodeKind::Tree);
    next(an, a_dir).cmp(&next(bn, b_dir))
}

pub(crate) fn decode_oid<const N: usize>(hex: &str) -> Option<[u8; N]> {
    let mut out = [0; N];
    hex::decode_to_slice(hex, &mut out).ok()?;
    Some(out)
}

#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    #[error("git export: {0}")]
    Other(String),
}

// Suppress dead-code warnings for the unused legacy `NO_PARENT` constant
// referenced in some traversal-helper variants we may add later.
#[allow(dead_code)]
const _: u64 = NO_PARENT;

// =====================================================================
// Tests
// =====================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minted_annotated_tag_matches_gits_own_object_id() {
        // Golden value from `git hash-object -t tag` on exactly these bytes
        // (git 2.54). The SHA-1 covers the identity, timestamp AND offset, so
        // this pins the whole minting format — a dropped `-0500` or a stray
        // newline changes the id and the remote sees a different tag.
        let tag = crate::tags::Tag::annotated(
            "v1.0",
            0,
            "Release notes\n",
            "Jane Doe <jane@example.com>",
            1_710_000_000,
            "-0500",
        );
        let target = decode_oid::<20>("1111111111111111111111111111111111111111").unwrap();
        let body = mint_git_tag_body(&tag, &target);
        assert_eq!(
            crate::git_remote::git_object_id(GitObjectKind::Tag, &body),
            "4436bda88c6c3c22d95ab3ffd5ad450729d4fac1"
        );
    }

    #[test]
    fn lightweight_tags_point_straight_at_the_commit_and_mint_nothing() {
        let commit = decode_oid::<20>("2222222222222222222222222222222222222222").unwrap();
        let leaf_to_git = BTreeMap::from([(4u64, commit)]);
        let mut objects = BTreeMap::new();

        let updates = export_tags(
            &[crate::tags::Tag::lightweight("v0.1", 4)],
            &leaf_to_git,
            &mut objects,
        )
        .unwrap();

        assert!(objects.is_empty(), "a lightweight tag has no object");
        assert_eq!(
            updates,
            vec![RefUpdate {
                name: "refs/tags/v0.1".into(),
                new_sha1: commit,
            }]
        );
    }

    #[test]
    fn a_tag_whose_target_was_not_exported_is_an_error_not_a_bad_ref() {
        // Pushing `refs/tags/x` at a commit the server never receives would
        // leave a broken ref, so this must fail loudly rather than guess.
        let err = export_tags::<20>(
            &[crate::tags::Tag::lightweight("x", 7)],
            &BTreeMap::new(),
            &mut BTreeMap::new(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("no git identity"), "{}", err);
    }

    #[test]
    fn minting_a_commit_for_an_already_imported_seal_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        crate::forge::forge(dir.path()).unwrap();
        let mut repo = Repo::open(dir.path()).unwrap();
        let mut leaf = Leaf::new(B3Hash::digest(b"t"), "main", "A <a@x>", 1, "imported");
        leaf.meta.insert("git.sha1".into(), "ab".repeat(20));
        let imported = repo.commit_raw(leaf, "main").unwrap().index;
        let native = Leaf::new(B3Hash::digest(b"u"), "main", "A <a@x>", 2, "native");
        let native = repo.commit_raw(native, "main").unwrap().index;

        let err = refuse_reminted_copies::<20>(&repo, &[imported], &BTreeMap::new()).unwrap_err();
        assert!(err.to_string().contains("second copy"), "{err}");

        // A native seal the server already has a commit for is refused too.
        let hash = repo.get_leaf(native).unwrap().unwrap().hash();
        let on_server = BTreeMap::from([(hash, [0xcd; 20])]);
        assert!(refuse_reminted_copies::<20>(&repo, &[native], &on_server).is_err());
        assert!(refuse_reminted_copies::<20>(&repo, &[native], &BTreeMap::new()).is_ok());
    }

    #[test]
    fn imported_identity_wins_over_a_duplicate_in_the_map() {
        let dir = tempfile::tempdir().unwrap();
        let mut mapping = crate::remote::HashMapping::new(dir.path());
        let mut leaf = Leaf::new(B3Hash::digest(b"t"), "main", "A <a@x>", 1, "imported");
        leaf.meta.insert("git.sha1".into(), "11".repeat(20));
        mapping.insert(&"11".repeat(20), leaf.hash());
        mapping.insert(&"ff".repeat(20), leaf.hash());
        assert_eq!(
            mapping.get_sha1(leaf.hash()),
            Some("ff".repeat(20).as_str())
        );
        assert_eq!(seal_git_identity(&leaf, &mapping), Some([0x11; 20]));
    }

    #[test]
    fn exporting_a_shallow_boundary_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        crate::forge::forge(dir.path()).unwrap();
        let mut repo = Repo::open(dir.path()).unwrap();

        let mut leaf = Leaf::new(B3Hash::digest(b"t"), "main", "A <a@x>", 1, "truncated root");
        leaf.meta.insert("git.shallow".into(), "1".into());
        let landed = repo.commit_raw(leaf, "main").unwrap();

        let mapping = crate::remote::HashMapping::new(&repo.ivaldi_dir);
        let err = export_chain(&repo, landed.index, &mapping, &BTreeSet::new()).unwrap_err();
        assert!(
            err.to_string().contains("shallow download"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn mint_commit_body_includes_tree_parents_author_committer() {
        let mut leaf = Leaf::new(
            B3Hash::digest(b"t"),
            "main",
            "Jane Doe <jane@example.com>",
            1_700_000_000,
            "first commit",
        );
        leaf.meta.insert("git.author_tz".into(), "+0530".into());
        leaf.meta
            .insert("git.committer".into(), "Bob <bob@example.com>".into());
        leaf.meta
            .insert("git.committer_time".into(), "1700000060".into());
        leaf.meta.insert("git.committer_tz".into(), "+0100".into());

        let tree = [0xAB; 20];
        let parent = [0xCD; 20];
        let body = mint_git_commit_body(&leaf, &tree, &[parent]);
        let s = std::str::from_utf8(&body).unwrap();
        assert!(s.starts_with(&format!("tree {}\n", hex::encode([0xAB; 20]))));
        assert!(s.contains(&format!("\nparent {}\n", hex::encode([0xCD; 20]))));
        assert!(s.contains("\nauthor Jane Doe <jane@example.com> 1700000000 +0530\n"));
        assert!(s.contains("\ncommitter Bob <bob@example.com> 1700000060 +0100\n"));
        // git canonical commit bytes preserve the message verbatim — no
        // auto-appended trailing newline.
        assert!(s.ends_with("first commit"));
    }

    #[test]
    fn mint_commit_body_falls_back_to_author_when_meta_missing() {
        let leaf = Leaf::new(
            B3Hash::digest(b"t"),
            "main",
            "Solo <solo@x>",
            1_700_000_000,
            "no committer meta",
        );
        let tree = [0u8; 20];
        let body = mint_git_commit_body(&leaf, &tree, &[]);
        let s = std::str::from_utf8(&body).unwrap();
        assert!(s.contains("\nauthor Solo <solo@x> 1700000000 +0000\n"));
        assert!(s.contains("\ncommitter Solo <solo@x> 1700000000 +0000\n"));
    }

    #[test]
    fn mint_commit_body_gives_a_bare_author_name_an_email_slot() {
        let leaf = Leaf::new(
            B3Hash::digest(b"t"),
            "main",
            "ivaldi-sync",
            1_700_000_000,
            "Fused sync from o/r (branch: main)",
        );
        let body = mint_git_commit_body(&leaf, &[0u8; 20], &[]);
        let s = std::str::from_utf8(&body).unwrap();
        assert!(
            s.contains("\nauthor ivaldi-sync <> 1700000000 +0000\n"),
            "{s}"
        );
        assert!(
            s.contains("\ncommitter ivaldi-sync <> 1700000000 +0000\n"),
            "{s}"
        );
        assert_eq!(git_identity("Solo <solo@x>"), "Solo <solo@x>");
    }

    #[test]
    fn mint_commit_body_no_parents_for_root() {
        let leaf = Leaf::new(
            B3Hash::digest(b"t"),
            "main",
            "Author <a@x>",
            1_700_000_000,
            "root",
        );
        let body = mint_git_commit_body(&leaf, &[0u8; 20], &[]);
        let s = std::str::from_utf8(&body).unwrap();
        assert!(!s.contains("\nparent "));
    }

    #[test]
    fn translate_tree_round_trips_a_single_blob() {
        // Build an Ivaldi tree with one file, translate to git, and check
        // both the body shape and that the tree's git SHA-1 matches what
        // git itself would produce for the same content.
        let dir = tempfile::tempdir().unwrap();
        let cas = FileCas::new(dir.path().join("objects")).unwrap();
        let store = FsStore::new(&cas);
        let (blob_hash, _) = store.put_blob(b"hello").unwrap();
        let tree_hash = store
            .put_tree(vec![fsmerkle::Entry {
                name: "greet.txt".into(),
                mode: fsmerkle::MODE_FILE,
                kind: NodeKind::Blob,
                hash: blob_hash,
            }])
            .unwrap();

        let mut cache = BTreeMap::new();
        let mut objects: BTreeMap<[u8; 20], GitObject> = BTreeMap::new();
        let tree_sha = translate_tree(&store, tree_hash, &mut cache, &mut objects).unwrap();

        // Two objects: the blob and the tree.
        assert_eq!(objects.len(), 2);

        // Git SHA-1 of `blob 5\0hello` is well-known.
        let blob_obj = objects
            .values()
            .find(|o| matches!(o.kind, GitObjectKind::Blob))
            .unwrap();
        assert_eq!(
            hex::encode(blob_obj.sha1),
            "b6fc4c620b67d95f953a5c1c1230aaab5db5a1b0"
        );

        // Tree body shape: `100644 greet.txt\0<sha1>`.
        let tree_obj = objects.get(&tree_sha).unwrap();
        let tree_body = &tree_obj.body;
        assert!(tree_body.starts_with(b"100644 greet.txt\0"));
        // 20-byte SHA-1 immediately after the NUL.
        let nul = tree_body.iter().position(|&b| b == 0).unwrap();
        assert_eq!(tree_body[nul + 1..nul + 21], blob_obj.sha1);
    }

    #[test]
    fn translate_tree_preserves_exec_and_symlink_modes() {
        // Executable bit and symlinks are part of the git tree object (and thus
        // its object ID). Export must emit 100755 / 120000, not collapse to 100644.
        let dir = tempfile::tempdir().unwrap();
        let cas = FileCas::new(dir.path().join("objects")).unwrap();
        let store = FsStore::new(&cas);

        let (regular, _) = store.put_blob(b"plain").unwrap();
        let (script, _) = store.put_blob(b"#!/bin/sh\n").unwrap();
        // A symlink blob's content is the link target path.
        let (link, _) = store.put_blob(b"regular.txt").unwrap();

        let tree_hash = store
            .put_tree(vec![
                fsmerkle::Entry {
                    name: "link".into(),
                    mode: fsmerkle::MODE_SYMLINK,
                    kind: NodeKind::Blob,
                    hash: link,
                },
                fsmerkle::Entry {
                    name: "regular.txt".into(),
                    mode: fsmerkle::MODE_FILE,
                    kind: NodeKind::Blob,
                    hash: regular,
                },
                fsmerkle::Entry {
                    name: "run.sh".into(),
                    mode: fsmerkle::MODE_EXEC,
                    kind: NodeKind::Blob,
                    hash: script,
                },
            ])
            .unwrap();

        let mut cache = BTreeMap::new();
        let mut objects: BTreeMap<[u8; 20], GitObject> = BTreeMap::new();
        let tree_sha = translate_tree(&store, tree_hash, &mut cache, &mut objects).unwrap();
        let body = &objects.get(&tree_sha).unwrap().body;

        let contains = |needle: &[u8]| body.windows(needle.len()).any(|w| w == needle);
        assert!(contains(b"100755 run.sh\0"), "executable mode preserved");
        assert!(contains(b"120000 link\0"), "symlink mode preserved");
        assert!(contains(b"100644 regular.txt\0"), "regular mode preserved");
    }

    #[test]
    fn translate_tree_orders_dir_like_git_against_prefix_file() {
        // `build` (dir) next to `build.sh` (file) is the canonical trap: a
        // plain name sort emits `build` first, but git — and GitHub's receive
        // fsck — want `build.sh` first because a directory sorts as `build/`
        // and '/' (0x2f) > '.' (0x2e). Getting this wrong is exactly what makes
        // a push die with "unpack index-pack failed".
        let dir = tempfile::tempdir().unwrap();
        let cas = FileCas::new(dir.path().join("objects")).unwrap();
        let store = FsStore::new(&cas);

        let (script, _) = store.put_blob(b"#!/bin/sh\n").unwrap();
        let (inner, _) = store.put_blob(b"x").unwrap();
        let build_dir = store
            .put_tree(vec![fsmerkle::Entry {
                name: "main.rs".into(),
                mode: fsmerkle::MODE_FILE,
                kind: NodeKind::Blob,
                hash: inner,
            }])
            .unwrap();

        let tree_hash = store
            .put_tree(vec![
                fsmerkle::Entry {
                    name: "build".into(),
                    mode: fsmerkle::MODE_DIR,
                    kind: NodeKind::Tree,
                    hash: build_dir,
                },
                fsmerkle::Entry {
                    name: "build.sh".into(),
                    mode: fsmerkle::MODE_EXEC,
                    kind: NodeKind::Blob,
                    hash: script,
                },
            ])
            .unwrap();

        let mut cache = BTreeMap::new();
        let mut objects: BTreeMap<[u8; 20], GitObject> = BTreeMap::new();
        let tree_sha = translate_tree(&store, tree_hash, &mut cache, &mut objects).unwrap();
        let body = &objects.get(&tree_sha).unwrap().body;

        let pos = |needle: &[u8]| {
            body.windows(needle.len())
                .position(|w| w == needle)
                .unwrap_or_else(|| panic!("entry not found in tree body"))
        };
        assert!(
            pos(b"100755 build.sh\0") < pos(b"40000 build\0"),
            "git orders the prefix file before the directory"
        );
    }

    #[test]
    fn deleted_file_is_absent_from_exported_tree() {
        // A seal that removes a file produces a `tree_root` without that file
        // (see `Workspace::build_seal_tree`). Export must faithfully emit a git
        // tree that also omits it — that's how a deletion reaches the remote on
        // push. Here we model the before/after trees directly and check the
        // exported git tree drops the deleted entry (and changes SHA-1).
        let dir = tempfile::tempdir().unwrap();
        let cas = FileCas::new(dir.path().join("objects")).unwrap();
        let store = FsStore::new(&cas);

        let (a, _) = store.put_blob(b"a").unwrap();
        let (b, _) = store.put_blob(b"b").unwrap();
        let entry = |name: &str, hash| fsmerkle::Entry {
            name: name.into(),
            mode: fsmerkle::MODE_FILE,
            kind: NodeKind::Blob,
            hash,
        };

        let before = store
            .put_tree(vec![entry("a.txt", a), entry("b.txt", b)])
            .unwrap();
        let after = store.put_tree(vec![entry("a.txt", a)]).unwrap(); // b.txt deleted

        let mut cache = BTreeMap::new();
        let mut objects: BTreeMap<[u8; 20], GitObject> = BTreeMap::new();
        let before_sha = translate_tree(&store, before, &mut cache, &mut objects).unwrap();
        let after_sha = translate_tree(&store, after, &mut cache, &mut objects).unwrap();

        assert_ne!(before_sha, after_sha, "deletion must change the tree ID");
        let after_body = &objects.get(&after_sha).unwrap().body;
        let contains = |needle: &[u8]| after_body.windows(needle.len()).any(|w| w == needle);
        assert!(contains(b"100644 a.txt\0"), "kept file present");
        assert!(
            !contains(b"b.txt\0"),
            "deleted file absent from exported tree"
        );
    }
}
