//! Sync-landing correctness: importing a fetched git pack into an Ivaldi
//! repo must translate remote parent SHAs into local leaf indices, be
//! idempotent on retry, leave the old head authoritative when a landing
//! fails, and pass `verify --full` after every successful landing.
//!
//! All tests build a `FetchResult` in-process (no network, no sockets).

use std::collections::HashMap;
use std::path::Path;

use ivaldi::git_remote::{
    FetchResult, GitObject, GitObjectKind, git_object_id, import_fetch_result,
};
use ivaldi::leaf::NO_PARENT;
use ivaldi::repo::Repo;

/// Tiny hex decoder (the `hex` crate is not a dev-dependency).
fn hex_decode(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn add_blob(objects: &mut HashMap<String, GitObject>, data: &[u8]) -> String {
    let sha = git_object_id(GitObjectKind::Blob, data);
    objects.insert(
        sha.clone(),
        GitObject {
            kind: GitObjectKind::Blob,
            data: data.to_vec(),
        },
    );
    sha
}

fn add_tree(objects: &mut HashMap<String, GitObject>, entries: &[(&str, &str)]) -> String {
    let mut data = Vec::new();
    for (name, blob_sha) in entries {
        data.extend_from_slice(format!("100644 {}\0", name).as_bytes());
        data.extend_from_slice(&hex_decode(blob_sha));
    }
    let sha = git_object_id(GitObjectKind::Tree, &data);
    objects.insert(
        sha.clone(),
        GitObject {
            kind: GitObjectKind::Tree,
            data,
        },
    );
    sha
}

fn add_commit(
    objects: &mut HashMap<String, GitObject>,
    tree_sha: &str,
    parents: &[&str],
    msg: &str,
) -> String {
    let mut c = format!("tree {}\n", tree_sha);
    for p in parents {
        c.push_str(&format!("parent {}\n", p));
    }
    c.push_str("author Tester <t@x> 1710000000 +0000\n");
    c.push_str("committer Tester <t@x> 1710000000 +0000\n\n");
    c.push_str(msg);
    c.push('\n');
    let data = c.into_bytes();
    let sha = git_object_id(GitObjectKind::Commit, &data);
    objects.insert(
        sha.clone(),
        GitObject {
            kind: GitObjectKind::Commit,
            data,
        },
    );
    sha
}

fn fetch_result(branch: &str, head: &str, objects: HashMap<String, GitObject>) -> FetchResult {
    FetchResult {
        branch: branch.to_string(),
        head_sha: head.to_string(),
        refs: Vec::new(),
        objects,
        pack: None,
        shallow: Default::default(),
    }
}

/// Two-commit chain used by several tests: returns (objects, root_sha, tip_sha).
fn two_commit_chain() -> (HashMap<String, GitObject>, String, String) {
    let mut objects = HashMap::new();
    let b1 = add_blob(&mut objects, b"first body");
    let t1 = add_tree(&mut objects, &[("a.txt", &b1)]);
    let c1 = add_commit(&mut objects, &t1, &[], "root");
    let b2 = add_blob(&mut objects, b"second body");
    let t2 = add_tree(&mut objects, &[("a.txt", &b1), ("b.txt", &b2)]);
    let c2 = add_commit(&mut objects, &t2, &[c1.as_str()], "tip");
    (objects, c1, c2)
}

fn verify_full_ok(dir: &Path) {
    let report = ivaldi::verify::verify(dir, true);
    assert!(report.ok, "verify --full failed: {:?}", report.checks);
}

/// Seal one local commit (used to pre-populate unrelated history).
fn seal_local(dir: &Path, name: &str, body: &[u8]) {
    let mut repo = Repo::open(dir).unwrap();
    let cas = ivaldi::cas::FileCas::new(dir.join(".ivaldi/objects")).unwrap();
    let store = ivaldi::fsmerkle::FsStore::new(&cas);
    let (blob, _) = store.put_blob(body).unwrap();
    use ivaldi::fsmerkle::{Entry, MODE_FILE, NodeKind};
    let tree = store
        .put_tree(vec![Entry {
            name: name.into(),
            mode: MODE_FILE,
            kind: NodeKind::Blob,
            hash: blob,
        }])
        .unwrap();
    repo.commit(tree, "local <l@x>", &format!("local {}", name))
        .unwrap();
}

fn add_tag_object(
    objects: &mut HashMap<String, GitObject>,
    target: &str,
    name: &str,
    message: &str,
) -> String {
    let mut body = format!("object {}\ntype commit\ntag {}\n", target, name);
    body.push_str("tagger Tagger <t@x> 1710000500 +0000\n\n");
    body.push_str(message);
    let data = body.into_bytes();
    let sha = git_object_id(GitObjectKind::Tag, &data);
    objects.insert(
        sha.clone(),
        GitObject {
            kind: GitObjectKind::Tag,
            data,
        },
    );
    sha
}

fn tag_ref(name: &str, id: &str) -> ivaldi::git_remote::AdvertisedRef {
    ivaldi::git_remote::AdvertisedRef {
        id: id.to_string(),
        name: format!("refs/tags/{}", name),
    }
}

/// Lightweight and annotated tags both resolve, and a tag pointing off the
/// cloned branch pulls its own commit in as a seal rather than being dropped.
#[test]
fn tags_import_with_annotations_and_off_branch_targets() {
    let dir = tempfile::tempdir().unwrap();
    ivaldi::forge::forge(dir.path()).unwrap();

    let (mut objects, c1, c2) = two_commit_chain();
    // A commit on no branch at all, reachable only through its tag — the case
    // that silently produced zero tags before tag targets became walk roots.
    let side_blob = add_blob(&mut objects, b"side body");
    let side_tree = add_tree(&mut objects, &[("side.txt", &side_blob)]);
    let side = add_commit(&mut objects, &side_tree, &[c1.as_str()], "side");
    let annotated = add_tag_object(&mut objects, &side, "v2.0", "Release two\n");

    let mut fetch = fetch_result("main", &c2, objects);
    fetch.refs = vec![
        tag_ref("v1.0", &c1),        // lightweight, on-branch
        tag_ref("v2.0", &annotated), // annotated, off-branch
    ];

    {
        let mut repo = Repo::open(dir.path()).unwrap();
        let result = import_fetch_result(&mut repo, &fetch).unwrap();
        assert_eq!(result.tags_imported, 2);
        // The off-branch commit had to be imported for its tag to resolve.
        assert_eq!(result.commits_imported, 3);

        let v1 = repo.get_tag("v1.0").unwrap().unwrap();
        assert_eq!(v1.kind, ivaldi::tags::TagKind::Lightweight);
        assert!(v1.message.is_none());
        assert_eq!(
            repo.get_leaf(v1.target_index).unwrap().unwrap().message,
            "root\n"
        );

        let v2 = repo.get_tag("v2.0").unwrap().unwrap();
        assert_eq!(v2.kind, ivaldi::tags::TagKind::Annotated);
        assert_eq!(v2.message.as_deref(), Some("Release two\n"));
        assert_eq!(v2.tagger.as_deref(), Some("Tagger <t@x>"));
        assert_eq!(v2.timestamp, Some(1710000500));
        assert_eq!(
            repo.get_leaf(v2.target_index).unwrap().unwrap().message,
            "side\n"
        );

        // The tagged side commit must not have hijacked the branch head.
        let head = repo.get_timeline_head("main").unwrap().unwrap();
        assert_eq!(repo.get_leaf(head).unwrap().unwrap().message, "tip\n");

        // Every tag has its ref marker.
        for name in ["v1.0", "v2.0"] {
            assert!(dir.path().join(".ivaldi/refs/tags").join(name).exists());
        }
    }
    verify_full_ok(dir.path());
}

/// Re-importing the same advertisement must not duplicate or disturb tags.
#[test]
fn tag_import_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    ivaldi::forge::forge(dir.path()).unwrap();

    let (objects, c1, c2) = two_commit_chain();
    let mut fetch = fetch_result("main", &c2, objects);
    fetch.refs = vec![tag_ref("v1.0", &c1)];

    let mut repo = Repo::open(dir.path()).unwrap();
    assert_eq!(
        import_fetch_result(&mut repo, &fetch)
            .unwrap()
            .tags_imported,
        1
    );
    // Second pass: already recorded at the same seal, so nothing to write.
    assert_eq!(
        import_fetch_result(&mut repo, &fetch)
            .unwrap()
            .tags_imported,
        0
    );
    assert_eq!(repo.list_tags().unwrap().len(), 1);
    drop(repo);
    verify_full_ok(dir.path());
}

