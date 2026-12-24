//! `ivaldi run`: try the hub's pipeline locally before pushing.

use super::*;
use crate::pipeline::{self, Outcome, Pipeline, Scratch};
use std::path::Path;

pub(super) fn cmd_run(args: RunArgs) -> Result<(), String> {
    let ctx = find_repo()?;

    // The definition comes from a file the user points at (or the default
    // beside this repository's own state), never from the tree being run:
    // `.ivaldi/` is never sealed, so a pushed tree cannot supply it.
    let path = match &args.pipeline {
        Some(p) => PathBuf::from(p),
        None => ctx.ivaldi_dir.join("hub-ci"),
    };
    let text = std::fs::read_to_string(&path).map_err(|e| {
        format!(
            "cannot read pipeline {}: {e}\n\
             Download it from the repository's Runs page on the hub, save it as \
             .ivaldi/hub-ci, or pass --pipeline FILE.",
            path.display()
        )
    })?;
    let pipeline = Pipeline::parse(&text, &path.display().to_string())?;

    if args.dry_run {
        let mut shown =
            pipeline::container_args(&pipeline, "ivaldi-run", Path::new("<scratch copy>"), None);
        shown.insert(0, "<docker|podman>".into());
        // Quote what the shell would otherwise split, so it can be pasted.
        let quoted: Vec<String> = shown
            .iter()
            .map(|a| {
                if a.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_./:=<>|".contains(c))
                {
                    a.clone()
                } else {
                    format!("'{}'", a.replace('\'', "'\\''"))
                }
            })
            .collect();
        println!("{}", quoted.join(" "));
        return Ok(());
    }

    // No runtime, no run. Checked before any copying so the answer is quick.
    let runtime = pipeline::detect_runtime()?;

    let repo = open_repo()?;
    let cas = FileCas::new(ctx.ivaldi_dir.join("objects")).map_err(|e| e.to_string())?;
    let scratch = Scratch::new()?;
    let ws = Workspace::new(&cas, scratch.src(), scratch.state());

    let label = match &args.seal {
        Some(query) => {
            let (_, leaf) = repo
                .resolve_seal(query)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("seal not found: {query}"))?;
            ws.materialize(leaf.tree_root)
                .map_err(|e| format!("materialize {}: {e}", leaf.tree_root))?;
            format!(
                "seal {}",
                repo.get_seal_name(leaf.hash())
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| leaf.hash().short8())
            )
        }
        None => {
            // The working tree as `gather` would see it: .ivaldiignore and
            // friends apply, so build output and secrets stay behind.
            let timeline = repo.current_timeline().unwrap_or_default();
            let head_tree = repo
                .get_timeline_head(&timeline)
                .ok()
                .flatten()
                .and_then(|idx| repo.get_leaf(idx).ok().flatten())
                .map(|l| l.tree_root);
            let src = Workspace::new(&cas, &ctx.work_dir, &ctx.ivaldi_dir);
            let tracked = match head_tree {
                Some(t) => src.list_tree_files(t).map_err(|e| e.to_string())?,
                None => Default::default(),
            };
            let ignore = ignore::load_pattern_cache(&ctx.work_dir);
            let (files, _) = src
                .scan_tracked(&ignore, &tracked)
                .map_err(|e| e.to_string())?;
            pipeline::copy_files(&ctx.work_dir, &scratch.src(), &files)?;
            "working tree".to_string()
        }
    };

    drop(repo);
    eprintln!(
        "{}",
        color::dim(&format!(
            "running `{}` in {} on a scratch copy of the {} ({})",
            pipeline.run,
            pipeline.image,
            label,
            if pipeline.network {
                "network on"
            } else {
                "no network"
            }
        ))
    );
    pipeline::catch_interrupts();
    let outcome = pipeline::execute(runtime, &pipeline, &scratch.src())?;
    // Remove the scratch copy now: process::exit below skips destructors.
    drop(scratch);

    match outcome {
        Outcome::Exited(0) => eprintln!("{}", color::dim("pipeline passed")),
        Outcome::Exited(c) => eprintln!("pipeline failed (exit {c})"),
        Outcome::Interrupted => {
            eprintln!("interrupted; container stopped and scratch copy removed")
        }
        Outcome::TimedOut => eprintln!(
            "pipeline timed out after {}s; container stopped",
            pipeline.timeout.as_secs()
        ),
    }
    match outcome.code() {
        0 => Ok(()),
        c => process::exit(c),
    }
}
