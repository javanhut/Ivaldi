//! Local pipeline runs: `ivaldi run`.
//!
//! Runs a pipeline definition in the same container setup IvaldiHub's runner
//! uses, so a fix can be tried before it is pushed. The definition is the hub's
//! `hub-ci` file (`key = value` per line, `#` comments); it is read from a
//! file the user chose, never from the working tree being run.
//!
//! The hub deliberately takes its pipeline from the server and not from the
//! pushed tree, since otherwise push access would be shell access there. That
//! rule does not move here: this code runs on the user's own machine, on the
//! user's own say-so, and still never picks a definition up from the tree.
//!
//! Two promises: the command runs in a container or not at all (there is no
//! host fallback), and it runs on a scratch copy so the container cannot alter
//! the user's files.
//!
//! ponytail: IvaldiHub carries a copy of `parse` and `container_args` pinned
//! to an older ivaldi. `tests/vectors/pipeline.txt` is identical in both
//! projects and both test suites assert it, so drift fails a build. Once the
//! hub's ivaldi pin includes this module, delete the hub's copy and call it.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::hash::B3Hash;

/// What to run, as the hub's runner understands it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pipeline {
    pub image: String,
    pub run: String,
    pub timeout: Duration,
    pub network: bool,
    pub memory: String,
    pub cpus: String,
    /// Container user. `None` means the owner of the scratch directory, so a
    /// build cannot leave files the caller cannot remove. `root` opts out.
    pub user: Option<String>,
}

impl Pipeline {
    /// Parse a `hub-ci` file. `origin` names it in error messages.
    ///
    /// Strict on purpose: a definition that is present but broken is an error,
    /// never a silently different run.
    pub fn parse(text: &str, origin: &str) -> Result<Self, String> {
        let mut kv: BTreeMap<String, String> = BTreeMap::new();
        for (n, raw) in text.lines().enumerate() {
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let (k, v) = line
                .split_once('=')
                .ok_or_else(|| format!("{}:{}: expected `key = value`", origin, n + 1))?;
            kv.insert(k.trim().to_string(), v.trim().to_string());
        }
        let image = kv
            .get("image")
            .ok_or_else(|| format!("{}: missing `image`", origin))?
            .clone();
        let run = kv
            .get("run")
            .ok_or_else(|| format!("{}: missing `run`", origin))?
            .clone();
        let timeout = match kv.get("timeout") {
            Some(t) => t
                .parse::<u64>()
                .map_err(|_| format!("{}: `timeout` must be whole seconds", origin))?,
            None => 600,
        };
        Ok(Pipeline {
            image,
            run,
            timeout: Duration::from_secs(timeout),
            network: kv.get("network").map(|v| v == "on").unwrap_or(false),
            memory: kv.get("memory").cloned().unwrap_or_else(|| "2g".into()),
            cpus: kv.get("cpus").cloned().unwrap_or_else(|| "2".into()),
            user: kv.get("user").cloned(),
        })
    }
}

/// Arguments for `<runtime> ...`, identical to what the hub passes.
///
/// `owner` is the uid:gid that owns the scratch checkout (None where there is
/// no such thing, e.g. Windows); it becomes `--user` unless the pipeline names
/// a user or `root`.
pub fn container_args(
    p: &Pipeline,
    container: &str,
    work: &Path,
    owner: Option<(u32, u32)>,
) -> Vec<String> {
    let mut a: Vec<String> = ["run", "--rm", "--name", container]
        .map(String::from)
        .into();
    if !p.network {
        a.extend(["--network".into(), "none".into()]);
    }
    match p.user.as_deref() {
        Some("root") => {}
        Some(explicit) => a.extend(["--user".into(), explicit.into()]),
        None => {
            if let Some((uid, gid)) = owner {
                a.extend(["--user".into(), format!("{}:{}", uid, gid)]);
            }
        }
    }
    a.extend([
        "--memory".into(),
        p.memory.clone(),
        "--cpus".into(),
        p.cpus.clone(),
        "--pids-limit".into(),
        "512".into(),
        "--cap-drop".into(),
        "ALL".into(),
        "--security-opt".into(),
        "no-new-privileges".into(),
        "-v".into(),
        format!("{}:/src", work.display()),
        "-w".into(),
        "/src".into(),
        p.image.clone(),
        "sh".into(),
        "-c".into(),
        p.run.clone(),
    ]);
    a
}

/// Find a runtime the same way the hub does (docker, then podman), but say
/// why when there is none, since a person is waiting on the answer.
pub fn detect_runtime() -> Result<&'static str, String> {
    let mut notes = Vec::new();
    for candidate in ["docker", "podman"] {
        match Command::new(candidate)
            .arg("info")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            Ok(s) if s.success() => return Ok(candidate),
            Ok(_) => notes.push(format!("{candidate} is installed but not running")),
            Err(_) => notes.push(format!("{candidate} not found")),
        }
    }
    Err(format!(
        "no container runtime available ({}). Start Docker or Podman and try again; \
         ivaldi run never runs a pipeline directly on this machine.",
        notes.join(", ")
    ))
}