/// A tag whose target was never fetched is skipped, not an error — that is
/// the normal shape of a clone without `--include-tags`.
#[test]
fn tag_pointing_at_an_unfetched_object_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    ivaldi::forge::forge(dir.path()).unwrap();

    let (objects, _c1, c2) = two_commit_chain();
    let mut fetch = fetch_result("main", &c2, objects);
    fetch.refs = vec![tag_ref("v9.9", "0123456789012345678901234567890123456789")];

    let mut repo = Repo::open(dir.path()).unwrap();
    let result = import_fetch_result(&mut repo, &fetch).unwrap();
    assert_eq!(result.tags_imported, 0);
    assert!(repo.list_tags().unwrap().is_empty());
    drop(repo);
    verify_full_ok(dir.path());
}

/// A `--depth`-limited fetch: the server sends only the tip and declares it a
/// shallow boundary, so the tip lands as a root with its truncation recorded.
#[test]
fn shallow_import_lands_the_boundary_as_a_marked_root() {
    let dir = tempfile::tempdir().unwrap();
    ivaldi::forge::forge(dir.path()).unwrap();

    let (mut objects, c1, c2) = two_commit_chain();
    // The root's commit object is absent from a depth-1 pack (its blob and
    // tree survive because the tip's tree still references them).
    objects.remove(&c1);
    let mut fetch = fetch_result("main", &c2, objects);
    fetch.shallow.insert(c2.clone());

    {
        let mut repo = Repo::open(dir.path()).unwrap();
        let result = import_fetch_result(&mut repo, &fetch).unwrap();
        assert_eq!(result.commits_imported, 1);

        let head = repo.get_timeline_head("main").unwrap().unwrap();
        assert_eq!(head, 0);
        let tip = repo.get_leaf(0).unwrap().unwrap();
        assert_eq!(tip.message, "tip\n");
        assert_eq!(tip.prev_idx, NO_PARENT, "boundary must land as a root");
        assert_eq!(
            tip.meta.get("git.shallow").map(String::as_str),
            Some("1"),
            "a truncated root must be distinguishable from a real one"
        );
    }
    verify_full_ok(dir.path());
}

