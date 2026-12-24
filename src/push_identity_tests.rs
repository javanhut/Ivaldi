//! Upload must never re-mint history the Git side already has.
//!
//! These tests drive the real push planner against a local bare repository
//! through `git receive-pack --stateless-rpc`, the same protocol a Git host
//! speaks, so the server's own connectivity and fsck checks judge the pack.
//!
//! The fixture history carries `.gitignore`, `.gitattributes` and nested
//! dotfiles. Import's dotfile policy rewrites those trees, so any seal that
//! export re-translates instead of reusing comes back as a different commit —
//! exactly the duplicated history these tests guard against.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::git_remote::{
    FetchResult, GitObject, GitObjectKind, PushReport, import_fetch_result, parse_discovery,
    parse_report_status, prepare_push,
};
use crate::remote::HashMapping;
use crate::repo::Repo;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .env("GIT_AUTHOR_DATE", "1710000000 +0000")
        .env("GIT_COMMITTER_DATE", "1710000000 +0000")
        .output()
        .expect("git is installed");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn have_git() -> bool {
    Command::new("git").arg("--version").output().is_ok()
}

fn write(dir: &Path, rel: &str, body: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

fn commit_all(dir: &Path, msg: &str) -> String {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", msg]);
    git(dir, &["rev-parse", "HEAD"])
}

/// A Git project whose history has dotfiles from the second commit on, plus a
/// bare clone acting as the portal. Returns `(work, bare, [c1, c2, c3])`.
fn git_fixture(root: &Path) -> (std::path::PathBuf, std::path::PathBuf, [String; 3]) {
    git_fixture_with(root, true)
}

fn git_fixture_with(
    root: &Path,
    dotfiles: bool,
) -> (std::path::PathBuf, std::path::PathBuf, [String; 3]) {
    let work = root.join("work");
    let bare = root.join("remote.git");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);

    write(&work, "README.md", "hello\n");
    let c1 = commit_all(&work, "Initial Commit");

    if dotfiles {
        write(&work, ".gitignore", "target/\n");
        write(&work, ".gitattributes", "*.bin binary\n");
        write(&work, ".dockerignore", "target\n");
        write(&work, "root/.zshrc", "export X=1\n");
    }
    write(&work, "src/lib.rs", "fn a() {}\n");
    let c2 = commit_all(&work, "Adding git lfs and things for deployment");

    write(&work, "src/lib.rs", "fn a() {}\nfn b() {}\n");
    let c3 = commit_all(&work, "add b");

    git(
        root,
        &[
            "clone",
            "-q",
            "--bare",
            work.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    git(&bare, &["config", "receive.fsckObjects", "true"]);
    (work, bare, [c1, c2, c3])
}

/// Every object of the work repository, in the shape a fetch hands import.
fn fetch_all(work: &Path, branch: &str) -> FetchResult {
    let out = Command::new("git")
        .arg("-C")
        .arg(work)
        .args(["cat-file", "--batch-all-objects", "--batch"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success());
    let data = out.stdout;
    let mut objects = HashMap::new();
    let mut pos = 0;
    while pos < data.len() {
        let nl = pos + data[pos..].iter().position(|&b| b == b'\n').unwrap();
        let header = std::str::from_utf8(&data[pos..nl]).unwrap();
        let mut parts = header.split(' ');
        let sha = parts.next().unwrap().to_string();
        let kind = match parts.next().unwrap() {
            "blob" => GitObjectKind::Blob,
            "tree" => GitObjectKind::Tree,
            "commit" => GitObjectKind::Commit,
            "tag" => GitObjectKind::Tag,
            other => panic!("unexpected object type {other}"),
        };
        let size: usize = parts.next().unwrap().parse().unwrap();
        let body = data[nl + 1..nl + 1 + size].to_vec();
        pos = nl + 1 + size + 1;
        objects.insert(sha, GitObject { kind, data: body });
    }
    FetchResult {
        branch: branch.to_string(),
        head_sha: git(work, &["rev-parse", branch]),
        refs: Vec::new(),
        objects,
        pack: None,
        shallow: BTreeSet::new(),
    }
}

/// Upload `branch` to the bare repository the way `ivaldi upload` does:
/// advertisement → `plan_push` → pack → receive-pack → record the new tip.
fn upload(repo: &Repo, branch: &str, bare: &Path) -> Result<PushReport, String> {
    let head_idx = repo.get_timeline_head(branch).unwrap().unwrap();
    let plan = prepare(repo, branch, bare)?;
    let body = plan.body;

    let mut child = Command::new("git")
        .args(["receive-pack", "--stateless-rpc"])
        .arg(bare)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&body).unwrap();
    let out = child.wait_with_output().unwrap();
    let report = parse_report_status(&out.stdout).map_err(|e| e.to_string())?;
    if !report.unpack_ok || report.refs.iter().any(|r| r.error.is_some()) {
        return Err(format!(
            "receive-pack refused the upload: {:?} / {}",
            report,
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let new_tip = plan.branch_tip.unwrap();
    crate::git_remote::record_pushed_tip(repo, head_idx, &new_tip);
    Ok(report)
}

/// What `ivaldi upload` would send for `branch`, given what `bare` advertises.
fn prepare(
    repo: &Repo,
    branch: &str,
    bare: &Path,
) -> Result<crate::git_remote::PreparedPush, String> {
    let advertisement = Command::new("git")
        .args(["receive-pack", "--stateless-rpc", "--advertise-refs"])
        .arg(bare)
        .output()
        .unwrap();
    assert!(advertisement.status.success());
    let advertised = parse_discovery(&advertisement.stdout).unwrap();
    let head_idx = repo.get_timeline_head(branch).unwrap().unwrap();
    let mapping = HashMapping::new(&repo.ivaldi_dir);
    prepare_push(
        repo,
        branch,
        head_idx,
        &advertised.refs,
        &mapping,
        true,
        false,
    )
    .map_err(|e| e.to_string())
}

/// Seal `path = body` on the current timeline on top of its head's tree.
fn seal_change(repo: &mut Repo, path: &str, body: &[u8], msg: &str) -> u64 {
    let ws = crate::workspace::Workspace::new(&repo.cas, &repo.work_dir, &repo.ivaldi_dir);
    let head = repo
        .get_timeline_head(&repo.current_timeline().unwrap())
        .unwrap()
        .unwrap();
    let tree = repo.get_leaf(head).unwrap().unwrap().tree_root;
    let mut files = ws.list_tree_files(tree).unwrap();
    let store = crate::fsmerkle::FsStore::new(&repo.cas);
    let (blob, _) = store.put_blob(body).unwrap();
    files.insert(path.to_string(), blob);
    let tree = store.build_tree_from_hash_map(&files).unwrap();
    repo.commit(tree, "Tester <t@example.com>", msg)
        .unwrap()
        .index
}

/// Leaf hash → every Git SHA-1 the persisted map assigns to it.
fn shas_per_leaf(repo: &Repo) -> BTreeMap<crate::hash::B3Hash, Vec<String>> {
    let text = std::fs::read_to_string(repo.ivaldi_dir.join("hash-map")).unwrap();
    let mut out: BTreeMap<_, Vec<String>> = BTreeMap::new();
    for line in text.lines().filter(|l| !l.is_empty()) {
        let (sha, b3) = line.split_once(' ').unwrap();
        out.entry(crate::hash::B3Hash::from_hex(b3).unwrap())
            .or_default()
            .push(sha.to_string());
    }
    out
}

/// Every commit leaf maps to exactly the given number of SHA-1s, and an
/// imported one's identity is its authenticated `git.sha1`.
fn assert_commit_identities(repo: &Repo, expect_per_leaf: usize) {
    let map = shas_per_leaf(repo);
    for idx in 0..repo.commit_count() {
        let leaf = repo.get_leaf(idx).unwrap().unwrap();
        let shas = map.get(&leaf.hash()).cloned().unwrap_or_default();
        if let Some(git_sha) = leaf.meta.get("git.sha1") {
            assert!(
                shas.contains(git_sha),
                "seal {idx} lost its imported identity"
            );
            assert_eq!(
                shas.len(),
                expect_per_leaf,
                "seal {idx} ({}) has git identities {shas:?}",
                leaf.message
            );
        } else {
            assert!(
                shas.len() <= 1,
                "native seal {idx} ({}) was given several git identities: {shas:?}",
                leaf.message
            );
        }
    }
}

/// Forge, import `main`, fork `feature` at the second commit (the one that
/// introduced the dotfiles), seal one change there and fuse `main` back in.
fn imported_repo_with_fused_feature(dir: &Path, work: &Path) -> (Repo, u64, u64) {
    crate::forge::forge(dir).unwrap();
    fused_feature_on_forged(dir, work)
}

/// The same history imported into a format-3 repository, whose legacy import
/// policy drops dotfiles: the imported commits cannot be reproduced.
fn legacy_imported_repo_with_fused_feature(dir: &Path, work: &Path) -> (Repo, u64, u64) {
    crate::forge::forge(dir).unwrap();
    std::fs::write(
        dir.join(".ivaldi/FORMAT"),
        "format = 3\nmin_ivaldi = 0.1.2\nfeatures =\n",
    )
    .unwrap();
    fused_feature_on_forged(dir, work)
}

fn fused_feature_on_forged(dir: &Path, work: &Path) -> (Repo, u64, u64) {
    let mut repo = Repo::open(dir).unwrap();
    import_fetch_result(&mut repo, &fetch_all(work, "main")).unwrap();

    let main_head = repo.get_timeline_head("main").unwrap().unwrap();
    let c2_idx = repo.get_leaf(main_head).unwrap().unwrap().prev_idx;
    repo.create_timeline("feature", Some("main")).unwrap();
    repo.set_timeline_head("feature", c2_idx).unwrap();
    repo.switch_timeline("feature").unwrap();
    let seal = seal_change(
        &mut repo,
        "feature.txt",
        b"feature\n",
        "feat: added updates",
    );

    let crate::fuse_op::Planned::Plan(plan) =
        crate::fuse_op::plan(&repo, "main", crate::fuse::Strategy::Auto).unwrap()
    else {
        panic!("main should not already be fused into feature");
    };
    assert!(plan.conflicts.is_empty());
    let fuse = crate::fuse_op::seal(&mut repo, &plan).unwrap().index;
    (repo, seal, fuse)
}

/// Commits on the remote's `feature` that `main` does not have.
fn ahead_of_main(bare: &Path) -> Vec<String> {
    git(bare, &["rev-list", "feature", "^main"])
        .lines()
        .map(str::to_string)
        .collect()
}

fn parents(bare: &Path, sha: &str) -> Vec<String> {
    git(bare, &["rev-list", "--parents", "-n", "1", sha])
        .split(' ')
        .skip(1)
        .map(str::to_string)
        .collect()
}

#[test]
fn upload_reuses_imported_shas_when_remote_main_moved_on() {
    if !have_git() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (work, bare, [c1, c2, c3]) = git_fixture(tmp.path());
    let local = tmp.path().join("local");
    std::fs::create_dir_all(&local).unwrap();
    let (repo, seal, fuse) = imported_repo_with_fused_feature(&local, &work);

    // Someone else pushes to main; this repository never downloads it, so the
    // advertised main tip maps to nothing here. This is what left the export
    // with no proof the server had the imported history, and it re-minted it.
    write(&work, "src/other.rs", "fn c() {}\n");
    let c4 = commit_all(&work, "someone else's work");
    git(&work, &["push", "-q", bare.to_str().unwrap(), "main"]);

    upload(&repo, "feature", &bare).unwrap();

    let ahead = ahead_of_main(&bare);
    assert_eq!(
        ahead.len(),
        2,
        "only the new seal and its fuse may be new on the remote, got {ahead:?}"
    );
    let feature_tip = git(&bare, &["rev-parse", "feature"]);
    let tip_parents = parents(&bare, &feature_tip);
    assert_eq!(tip_parents.len(), 2, "the fuse stays a merge");
    assert_eq!(tip_parents[1], c3, "the fuse merges main's real commit");
    assert_eq!(
        parents(&bare, &tip_parents[0]),
        vec![c2.clone()],
        "the new seal sits on the imported commit, not a re-minted copy"
    );
    let history: BTreeSet<String> = git(&bare, &["rev-list", "feature"])
        .lines()
        .map(str::to_string)
        .collect();
    assert!(history.contains(&c1) && history.contains(&c2) && history.contains(&c3));
    assert!(!history.contains(&c4));

    assert_commit_identities(&repo, 1);
    let map = HashMapping::new(&repo.ivaldi_dir);
    for idx in [seal, fuse] {
        let leaf = repo.get_leaf(idx).unwrap().unwrap();
        assert!(
            map.get_sha1(leaf.hash()).is_some(),
            "uploaded seal {idx} is mapped"
        );
    }

    // Uploading again is a no-op, not a second copy.
    assert_eq!(
        upload(&repo, "feature", &bare).unwrap_err(),
        "nothing to push: the remote already has this timeline and its tags"
    );
    assert_eq!(ahead_of_main(&bare).len(), 2);
}

#[test]
fn upload_with_many_to_one_map_reuses_original_shas() {
    if !have_git() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (work, bare, [_c1, c2, c3]) = git_fixture(tmp.path());
    let local = tmp.path().join("local");
    std::fs::create_dir_all(&local).unwrap();
    let (repo, _seal, _fuse) = imported_repo_with_fused_feature(&local, &work);

    // Damage the map the way an affected repository has it: every imported
    // seal also answers to a second, re-minted SHA. `ff…` sorts after every
    // real id, so a reload makes the copy win the reverse lookup.
    let mut map = HashMapping::new(&repo.ivaldi_dir);
    for idx in 0..repo.commit_count() {
        let leaf = repo.get_leaf(idx).unwrap().unwrap();
        if leaf.meta.contains_key("git.sha1") {
            map.insert(&format!("ff{:038x}", idx), leaf.hash());
        }
    }
    map.save().unwrap();
    assert_commit_identities(&repo, 2);

    upload(&repo, "feature", &bare).unwrap();

    let ahead = ahead_of_main(&bare);
    assert_eq!(
        ahead.len(),
        2,
        "no imported commit may be re-minted: {ahead:?}"
    );
    let feature_tip = git(&bare, &["rev-parse", "feature"]);
    let tip_parents = parents(&bare, &feature_tip);
    assert_eq!(tip_parents[1], c3);
    assert_eq!(parents(&bare, &tip_parents[0]), vec![c2]);
    // The damage is not made worse: no imported seal gained a third identity.
    assert_commit_identities(&repo, 2);
}

#[test]
fn upload_to_an_empty_portal_refuses_history_it_cannot_reproduce() {
    if !have_git() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (work, _bare, _) = git_fixture(tmp.path());
    let empty = tmp.path().join("empty.git");
    git(
        tmp.path(),
        &["init", "-q", "--bare", empty.to_str().unwrap()],
    );
    let local = tmp.path().join("local");
    std::fs::create_dir_all(&local).unwrap();
    let (repo, _seal, _fuse) = legacy_imported_repo_with_fused_feature(&local, &work);

    let err = upload(&repo, "feature", &empty).unwrap_err();
    assert!(
        err.contains("cannot be reproduced"),
        "a lossy imported commit must not be re-minted for a new portal: {err}"
    );
    assert_eq!(
        git(&empty, &["for-each-ref"]),
        "",
        "nothing reached the portal"
    );
    assert_commit_identities(&repo, 1);
}

#[test]
fn upload_to_an_empty_portal_mirrors_an_exact_history_unchanged() {
    if !have_git() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (work, _bare, [c1, c2, c3]) = git_fixture_with(tmp.path(), false);
    let empty = tmp.path().join("empty.git");
    git(
        tmp.path(),
        &["init", "-q", "--bare", empty.to_str().unwrap()],
    );
    let local = tmp.path().join("local");
    std::fs::create_dir_all(&local).unwrap();
    let (repo, _seal, _fuse) = imported_repo_with_fused_feature(&local, &work);

    // With nothing lost on import, every imported seal rebuilds its original
    // commit byte for byte, so a new portal receives the very same history.
    upload(&repo, "feature", &empty).unwrap();
    let history: Vec<String> = git(&empty, &["rev-list", "feature"])
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        history.len(),
        5,
        "c1..c3, the seal and the fuse: {history:?}"
    );
    for original in [&c1, &c2, &c3] {
        assert!(history.contains(original), "{original} was re-minted");
    }
    assert_commit_identities(&repo, 1);
}

/// Format 4 imports exactly, so the history that format 3 had to refuse
/// (dotfiles dropped on import) now uploads to a new portal unchanged,
/// dotfiles included.
#[test]
fn format_4_upload_to_an_empty_portal_keeps_imported_dotfiles() {
    if !have_git() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (work, _bare, _) = git_fixture(tmp.path());
    let empty = tmp.path().join("empty.git");
    git(
        tmp.path(),
        &["init", "-q", "--bare", empty.to_str().unwrap()],
    );
    let local = tmp.path().join("local");
    std::fs::create_dir_all(&local).unwrap();
    let (repo, _seal, _fuse) = imported_repo_with_fused_feature(&local, &work);

    upload(&repo, "feature", &empty).unwrap();
    let files = git(&empty, &["ls-tree", "-r", "--name-only", "feature"]);
    for dotfile in [
        ".gitignore",
        ".gitattributes",
        ".dockerignore",
        "root/.zshrc",
    ] {
        assert!(
            files.lines().any(|f| f == dotfile),
            "{dotfile} missing: {files}"
        );
    }
    assert!(!files.contains(".ivaldiignore"), "{files}");
}

#[test]
fn sha256_wire_round_trip_and_incremental_push() {
    if !have_git() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("work");
    let bare = tmp.path().join("remote.git");
    let local = tmp.path().join("local");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&local).unwrap();
    git(
        &work,
        &["init", "-q", "--object-format=sha256", "-b", "main"],
    );
    write(&work, "src/example", "one\n");
    commit_all(&work, "first");
    write(&work, "README", "read me\n");
    let tip = commit_all(&work, "second");
    git(&work, &["tag", "-a", "v1", "-m", "first release"]);
    let tag = git(&work, &["rev-parse", "v1"]);
    let advertisement = Command::new("git")
        .args(["upload-pack", "--stateless-rpc", "--advertise-refs"])
        .arg(&work)
        .output()
        .unwrap();
    assert!(advertisement.status.success());
    let discovery = parse_discovery(&advertisement.stdout).unwrap();
    let (_, head_id) = crate::git_remote::select_branch_from_discovery(&discovery, None).unwrap();
    assert_eq!(head_id, tip);
    let mut wants = vec![head_id.clone()];
    wants.extend(crate::git_remote::tag_wants(&discovery.refs, &head_id));
    let request = crate::git_remote::upload_pack_request(&wants, 0, &Default::default());
    let mut child = Command::new("git")
        .args(["upload-pack", "--stateless-rpc"])
        .arg(&work)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&request).unwrap();
    let response = child.wait_with_output().unwrap();
    assert!(response.status.success());
    let received = crate::git_unpack::receive_pack(
        response.stdout.as_slice(),
        tmp.path(),
        indicatif::ProgressBar::hidden(),
        head_id.len() == 64,
    )
    .unwrap();
    crate::forge::forge(&local).unwrap();
    let mut repo = Repo::open(&local).unwrap();
    import_fetch_result(
        &mut repo,
        &FetchResult {
            branch: "main".into(),
            head_sha: tip.clone(),
            refs: discovery.refs,
            objects: received.objects,
            pack: Some(received.pack.into()),
            shallow: received.shallow,
        },
    )
    .unwrap();
    let head = repo.get_timeline_head("main").unwrap().unwrap();
    assert_eq!(
        repo.get_leaf(head).unwrap().unwrap().meta.get("git.sha256"),
        Some(&tip)
    );
    git(
        tmp.path(),
        &[
            "init",
            "--bare",
            "--object-format=sha256",
            "-b",
            "main",
            bare.to_str().unwrap(),
        ],
    );
    git(&bare, &["config", "receive.fsckObjects", "true"]);
    upload(&repo, "main", &bare).unwrap();
    assert_eq!(git(&bare, &["rev-parse", "main"]), tip);
    assert_eq!(git(&bare, &["rev-parse", "v1"]), tag);
    seal_change(&mut repo, "src/example", b"two\n", "third");
    upload(&repo, "main", &bare).unwrap();
    assert_eq!(git(&bare, &["rev-parse", "main^"]), tip);
    assert_eq!(git(&bare, &["show", "main:src/example"]), "two");
    git(&bare, &["fsck", "--strict"]);
    let other = tmp.path().join("other.git");
    git(
        tmp.path(),
        &[
            "init",
            "--bare",
            "--object-format=sha1",
            other.to_str().unwrap(),
        ],
    );
    assert!(
        upload(&repo, "main", &other)
            .unwrap_err()
            .contains("different object format")
    );
}

/// A portal whose `main` holds an executable `bin/run.sh`, and a repository
/// whose only seal stands for that commit the way the REST importer writes it:
/// no committer, so the commit cannot be rebuilt. With `flattened`, the seal
/// lost the exec bit and, like seals from before the tree was recorded, does
/// not say which Git tree it came from.
fn rest_imported_repo(root: &Path, flattened: bool) -> (std::path::PathBuf, Repo) {
    use crate::fsmerkle::{FsStore, MODE_EXEC, MODE_FILE};

    let work = root.join("work");
    let bare = root.join("remote.git");
    let local = root.join("local");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&local).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    write(&work, "README.md", "hello\n");
    write(&work, "bin/run.sh", "#!/bin/sh\n");
    git(&work, &["add", "-A"]);
    git(&work, &["update-index", "--chmod=+x", "bin/run.sh"]);
    git(&work, &["commit", "-q", "-m", "add a script"]);
    let tip = git(&work, &["rev-parse", "HEAD"]);
    git(
        root,
        &[
            "clone",
            "-q",
            "--bare",
            work.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    git(&bare, &["config", "receive.fsckObjects", "true"]);

    crate::forge::forge(&local).unwrap();
    let mut repo = Repo::open(&local).unwrap();
    let store = FsStore::new(&repo.cas);
    let readme = store.put_blob(b"hello\n").unwrap().0;
    let script = store.put_blob(b"#!/bin/sh\n").unwrap().0;
    let script_mode = if flattened { MODE_FILE } else { MODE_EXEC };
    let tree = store
        .build_tree_from_entries(&BTreeMap::from([
            ("README.md".to_string(), (readme, MODE_FILE)),
            ("bin/run.sh".to_string(), (script, script_mode)),
        ]))
        .unwrap();
    repo.cas.flush().unwrap();
    let mut leaf = crate::leaf::Leaf::new(tree, "main", "Rest <r@example.com>", 1, "add a script");
    crate::remote::record_imported_id(&mut leaf, &tip);
    if !flattened {
        let tree_id = git(&work, &["rev-parse", "HEAD^{tree}"]);
        crate::remote::record_imported_tree(&mut leaf, &tree_id);
    }
    let seal = repo.commit_raw(leaf, "main").unwrap();
    let mut mapping = HashMapping::new(&repo.ivaldi_dir);
    mapping.insert(&tip, seal.hash);
    for file in ["README.md", "bin/run.sh"] {
        let blob = git(&work, &["rev-parse", &format!("HEAD:{file}")]);
        let hash = if file == "README.md" { readme } else { script };
        mapping.insert(&blob, hash);
    }
    mapping.save().unwrap();
    (bare, repo)
}

/// Seal a change to `README.md` only, leaving every other entry as it is.
fn seal_readme(repo: &mut Repo, body: &[u8]) {
    let store = crate::fsmerkle::FsStore::new(&repo.cas);
    let head = repo.get_timeline_head("main").unwrap().unwrap();
    let tree = repo.get_leaf(head).unwrap().unwrap().tree_root;
    let mut files = store.tree_blobs(Some(tree)).unwrap();
    files.get_mut("README.md").unwrap().0 = store.put_blob(body).unwrap().0;
    let tree = store.build_tree_from_entries(&files).unwrap();
    repo.cas.flush().unwrap();
    repo.commit(tree, "Tester <t@example.com>", "edit readme")
        .unwrap();
}

/// The seal's `bin` is not the portal's `bin`, although the seal is mapped to
/// the portal's commit. Leaving it out made the server reject the pack.
#[test]
fn upload_sends_a_folder_the_portal_only_seems_to_have() {
    if !have_git() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (bare, mut repo) = rest_imported_repo(tmp.path(), true);
    seal_readme(&mut repo, b"changed\n");

    upload(&repo, "main", &bare).unwrap();
    git(&bare, &["fsck", "--strict"]);
    assert_eq!(git(&bare, &["show", "main:bin/run.sh"]), "#!/bin/sh");

    // The uploaded seal can be rebuilt, so from here on nothing is resent.
    seal_readme(&mut repo, b"changed again\n");
    assert_eq!(prepare(&repo, "main", &bare).unwrap().count, 3);
    upload(&repo, "main", &bare).unwrap();
}

/// An exact import is proven by its recorded tree even though its commit
/// cannot be rebuilt: only the blob, root tree and commit travel.
#[test]
fn upload_omits_folders_proven_by_the_recorded_tree() {
    if !have_git() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (bare, mut repo) = rest_imported_repo(tmp.path(), false);
    seal_readme(&mut repo, b"changed\n");

    assert_eq!(prepare(&repo, "main", &bare).unwrap().count, 3);
    upload(&repo, "main", &bare).unwrap();
    git(&bare, &["fsck", "--strict"]);
    assert!(git(&bare, &["ls-tree", "main", "bin/"]).starts_with("100755 "));
}