/// Set by SIGINT/SIGTERM; polled by the wait loop.
#[cfg(unix)]
mod interrupt {
    use std::sync::atomic::{AtomicBool, Ordering};

    static HIT: AtomicBool = AtomicBool::new(false);

    extern "C" fn on_signal(_: i32) {
        HIT.store(true, Ordering::SeqCst);
    }

    unsafe extern "C" {
        fn signal(signum: i32, handler: usize) -> usize;
    }

    /// Catch Ctrl-C and termination so the container and scratch copy get
    /// cleaned up instead of being orphaned. Only the flag is touched in the
    /// handler, which is all a signal handler may safely do.
    pub fn install() {
        // SAFETY: `on_signal` is async-signal-safe (one atomic store).
        unsafe {
            signal(2, on_signal as extern "C" fn(i32) as usize);
            signal(15, on_signal as extern "C" fn(i32) as usize);
        }
    }

    pub fn hit() -> bool {
        HIT.load(Ordering::SeqCst)
    }
}

#[cfg(not(unix))]
mod interrupt {
    pub fn install() {}
    pub fn hit() -> bool {
        false
    }
}

/// Where the run happens: a directory the container may scribble in, removed
/// when this guard goes, whether the run passed, failed or was interrupted.
pub struct Scratch {
    root: PathBuf,
}

impl Scratch {
    pub fn new() -> Result<Self, String> {
        let base = std::env::temp_dir()
            .canonicalize()
            .map_err(|e| format!("temp dir: {e}"))?;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = base.join(format!("ivaldi-run-{}-{:x}", std::process::id(), nanos));
        std::fs::create_dir(&root).map_err(|e| format!("create {}: {e}", root.display()))?;
        let me = Scratch { root };
        std::fs::create_dir(me.src()).map_err(|e| e.to_string())?;
        std::fs::create_dir(me.state()).map_err(|e| e.to_string())?;
        Ok(me)
    }
    /// The checkout the container sees as `/src`.
    pub fn src(&self) -> PathBuf {
        self.root.join("src")
    }
    /// Workspace bookkeeping, kept out of the mounted checkout.
    pub fn state(&self) -> PathBuf {
        self.root.join("state")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Copy the given working-tree files into `dest`, keeping modes and links.
/// Paths that are absolute or climb out with `..` are refused.
pub fn copy_files(from: &Path, dest: &Path, paths: &[String]) -> Result<usize, String> {
    let mut n = 0;
    for rel in paths {
        let p = Path::new(rel);
        if p.is_absolute() || p.components().any(|c| !matches!(c, Component::Normal(_))) {
            return Err(format!("refusing unsafe path {rel:?}"));
        }
        let src = from.join(p);
        let dst = dest.join(p);
        if let Some(dir) = dst.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let meta = match std::fs::symlink_metadata(&src) {
            Ok(m) => m,
            Err(_) => continue, // vanished since the scan; nothing to run on
        };
        if meta.file_type().is_symlink() {
            #[cfg(unix)]
            {
                let target = std::fs::read_link(&src).map_err(|e| e.to_string())?;
                std::os::unix::fs::symlink(target, &dst).map_err(|e| e.to_string())?;
                n += 1;
            }
        } else if meta.is_file() {
            std::fs::copy(&src, &dst).map_err(|e| format!("copy {rel}: {e}"))?;
            n += 1;
        }
    }
    Ok(n)
}

/// Result of a finished run.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The pipeline's own exit status.
    Exited(i32),
    /// Stopped by Ctrl-C or SIGTERM (conventional status 130).
    Interrupted,
    TimedOut,
}

impl Outcome {
    pub fn code(&self) -> i32 {
        match self {
            Outcome::Exited(c) => *c,
            Outcome::Interrupted => 130,
            // The status `timeout(1)` uses.
            Outcome::TimedOut => 124,
        }
    }
}

/// Start catching Ctrl-C. Call once from the command, before `execute`.
pub fn catch_interrupts() {
    interrupt::install();
}

/// Run the pipeline in `work` under `runtime`, streaming output as it comes.
pub fn execute(runtime: &str, p: &Pipeline, work: &Path) -> Result<Outcome, String> {
    let container = format!(
        "ivaldi-run-{}-{:x}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0)
    );
    #[cfg(unix)]
    let owner = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(work).ok().map(|m| (m.uid(), m.gid()))
    };
    #[cfg(not(unix))]
    let owner = None;