/// The same missing parent WITHOUT a shallow declaration is a broken pack,
/// and must still be refused rather than silently severing ancestry.
#[test]
fn missing_parent_without_shallow_declaration_is_still_refused() {
    let dir = tempfile::tempdir().unwrap();
    ivaldi::forge::forge(dir.path()).unwrap();

    let (mut objects, c1, c2) = two_commit_chain();
    objects.remove(&c1);
    let fetch = fetch_result("main", &c2, objects);

    let mut repo = Repo::open(dir.path()).unwrap();
    let err = import_fetch_result(&mut repo, &fetch).unwrap_err();
    assert!(
        err.to_string().contains("missing commit object"),
        "unexpected error: {}",
        err
    );
}

#[test]
fn import_into_empty_repo_builds_correct_chain() {
    let dir = tempfile::tempdir().unwrap();
    ivaldi::forge::forge(dir.path()).unwrap();

    let (objects, _c1, c2) = two_commit_chain();
    let fetch = fetch_result("main", &c2, objects);

    {
        let mut repo = Repo::open(dir.path()).unwrap();
        let result = import_fetch_result(&mut repo, &fetch).unwrap();
        assert_eq!(result.commits_imported, 2);
        assert_eq!(result.commits_skipped, 0);

        let head = repo.get_timeline_head("main").unwrap().unwrap();
        assert_eq!(head, 1);
        let tip = repo.get_leaf(1).unwrap().unwrap();
        assert_eq!(tip.prev_idx, 0);
        assert_eq!(tip.message, "tip\n");
        let root = repo.get_leaf(0).unwrap().unwrap();
        assert_eq!(root.prev_idx, NO_PARENT);
    }
    verify_full_ok(dir.path());
}

