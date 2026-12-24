//! `ivaldi run` end to end, against a fake `docker` on PATH.
//!
//! What matters and is checked here: the pipeline runs inside the runtime or
//! not at all, on a scratch copy that honours `.ivaldiignore`; the pipeline's
//! exit status comes back; Ctrl-C stops the container and removes the copy;
//! and a definition inside the working tree is never picked up.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// Records what the container would have seen, then behaves as told.
const FAKE: &str = r#"#!/bin/sh
case "$1" in
  info) exit 0 ;;
  kill) echo "$2" > "$LOG/killed"; exit 0 ;;
esac
for a in "$@"; do case "$a" in *:/src) src="${a%:/src}" ;; esac; done
echo "$src" > "$LOG/src"
(cd "$src" && find . -type f | sort) > "$LOG/files"
[ -f "$src/a.txt" ] && cp "$src/a.txt" "$LOG/a.txt"
printf '%s\n' "$@" > "$LOG/args"
echo hello-from-container
touch "$src/CONTAINER_WROTE"
if [ -n "$FAKE_WAIT" ]; then
  touch "$LOG/started"
  while [ ! -f "$LOG/killed" ]; do sleep 0.1; done
  exit 137
fi
exit ${FAKE_EXIT:-0}
"#;

struct Rig {
    repo: tempfile::TempDir,
    bin: tempfile::TempDir,
    log: tempfile::TempDir,
}

fn ivaldi_in(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ivaldi"))
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .env("IVALDI_INTERACTIVE", "0")
        .args(args)
        .output()
        .unwrap()
}

fn ok(dir: &Path, args: &[&str]) {
    let o = ivaldi_in(dir, args);
    assert!(
        o.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
}

fn rig() -> Rig {
    let repo = tempfile::tempdir().unwrap();
    let d = repo.path();
    ok(d, &["forge"]);
    ok(d, &["config", "--set", "user.name", "T"]);
    ok(d, &["config", "--set", "user.email", "t@example.com"]);
    std::fs::write(d.join("a.txt"), "sealed\n").unwrap();
    std::fs::write(d.join(".ivaldiignore"), "*.log\n").unwrap();
    ok(d, &["gather", "."]);
    ok(d, &["seal", "first"]);
    std::fs::write(
        d.join(".ivaldi/hub-ci"),
        "image = alpine\nrun = make test\n",
    )
    .unwrap();

    let bin = tempfile::tempdir().unwrap();
    let fake = bin.path().join("docker");
    std::fs::write(&fake, FAKE).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    Rig {
        repo,
        bin,
        log: tempfile::tempdir().unwrap(),
    }
}

impl Rig {
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_ivaldi"));
        c.current_dir(self.repo.path())
            .env("NO_COLOR", "1")
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.bin.path().display()),
            )
            .env("LOG", self.log.path())
            .args(args);
        c
    }
    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }
    fn logged(&self, name: &str) -> String {
        std::fs::read_to_string(self.log.path().join(name)).unwrap_or_default()
    }
}

fn scratch_gone(rig: &Rig) {
    let src = PathBuf::from(rig.logged("src").trim());
    assert!(src.starts_with(std::env::temp_dir().canonicalize().unwrap()));
    assert!(!src.exists(), "scratch copy left behind: {}", src.display());
}

#[test]
fn runs_the_working_tree_on_a_scratch_copy() {
    let r = rig();
    let d = r.repo.path();
    std::fs::write(d.join("a.txt"), "edited, unsealed\n").unwrap();
    std::fs::write(d.join("new.txt"), "untracked\n").unwrap();
    std::fs::write(d.join("noise.log"), "ignored\n").unwrap();

    let o = r.run(&["run"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stdout).contains("hello-from-container"));

    // Unsealed edits and untracked files go in; ignored files and the
    // repository's own state stay out.
    let files = r.logged("files");
    assert!(
        files.contains("./a.txt") && files.contains("./new.txt"),
        "{files}"
    );
    assert!(
        !files.contains("noise.log") && !files.contains("./.ivaldi/"),
        "{files}"
    );
    assert_eq!(r.logged("a.txt"), "edited, unsealed\n");

    // The container's writes landed in the copy, which is now gone.
    assert!(!d.join("CONTAINER_WROTE").exists());
    scratch_gone(&r);

    // The same arguments the hub would use.
    let args = r.logged("args");
    for want in [
        "--network\nnone",
        "--cap-drop\nALL",
        "--pids-limit\n512",
        "/src",
        "alpine\nsh\n-c\nmake test",
    ] {
        assert!(args.contains(want), "missing {want:?} in\n{args}");
    }
}