    let mut child = Command::new(runtime)
        .args(container_args(p, &container, work, owner))
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("start {runtime}: {e}"))?;

    let kill = || {
        // The client process dying does not stop the container; name it.
        let _ = Command::new(runtime)
            .args(["kill", &container])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    };
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            // A signal-killed client has no code; report it as a failure.
            return Ok(Outcome::Exited(status.code().unwrap_or(1)));
        }
        if interrupt::hit() {
            kill();
            let _ = child.wait();
            return Ok(Outcome::Interrupted);
        }
        if started.elapsed() >= p.timeout {
            kill();
            let _ = child.wait();
            return Ok(Outcome::TimedOut);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Hash shown in messages, matching how seals are shortened elsewhere.
pub fn short(h: B3Hash) -> String {
    h.short8()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `tests/vectors/pipeline.txt` is shared with IvaldiHub's runner. Each
    /// case: `=== name`, hub-ci text, `--- args` (or `--- error`), then the
    /// expected container arguments one per line (or a substring of the
    /// error). Containers are named `NAME`, the checkout is `/WORK`, the
    /// owner is 501:20.
    fn vectors() -> Vec<(String, String, bool, Vec<String>)> {
        let raw = include_str!("../tests/vectors/pipeline.txt");
        let mut out = Vec::new();
        for case in raw.split("=== ").skip(1) {
            let (name, rest) = case.split_once('\n').unwrap();
            let (input, expected) = rest.split_once("--- ").unwrap();
            let (kind, body) = expected.split_once('\n').unwrap();
            out.push((
                name.to_string(),
                input.to_string(),
                kind == "error",
                body.lines().map(String::from).collect(),
            ));
        }
        out
    }

    #[test]
    fn shared_vectors_match_the_hub() {
        let cases = vectors();
        assert!(cases.len() >= 5);
        for (name, input, is_error, expected) in cases {
            let parsed = Pipeline::parse(&input, "hub-ci");
            if is_error {
                let err = parsed.expect_err(&name);
                assert!(err.contains(&expected[0]), "{name}: {err}");
            } else {
                let p = parsed.unwrap_or_else(|e| panic!("{name}: {e}"));
                let got = container_args(&p, "NAME", Path::new("/WORK"), Some((501, 20)));
                assert_eq!(got, expected, "{name}");
            }
        }
    }

    #[test]
    fn copy_refuses_paths_that_climb_out() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        for bad in ["../x", "/etc/passwd", "a/../../x"] {
            assert!(copy_files(a.path(), b.path(), &[bad.to_string()]).is_err());
        }
    }

    #[test]
    fn copy_keeps_modes_and_nesting() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(a.path().join("d")).unwrap();
        std::fs::write(a.path().join("d/run.sh"), "echo").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                a.path().join("d/run.sh"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        let n = copy_files(a.path(), b.path(), &["d/run.sh".into()]).unwrap();
        assert_eq!(n, 1);
        assert_eq!(
            std::fs::read_to_string(b.path().join("d/run.sh")).unwrap(),
            "echo"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(b.path().join("d/run.sh")).unwrap();
            assert_eq!(m.permissions().mode() & 0o111, 0o111);
        }
    }

    #[test]
    fn scratch_is_removed_on_drop() {
        let s = Scratch::new().unwrap();
        let root = s.src().parent().unwrap().to_path_buf();
        assert!(root.exists());
        drop(s);
        assert!(!root.exists());
    }

    #[cfg(unix)]
    fn fake_runtime(dir: &Path, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("fake-runtime");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[cfg(unix)]
    #[test]
    fn exit_status_is_the_pipelines_own() {
        let d = tempfile::tempdir().unwrap();
        let p = Pipeline::parse("image = x\nrun = y\n", "t").unwrap();
        let rt = fake_runtime(d.path(), "exit 7");
        assert_eq!(execute(&rt, &p, d.path()).unwrap(), Outcome::Exited(7));
        let rt = fake_runtime(d.path(), "exit 0");
        assert_eq!(execute(&rt, &p, d.path()).unwrap(), Outcome::Exited(0));
    }

    #[cfg(unix)]
    #[test]
    fn a_runtime_that_will_not_start_is_an_error_not_a_host_run() {
        let d = tempfile::tempdir().unwrap();
        let p = Pipeline::parse("image = x\nrun = touch HOST_RAN\n", "t").unwrap();
        assert!(execute("/nonexistent/docker", &p, d.path()).is_err());
        assert!(!d.path().join("HOST_RAN").exists());
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_by_name_and_reports_it() {
        let d = tempfile::tempdir().unwrap();
        let p = Pipeline::parse("image = x\nrun = y\ntimeout = 1\n", "t").unwrap();
        // `run` sleeps; `kill` records that it was asked to stop the container.
        let log = d.path().join("killed");
        let rt = fake_runtime(
            d.path(),
            &format!(
                "if [ \"$1\" = kill ]; then echo \"$2\" > {}; exit 0; fi; sleep 30",
                log.display()
            ),
        );
        assert_eq!(execute(&rt, &p, d.path()).unwrap(), Outcome::TimedOut);
        assert!(
            std::fs::read_to_string(log)
                .unwrap()
                .starts_with("ivaldi-run-")
        );
    }
}