#[test]
fn import_into_repo_with_unrelated_history_remaps_parent_indices() {
    let dir = tempfile::tempdir().unwrap();
    ivaldi::forge::forge(dir.path()).unwrap();
    // Local seals occupy indices 0-1 — the imported chain must NOT reference
    // them even though the remote chain "starts at 0" in its own terms.
    seal_local(dir.path(), "local1.txt", b"l1");
    seal_local(dir.path(), "local2.txt", b"l2");

    let (objects, _c1, c2) = two_commit_chain();
    let fetch = fetch_result("feature", &c2, objects);

    {
        let mut repo = Repo::open(dir.path()).unwrap();
        let result = import_fetch_result(&mut repo, &fetch).unwrap();
        assert_eq!(result.commits_imported, 2);

        // Imported leaves land at shifted indices 2-3 with parents remapped.
        let head = repo.get_timeline_head("feature").unwrap().unwrap();
        assert_eq!(head, 3);
        let tip = repo.get_leaf(3).unwrap().unwrap();
        assert_eq!(tip.prev_idx, 2);
        let root = repo.get_leaf(2).unwrap().unwrap();
        assert_eq!(root.prev_idx, NO_PARENT);

        // Local history untouched.
        assert_eq!(repo.get_timeline_head("main").unwrap(), Some(1));
    }
    verify_full_ok(dir.path());
}

#[test]
fn import_preserves_merge_parents() {
    let dir = tempfile::tempdir().unwrap();
    ivaldi::forge::forge(dir.path()).unwrap();

    let mut objects = HashMap::new();
    let b = add_blob(&mut objects, b"base");
    let t = add_tree(&mut objects, &[("f.txt", &b)]);
    let a = add_commit(&mut objects, &t, &[], "a");
    let b1 = add_commit(&mut objects, &t, &[a.as_str()], "b");
    let c1 = add_commit(&mut objects, &t, &[a.as_str()], "c");
    let m = add_commit(&mut objects, &t, &[b1.as_str(), c1.as_str()], "merge");
    let fetch = fetch_result("main", &m, objects);

    {
        let mut repo = Repo::open(dir.path()).unwrap();
        import_fetch_result(&mut repo, &fetch).unwrap();

        let head = repo.get_timeline_head("main").unwrap().unwrap();
        let merge_leaf = repo.get_leaf(head).unwrap().unwrap();
        assert_eq!(merge_leaf.message, "merge\n");
        assert!(merge_leaf.is_merge());
        assert_eq!(merge_leaf.merge_idxs.len(), 1);

        // prev and merge parent must be the leaves for "b" and "c".
        let prev = repo.get_leaf(merge_leaf.prev_idx).unwrap().unwrap();
        let merge_parent = repo.get_leaf(merge_leaf.merge_idxs[0]).unwrap().unwrap();
        let mut msgs = vec![prev.message, merge_parent.message];
        msgs.sort();
        assert_eq!(msgs, vec!["b\n".to_string(), "c\n".to_string()]);
        // Both branch commits point back at "a" (the first imported leaf).
        assert_eq!(prev.prev_idx, 0);
        assert_eq!(merge_parent.prev_idx, 0);
        assert_eq!(repo.get_leaf(0).unwrap().unwrap().message, "a\n");
    }
    verify_full_ok(dir.path());
}