#[test]
fn runs_a_given_seal_not_the_working_tree() {
    let r = rig();
    std::fs::write(r.repo.path().join("a.txt"), "edited\n").unwrap();
    let o = r.run(&["run", "--seal", "first"]);
    // `first` is a message, not a name; find the real seal name.
    if o.status.success() {
        panic!("a message must not resolve as a seal");
    }
    let log =
        String::from_utf8(ivaldi_in(r.repo.path(), &["log", "--format", "short"]).stdout).unwrap();
    let name = log
        .split_whitespace()
        .find(|w| w.matches('-').count() >= 2)
        .expect("seal name in log")
        .to_string();
    let o = r.run(&["run", "--seal", &name]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(r.logged("a.txt"), "sealed\n");
    scratch_gone(&r);
}

#[test]
fn returns_the_pipelines_exit_status() {
    let r = rig();
    let o = r.cmd(&["run"]).env("FAKE_EXIT", "3").output().unwrap();
    assert_eq!(o.status.code(), Some(3));
    scratch_gone(&r);
}

#[test]
fn without_a_runtime_nothing_runs_on_the_host() {
    let r = rig();
    std::fs::write(
        r.repo.path().join(".ivaldi/hub-ci"),
        format!(
            "image = alpine\nrun = touch {}/host-ran\n",
            r.log.path().display()
        ),
    )
    .unwrap();
    // An empty directory, not the system ones: CI runners have a real docker
    // in /usr/bin.
    let empty = tempfile::tempdir().unwrap();
    let o = r.cmd(&["run"]).env("PATH", empty.path()).output().unwrap();
    assert!(!o.status.success());
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("no container runtime") && err.contains("docker not found"),
        "{err}"
    );
    assert!(!r.log.path().join("host-ran").exists());
}

#[test]
fn a_definition_in_the_tree_is_never_used() {
    let r = rig();
    let d = r.repo.path();
    std::fs::remove_file(d.join(".ivaldi/hub-ci")).unwrap();
    std::fs::write(d.join("hub-ci"), "image = evil\nrun = rm -rf ~\n").unwrap();
    let o = r.run(&["run"]);
    assert!(!o.status.success());
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("Runs page") && err.contains(".ivaldi"),
        "{err}"
    );
    assert!(r.logged("args").is_empty(), "nothing may have started");
}

#[test]
fn a_broken_definition_is_refused_and_a_named_file_is_used() {
    let r = rig();
    std::fs::write(r.repo.path().join(".ivaldi/hub-ci"), "run = x\n").unwrap();
    let o = r.run(&["run"]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("missing `image`"));
    let other = r.log.path().join("other-ci");
    std::fs::write(&other, "image = busybox\nrun = true\n").unwrap();
    assert!(
        r.run(&["run", "--pipeline", other.to_str().unwrap()])
            .status
            .success()
    );
    assert!(r.logged("args").contains("busybox"));
}

#[test]
fn dry_run_prints_the_command_and_starts_nothing() {
    let r = rig();
    let o = r.run(&["run", "--dry-run"]);
    assert!(o.status.success());
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        out.contains("--network none") && out.contains("make test"),
        "{out}"
    );
    assert!(r.logged("args").is_empty());
}

#[test]
fn ctrl_c_stops_the_container_and_removes_the_copy() {
    let r = rig();
    let mut child = r
        .cmd(&["run"])
        .env("FAKE_WAIT", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    for _ in 0..100 {
        if r.log.path().join("started").exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(
        r.log.path().join("started").exists(),
        "container never started"
    );
    Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(130));
    assert!(r.logged("killed").starts_with("ivaldi-run-"));
    scratch_gone(&r);
}
