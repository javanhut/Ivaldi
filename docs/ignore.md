# Ignore Module (`ignore.rs`)

Pattern matching for `.ivaldiignore` files.

## Overview

Controls which files are excluded from version control. Supports glob patterns, directory matching, recursive globs, and automatic security exclusions.

## Pattern Syntax

| Pattern | Meaning |
|---------|---------|
| `*.log` | Glob: matches any `.log` file (basename) |
| `build/` | Directory: matches `build/` and everything under it |
| `**/*.tmp` | Recursive glob: matches `.tmp` files at any depth |
| `node_modules` | Literal: exact name match |
| `file[0-9].txt` | Character class: `file0.txt` through `file9.txt` |
| `test?.txt` | Single char wildcard: `test1.txt`, `testA.txt` |
| `/vendor` | Anchored: only `vendor` at the root, not `pkg/vendor` |
| `!keep.log` | Re-include something an earlier rule excluded |
| `# comment` | Comment line (ignored) |

Rules apply in order and the last match wins, as in git. A slash anywhere
but the end anchors a pattern to the directory of its ignore file
(`src/*.md` matches `src/a.md`, not `src/x/a.md`); `*` never crosses a `/`.
`**` matches any number of directories, including across segments
(`**/obj/*.o`, `a/**/b.txt`).

`.ivaldiignore` (and `.gitignore`) files in subdirectories apply to the
paths below them, after the rules of the files above them, so the deeper
file wins. Files inside a directory that is already excluded are not read. A path under an
excluded directory cannot be re-included, so a whitelist like
`/*` then `!/src/` keeps only `src/`. An anchored `*` stays within one path
segment.

## Auto-Excluded (Security)

Always excluded regardless of `.ivaldiignore`:
- `.env`, `.env.*` — environment variable files
- `.venv`, `.venv/` — Python virtual environments

## Dotfiles and Security Blocks

Dotfile handling is separate from `.ivaldiignore` patterns and often
surprises users coming from git:

- **Dotfiles and dot-directories are skipped by `gather .`** even when no
  ignore pattern matches them. An untracked dot-directory (`.idea/`,
  `src/.cache/`) is skipped as a whole, not walked into. The skipped paths
  are reported on stderr so they are not silently lost. Once anything under
  a dot-directory is tracked (say `.github/` after an import or a
  confirmation), it is walked like any other directory, so new files in it
  are gathered without asking.
- **Explicitly gathering a dotfile or dot-directory** (`ivaldi gather
  .editorconfig`, `ivaldi gather .github`) prompts `y/N` per path. Confirmed paths are remembered in
  `.ivaldi/dotfile-allowlist`, so each dotfile is asked about only once.
- **`ivaldi gather --allow-all`** confirms all pending dotfiles in one go.
- **Security-blocked files cannot be staged at all.** `.env`, `.env.*`,
  and `.venv` are hard-blocked; neither the allowlist nor `--allow-all`
  overrides this. Staging one is an error, not a prompt. The one exception
  is a file history already tracks (say an imported `.env.example`): naming
  it (`ivaldi gather .env.example`) stages a change to it, while `gather .`
  leaves it at its sealed version and says so.
- **Repository metadata is never tracked.** Paths under `.ivaldi` or `.git`
  (any depth, any case) are refused by gather, dropped by import, and never
  written or removed by a checkout.
- Adding `.*` to `.ivaldiignore` is unnecessary — the dotfile gate already
  covers hidden files; the ignore file is for non-hidden paths like
  `build/` or `*.log` (managed with `ivaldi exclude <pattern>`).
- **Ignore rules and the dotfile gate only apply to untracked paths.** Once
  a dotfile (or anything else) is sealed, `status`, `gather .` and timeline
  switches treat it like any tracked file: edits show as modified, and it is
  reported deleted only when it is really gone from disk. To stop tracking
  a sealed path that is now ignored, run `ivaldi discard --untrack <path>`
  and seal: it leaves history but stays on disk.
- **Naming an ignored file is refused.** `ivaldi gather debug.log` (or a
  shell glob that expands to it) reports it as ignored instead of staging
  it; `ivaldi gather --force debug.log` stages it anyway. Tracked files and
  directory arguments are unaffected.
- **A dotfile the rules exclude is settled.** It is not listed among the
  hidden files `gather .` skipped.
- **Symlinks are stored as links** (their target text), never followed, when
  gathered explicitly (`ivaldi gather link`). `gather .` still skips untracked
  symlinks; once tracked, a symlink is reported and re-gathered like any
  other tracked file.
- **`.gitignore` is read too.** Its rules apply after `.ivaldiignore`'s.

## Temporary Exclusion: `ivaldi skip`

`.ivaldiignore` is the committed, pattern-based mechanism — right for things
that should never be tracked by anyone. For the opposite case — a tracked
file you changed locally but don't want to seal or push right now (a
regenerated lockfile, debug or test output) — use `ivaldi skip` instead of
editing the ignore file back and forth:

- `ivaldi skip <path>` excludes the path from `gather` (bulk and explicit)
  and `gather -p`, and hides it from `status`. A skipped tracked file is
  never staged as a deletion either. Skipping a directory excludes
  everything beneath it.
- `ivaldi skip --list` shows the current set; `ivaldi unskip <path>` removes
  entries.
- The set lives in `.ivaldi/skipped` — repo-local, never committed, so it
  never reaches remotes or clones.
- Skipping a path that is **already staged** does not unstage it — run
  `ivaldi discard <path>` first if it is already gathered.
- Autoshelve still preserves a skipped file's uncommitted edits across
  timeline switches; skip only affects staging.

## Built-In Defaults

Always excluded (VCS/tool directories):
- `.git/`, `.svn/`, `.hg/`, `.fossil/`, `.claude/`

## Special Rules

- `.ivaldiignore` itself is **never** ignored
- Directory patterns enable early pruning during `scan` (skip traversal entirely)

## Usage

```rust
use ivaldi::ignore::{PatternCache, load_pattern_cache};

// From patterns
let cache = PatternCache::new(&["*.log", "build/", "**/*.tmp"]);
assert!(cache.is_ignored("error.log"));
assert!(cache.is_ignored("build/output.js"));
assert!(!cache.is_ignored("README.md"));

// Directory pruning
assert!(cache.is_dir_ignored("build"));

// From .ivaldiignore file
let cache = load_pattern_cache(work_dir);
```