#[test]
fn import_retry_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    ivaldi::forge::forge(dir.path()).unwrap();

    let (objects, _c1, c2) = two_commit_chain();
    let fetch = fetch_result("main", &c2, objects);

    {
        let mut repo = Repo::open(dir.path()).unwrap();
        let first = import_fetch_result(&mut repo, &fetch).unwrap();
        assert_eq!(first.commits_imported, 2);
        assert_eq!(repo.commit_count(), 2);

        let second = import_fetch_result(&mut repo, &fetch).unwrap();
        assert_eq!(
            second.commits_imported, 0,
            "retry must not duplicate history"
        );
        assert_eq!(second.commits_skipped, 2);
        assert_eq!(repo.commit_count(), 2);
        assert_eq!(repo.get_timeline_head("main").unwrap(), Some(1));
    }
    verify_full_ok(dir.path());
}

#[test]
fn failed_landing_leaves_existing_state_authoritative_and_retry_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    ivaldi::forge::forge(dir.path()).unwrap();
    seal_local(dir.path(), "local.txt", b"pre-existing");

    // A truncated fetch: the tip's parent commit object is missing.
    let (full_objects, c1, c2) = two_commit_chain();
    let mut truncated = full_objects.clone();
    truncated.remove(&c1);
    let bad_fetch = fetch_result("feature", &c2, truncated);

    {
        let mut repo = Repo::open(dir.path()).unwrap();
        let before = repo.commit_count();
        let err = import_fetch_result(&mut repo, &bad_fetch)
            .expect_err("truncated fetch must fail loudly");
        assert!(err.to_string().contains("missing commit object"), "{}", err);

        // Old state authoritative: nothing landed, no half-made timeline head.
        assert_eq!(repo.commit_count(), before);
        assert!(repo.get_timeline_head("feature").unwrap().is_none());
        assert_eq!(repo.get_timeline_head("main").unwrap(), Some(0));

        // Retry with the complete fetch succeeds and lands exactly once.
        let good_fetch = fetch_result("feature", &c2, full_objects);
        let result = import_fetch_result(&mut repo, &good_fetch).unwrap();
        assert_eq!(result.commits_imported, 2);
        assert_eq!(repo.commit_count(), before + 2);
    }
    verify_full_ok(dir.path());
}

#[test]
fn identical_content_imported_at_different_indices_stays_distinct() {
    // Import the same remote chain into two repos with different amounts of
    // pre-existing history: both must produce self-consistent chains at
    // their own (different) indices.
    let (objects, _c1, c2) = two_commit_chain();

    let plain = tempfile::tempdir().unwrap();
    ivaldi::forge::forge(plain.path()).unwrap();
    {
        let mut repo = Repo::open(plain.path()).unwrap();
        import_fetch_result(&mut repo, &fetch_result("main", &c2, objects.clone())).unwrap();
        assert_eq!(repo.get_timeline_head("main").unwrap(), Some(1));
    }
    verify_full_ok(plain.path());

    let shifted = tempfile::tempdir().unwrap();
    ivaldi::forge::forge(shifted.path()).unwrap();
    seal_local(shifted.path(), "x.txt", b"occupies index 0");
    {
        let mut repo = Repo::open(shifted.path()).unwrap();
        import_fetch_result(&mut repo, &fetch_result("feature", &c2, objects)).unwrap();
        let head = repo.get_timeline_head("feature").unwrap().unwrap();
        assert_eq!(head, 2);
        assert_eq!(repo.get_leaf(2).unwrap().unwrap().prev_idx, 1);
        assert_eq!(repo.get_leaf(1).unwrap().unwrap().prev_idx, NO_PARENT);
    }
    verify_full_ok(shifted.path());
}

/// Names in the root tree of the seal imported for `git_sha`.
fn imported_root_names(repo: &Repo, dir: &Path, git_sha: &str) -> Vec<String> {
    let idx = (0..repo.commit_count())
        .find(|&i| {
            repo.get_leaf(i)
                .unwrap()
                .unwrap()
                .meta
                .get("git.sha1")
                .map(String::as_str)
                == Some(git_sha)
        })
        .expect("commit imported");
    let leaf = repo.get_leaf(idx).unwrap().unwrap();
    let cas = ivaldi::cas::FileCas::new(dir.join(".ivaldi/objects")).unwrap();
    let store = ivaldi::fsmerkle::FsStore::new(&cas);
    let mut names: Vec<String> = store
        .load_tree(leaf.tree_root)
        .unwrap()
        .entries
        .into_iter()
        .map(|e| e.name)
        .collect();
    names.sort();
    names
}

fn dotfile_commit() -> (HashMap<String, GitObject>, String) {
    let mut objects = HashMap::new();
    let attrs = add_blob(&mut objects, b"*.bin binary\n");
    let ignore = add_blob(&mut objects, b"target/\n");
    let body = add_blob(&mut objects, b"body");
    let tree = add_tree(
        &mut objects,
        &[
            (".gitattributes", &attrs),
            (".gitignore", &ignore),
            ("a.txt", &body),
        ],
    );
    let commit = add_commit(&mut objects, &tree, &[], "dotfiles");
    (objects, commit)
}

/// Format 4: every entry keeps its own name, so a seal minted on top of the
/// import (and uploaded) still carries the team's dotfiles.
#[test]
fn format_4_import_keeps_dotfiles_verbatim() {
    let dir = tempfile::tempdir().unwrap();
    ivaldi::forge::forge(dir.path()).unwrap();
    let (objects, commit) = dotfile_commit();
    let mut repo = Repo::open(dir.path()).unwrap();
    import_fetch_result(&mut repo, &fetch_result("main", &commit, objects)).unwrap();
    assert_eq!(
        imported_root_names(&repo, dir.path(), &commit),
        [".gitattributes", ".gitignore", "a.txt"]
    );
    drop(repo);
    verify_full_ok(dir.path());
}

/// Format 3 keeps the legacy policy, so every seal one repository imports
/// follows the same rule.
#[test]
fn format_3_import_keeps_legacy_dotfile_policy() {
    let dir = tempfile::tempdir().unwrap();
    ivaldi::forge::forge(dir.path()).unwrap();
    std::fs::write(
        dir.path().join(".ivaldi/FORMAT"),
        "format = 3\nmin_ivaldi = 0.1.2\nfeatures =\n",
    )
    .unwrap();
    let (objects, commit) = dotfile_commit();
    let mut repo = Repo::open(dir.path()).unwrap();
    import_fetch_result(&mut repo, &fetch_result("main", &commit, objects)).unwrap();
    assert_eq!(
        imported_root_names(&repo, dir.path(), &commit),
        [".ivaldiignore", "a.txt"]
    );
}

/// Repository metadata in a Git tree is never imported, under either policy.
#[test]
fn import_never_brings_in_repository_metadata() {
    let dir = tempfile::tempdir().unwrap();
    ivaldi::forge::forge(dir.path()).unwrap();
    let mut objects = HashMap::new();
    let evil = add_blob(&mut objects, b"ref: refs/heads/evil\n");
    let body = add_blob(&mut objects, b"body");
    let meta = add_tree(&mut objects, &[("HEAD", &evil)]);
    let mut data = Vec::new();
    for (mode, name, sha) in [
        ("40000", ".ivaldi", &meta),
        ("40000", ".Git", &meta),
        ("100644", "a.txt", &body),
    ] {
        data.extend_from_slice(format!("{mode} {name}\0").as_bytes());
        data.extend_from_slice(&hex_decode(sha));
    }
    let root = git_object_id(GitObjectKind::Tree, &data);
    objects.insert(
        root.clone(),
        GitObject {
            kind: GitObjectKind::Tree,
            data,
        },
    );
    let commit = add_commit(&mut objects, &root, &[], "hostile");
    let mut repo = Repo::open(dir.path()).unwrap();
    import_fetch_result(&mut repo, &fetch_result("main", &commit, objects)).unwrap();
    assert_eq!(imported_root_names(&repo, dir.path(), &commit), ["a.txt"]);
}

fn add_tree_entries(
    objects: &mut HashMap<String, GitObject>,
    entries: &[(&str, &str, &str)],
) -> String {
    let mut data = Vec::new();
    for (mode, name, sha) in entries {
        data.extend_from_slice(format!("{mode} {name}\0").as_bytes());
        data.extend_from_slice(&hex_decode(sha));
    }
    let sha = git_object_id(GitObjectKind::Tree, &data);
    objects.insert(
        sha.clone(),
        GitObject {
            kind: GitObjectKind::Tree,
            data,
        },
    );
    sha
}

/// After `migrate` from format 3 to 4, a negotiated fetch that leaves out an
/// unchanged subtree must not reuse its legacy (dotfile-dropping)
/// translation: the import asks for the full history instead, and the
/// subtree comes back with its dotfiles.
#[test]
fn migrated_repo_reimports_legacy_subtrees_instead_of_reusing_them() {
    let dir = tempfile::tempdir().unwrap();
    ivaldi::forge::forge(dir.path()).unwrap();
    std::fs::write(
        dir.path().join(".ivaldi/FORMAT"),
        "format = 3\nmin_ivaldi = 0.1.2\nfeatures =\n",
    )
    .unwrap();

    let mut objects = HashMap::new();
    let editorconfig = add_blob(&mut objects, b"root = true\n");
    let lib = add_blob(&mut objects, b"lib");
    let sub = add_tree_entries(
        &mut objects,
        &[
            ("100644", ".editorconfig", &editorconfig),
            ("100644", "lib.rs", &lib),
        ],
    );
    let readme1 = add_blob(&mut objects, b"v1");
    let root1 = add_tree_entries(
        &mut objects,
        &[("100644", "README", &readme1), ("40000", "sub", &sub)],
    );
    let c1 = add_commit(&mut objects, &root1, &[], "c1");
    {
        let mut repo = Repo::open(dir.path()).unwrap();
        import_fetch_result(&mut repo, &fetch_result("main", &c1, objects.clone())).unwrap();
    }

    ivaldi::migration::migrate_to_current(dir.path()).unwrap();
    let legacy = std::fs::read_to_string(dir.path().join(".ivaldi/legacy-import-trees")).unwrap();
    assert!(legacy.contains(&sub), "{legacy}");

    // c2 changes only README; a negotiated fetch omits `sub` and c1.
    let readme2 = add_blob(&mut objects, b"v2");
    let root2 = add_tree_entries(
        &mut objects,
        &[("100644", "README", &readme2), ("40000", "sub", &sub)],
    );
    let c2 = add_commit(&mut objects, &root2, &[c1.as_str()], "c2");
    let negotiated: HashMap<String, GitObject> = [&c2, &root2, &readme2]
        .into_iter()
        .map(|sha| (sha.clone(), objects[sha].clone()))
        .collect();
    let mut repo = Repo::open(dir.path()).unwrap();
    let err = import_fetch_result(&mut repo, &fetch_result("main", &c2, negotiated)).unwrap_err();
    assert!(
        matches!(err, ivaldi::git_remote::GitRemoteError::MissingObject { ref sha, .. } if *sha == sub),
        "{err}"
    );

    // The full retry translates `sub` under the verbatim policy.
    import_fetch_result(&mut repo, &fetch_result("main", &c2, objects)).unwrap();
    let idx = (0..repo.commit_count())
        .find(|&i| repo.get_leaf(i).unwrap().unwrap().meta.get("git.sha1") == Some(&c2))
        .unwrap();
    let tree = repo.get_leaf(idx).unwrap().unwrap().tree_root;
    let cas = ivaldi::cas::FileCas::new(dir.path().join(".ivaldi/objects")).unwrap();
    let files = ivaldi::fsmerkle::FsStore::new(&cas)
        .tree_blobs(Some(tree))
        .unwrap();
    assert!(
        files.contains_key("sub/.editorconfig"),
        "{:?}",
        files.keys()
    );
    assert!(
        !dir.path().join(".ivaldi/legacy-import-trees").exists()
            || !std::fs::read_to_string(dir.path().join(".ivaldi/legacy-import-trees"))
                .unwrap()
                .contains(&sub)
    );
}
