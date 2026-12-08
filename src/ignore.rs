//! Ignore pattern matching for Ivaldi VCS.
//!
//! Loads patterns from `.ivaldiignore` files and provides efficient matching
//! via `PatternCache`. Used by workspace scanning and `gather` operations.
//!
//! Pattern syntax:
//! - `*.log` — glob match on basename
//! - `build/` — directory match (trailing slash)
//! - `**/*.tmp` — recursive glob match
//! - `node_modules` — literal match
//! - Lines starting with `#` are comments
//! - Empty lines are ignored
//!
//! `.ivaldiignore` itself is NEVER ignored.

use std::fs;
use std::path::Path;

/// Built-in ignore patterns always applied.
pub const DEFAULT_PATTERNS: &[&str] = &[".git/", ".svn/", ".hg/", ".fossil/", ".claude/"];

/// Auto-excluded files for security (always ignored regardless of .ivaldiignore).
pub const SECURITY_PATTERNS: &[&str] = &[".env", ".env.*", ".venv", ".venv/"];

/// One ignore rule, in file order. Git semantics where they are cheap to
/// keep: the last matching rule wins, `!` re-includes, a leading `/` anchors
/// the pattern to the root, and a trailing `/` matches directories only.
struct Rule {
    kind: RuleKind,
    negated: bool,
    anchored: bool,
    dir_only: bool,
}

enum RuleKind {
    Literal(String),
    Glob(String),
    /// `prefix**suffix`: anything under `prefix` whose basename matches `suffix`.
    DoubleStar(String, String),
}

impl Rule {
    fn parse(raw: &str) -> Option<Self> {
        let (negated, rest) = match raw.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, raw),
        };
        let (anchored, rest) = match rest.strip_prefix('/') {
            Some(rest) => (true, rest),
            None => (false, rest),
        };
        let (dir_only, pattern) = match rest.strip_suffix('/') {
            Some(rest) => (true, rest),
            None => (false, rest),
        };
        if pattern.is_empty() {
            return None;
        }
        // As in git, a slash anywhere but the end anchors the pattern.
        let anchored = anchored || pattern.contains('/');
        let kind = if let Some((prefix, suffix)) = pattern.split_once("**") {
            RuleKind::DoubleStar(
                prefix.trim_start_matches('/').to_string(),
                suffix.trim_start_matches('/').to_string(),
            )
        } else if pattern.contains(['*', '?', '[']) {
            RuleKind::Glob(pattern.to_string())
        } else {
            RuleKind::Literal(pattern.to_string())
        };
        Some(Self {
            kind,
            negated,
            anchored,
            dir_only,
        })
    }

    /// Whether this rule names `path` itself. `is_dir` is `None` when the
    /// caller doesn't know the entry's type; directory-only rules then match.
    fn matches(&self, path: &str, is_dir: Option<bool>) -> bool {
        if self.dir_only && is_dir == Some(false) {
            return false;
        }
        let basename = path_basename(path);
        match (&self.kind, self.anchored) {
            (RuleKind::Literal(p), true) => path == p,
            (RuleKind::Literal(p), false) => path == p || basename == p,
            // Anchored: whole path, `*` never crossing a `/`.
            (RuleKind::Glob(p), true) => segments_match(p, path),
            (RuleKind::Glob(p), false) => glob_match(p, basename),
            // `suffix` may span segments (`**/obj/*.o`): try every tail of
            // the path below `prefix`, the basename being the last.
            (RuleKind::DoubleStar(prefix, suffix), _) => {
                let Some(rest) = path.strip_prefix(prefix.as_str()) else {
                    return false;
                };
                suffix.is_empty()
                    || std::iter::once(rest)
                        .chain(rest.match_indices('/').map(|(i, _)| &rest[i + 1..]))
                        .any(|tail| segments_match(suffix, tail))
            }
        }
    }
}

/// Pre-compiled ignore rules.
pub struct PatternCache {
    rules: Vec<Rule>,
}

impl PatternCache {
    /// Create a new cache from patterns in file order (later ones win).
    pub fn new(patterns: &[&str]) -> Self {
        Self {
            rules: patterns.iter().filter_map(|p| Rule::parse(p)).collect(),
        }
    }

    /// Create a cache from owned string patterns.
    pub fn from_strings(patterns: &[String]) -> Self {
        let refs: Vec<&str> = patterns.iter().map(|s| s.as_str()).collect();
        Self::new(&refs)
    }

    /// The last matching rule's verdict for `path` itself: `Some(true)`
    /// excluded, `Some(false)` re-included, `None` no rule names it.
    fn verdict(&self, path: &str, is_dir: Option<bool>) -> Option<bool> {
        self.rules
            .iter()
            .rev()
            .find(|rule| rule.matches(path, is_dir))
            .map(|rule| !rule.negated)
    }

    /// Excluded by the rules: some parent directory is (nothing under an
    /// excluded directory can be re-included, as in git), or the path is.
    fn excluded(&self, path: &str, is_dir: Option<bool>) -> bool {
        let mut end = 0;
        while let Some(slash) = path[end..].find('/') {
            end += slash;
            if self.verdict(&path[..end], Some(true)) == Some(true) {
                return true;
            }
            end += 1;
        }
        self.verdict(path, is_dir) == Some(true)
    }

    /// Dotfile and security policy, which no rule overrides.
    fn policy(path: &str) -> Option<bool> {
        let basename = path_basename(path);
        if basename == ".ivaldiignore" {
            Some(false)
        } else if basename.starts_with('.') || is_security_blocked(path) {
            Some(true)
        } else {
            None
        }
    }

    /// Check if a file path should be ignored.
    /// `.ivaldiignore` itself is never ignored.
    pub fn is_ignored(&self, path: &str) -> bool {
        Self::policy(path).unwrap_or_else(|| self.excluded(path, None))
    }

    /// Check if a directory should be pruned from scanning entirely.
    pub fn is_dir_ignored(&self, dir_path: &str) -> bool {
        security_dir(dir_path) || self.excluded(dir_path, Some(true))
    }

    /// [`Self::is_ignored`] for a file reached by a walk that has already
    /// pruned every excluded parent: only the file's own rules are checked.
    pub(crate) fn is_walked_file_ignored(&self, path: &str) -> bool {
        Self::policy(path).unwrap_or_else(|| self.verdict(path, Some(false)) == Some(true))
    }

    /// Excluded by the ignore rules alone (parents included), without the
    /// dotfile and security policy.
    pub(crate) fn rules_exclude(&self, path: &str, is_dir: bool) -> bool {
        self.excluded(path, Some(is_dir))
    }

    /// [`Self::is_dir_ignored`] for a directory reached by such a walk.
    pub(crate) fn is_walked_dir_ignored(&self, dir_path: &str) -> bool {
        security_dir(dir_path) || self.verdict(dir_path, Some(true)) == Some(true)
    }
}

/// A security-blocked directory (`.venv`), pruned whatever the rules say.
fn security_dir(dir_path: &str) -> bool {
    let basename = path_basename(dir_path);
    SECURITY_PATTERNS.iter().any(|sec| {
        sec.strip_suffix('/')
            .is_some_and(|dir| dir_path == dir || basename == dir)
    })
}

/// Load patterns from a `.ivaldiignore` file.
pub fn load_patterns(work_dir: &Path) -> Vec<String> {
    read_patterns(&work_dir.join(".ivaldiignore"))
}

/// Non-comment, non-blank lines of an ignore file; empty when it is absent.
fn read_patterns(ignore_file: &Path) -> Vec<String> {
    let content = match fs::read_to_string(ignore_file) {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };

    content
        .lines()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| line.to_string())
        .collect()
}

/// Load a complete pattern cache: default patterns + .ivaldiignore +
/// .gitignore + security patterns, then the `.ivaldiignore` and
/// `.gitignore` files of every directory the root rules don't exclude.
///
/// `.gitignore` is honored because repositories imported at format 4 keep it
/// under its own name (see `git_remote::imported_entry_name`). Rules apply in
/// order, `.ivaldiignore` first, so a `.gitignore` rule can override it, and
/// a nested file's rules come after its ancestors', so the deeper file wins.
pub fn load_pattern_cache(work_dir: &Path) -> PatternCache {
    let mut all: Vec<String> = DEFAULT_PATTERNS.iter().map(|s| s.to_string()).collect();
    all.extend(load_patterns(work_dir));
    all.extend(read_patterns(&work_dir.join(".gitignore")));
    let root = PatternCache::from_strings(&all);
    collect_nested(work_dir, "", &root, &mut all);
    PatternCache::from_strings(&all)
}

// ponytail: one extra directory walk per load; switch to a lazily filled
// per-directory cache if it shows up in profiles on very large trees.
fn collect_nested(dir: &Path, rel: &str, root: &PatternCache, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut subdirs: Vec<(String, std::path::PathBuf)> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let sub = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            (sub, e.path())
        })
        .filter(|(sub, _)| !is_reserved(sub) && !root.is_walked_dir_ignored(sub))
        .collect();
    // Directory order from the OS is arbitrary; rule order must not be.
    subdirs.sort();
    for (sub, path) in subdirs {
        for file in [".ivaldiignore", ".gitignore"] {
            out.extend(
                read_patterns(&path.join(file))
                    .iter()
                    .map(|p| rebase(&sub, p)),
            );
        }
        collect_nested(&path, &sub, root, out);
    }
}

/// A rule read from `dir/.ivaldiignore`, rewritten relative to the root:
/// a pattern with a slash is anchored at `dir`, one without matches at any
/// depth below it.
fn rebase(dir: &str, raw: &str) -> String {
    let (bang, p) = match raw.strip_prefix('!') {
        Some(p) => ("!", p),
        None => ("", raw),
    };
    if p.trim_end_matches('/').contains('/') {
        format!("{bang}/{dir}/{}", p.trim_start_matches('/'))
    } else {
        format!("{bang}{dir}/**/{p}")
    }
}

/// Check if a path matches a security-blocked pattern (`.env`, `.env.*`, `.venv`).
/// This is a standalone check usable without a `PatternCache` instance.
pub fn is_security_blocked(path: &str) -> bool {
    if is_reserved(path) {
        return true;
    }
    let basename = path_basename(path);
    for &sec_pattern in SECURITY_PATTERNS {
        if sec_pattern.contains('*') || sec_pattern.contains('?') {
            if glob_match(sec_pattern, basename) {
                return true;
            }
        } else if sec_pattern.ends_with('/') {
            let dir = sec_pattern.trim_end_matches('/');
            if path == dir || path.starts_with(&format!("{}/", dir)) || basename == dir {
                return true;
            }
        } else if basename == sec_pattern || path == sec_pattern {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Whether `path` lies under a repository's own metadata: a `.ivaldi` or
/// `.git` component, in any case (case-insensitive filesystems). Such paths
/// are never tracked, and never written, read or removed in a working tree.
pub fn is_reserved(path: &str) -> bool {
    path.split('/')
        .any(|c| c.eq_ignore_ascii_case(".ivaldi") || c.eq_ignore_ascii_case(".git"))
}

fn path_basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// `pattern` and `path` have the same number of segments and each segment
/// glob-matches, so `*` never crosses a `/`.
fn segments_match(pattern: &str, path: &str) -> bool {
    pattern.split('/').count() == path.split('/').count()
        && pattern
            .split('/')
            .zip(path.split('/'))
            .all(|(p, s)| glob_match(p, s))
}

/// Simple glob matching supporting `*`, `?`, and `[...]` character classes.
fn glob_match(pattern: &str, text: &str) -> bool {
    glob_match_impl(pattern.as_bytes(), text.as_bytes())
}

fn glob_match_impl(pattern: &[u8], text: &[u8]) -> bool {
    let mut pi = 0;
    let mut ti = 0;
    let mut star_pi = usize::MAX;
    let mut star_ti = 0;

    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == b'?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == b'*' {
            star_pi = pi;
            star_ti = ti;
            pi += 1;
        } else if pi < pattern.len() && pattern[pi] == b'[' {
            // Character class
            if let Some((matched, end)) = match_char_class(&pattern[pi..], text[ti]) {
                if matched {
                    pi += end;
                    ti += 1;
                } else if star_pi != usize::MAX {
                    pi = star_pi + 1;
                    star_ti += 1;
                    ti = star_ti;
                } else {
                    return false;
                }
            } else if star_pi != usize::MAX {
                pi = star_pi + 1;
                star_ti += 1;
                ti = star_ti;
            } else {
                return false;
            }
        } else if star_pi != usize::MAX {
            pi = star_pi + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < pattern.len() && pattern[pi] == b'*' {
        pi += 1;
    }

    pi == pattern.len()
}

/// Match a character class `[...]`. Returns (matched, bytes_consumed) or None if invalid.
fn match_char_class(pattern: &[u8], ch: u8) -> Option<(bool, usize)> {
    if pattern.is_empty() || pattern[0] != b'[' {
        return None;
    }

    let mut i = 1;
    let negate = i < pattern.len() && pattern[i] == b'!';
    if negate {
        i += 1;
    }

    let mut matched = false;
    while i < pattern.len() && pattern[i] != b']' {
        if i + 2 < pattern.len() && pattern[i + 1] == b'-' {
            if ch >= pattern[i] && ch <= pattern[i + 2] {
                matched = true;
            }
            i += 3;
        } else {
            if ch == pattern[i] {
                matched = true;
            }
            i += 1;
        }
    }

    if i >= pattern.len() {
        return None; // No closing ]
    }

    if negate {
        matched = !matched;
    }

    Some((matched, i + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_match() {
        let cache = PatternCache::new(&["Thumbs.db", ".DS_Store"]);
        assert!(cache.is_ignored("Thumbs.db"));
        assert!(cache.is_ignored(".DS_Store"));
        assert!(!cache.is_ignored("README.md"));
    }

    #[test]
    fn dir_pattern() {
        let cache = PatternCache::new(&["node_modules/", "build/"]);
        assert!(cache.is_ignored("node_modules"));
        assert!(cache.is_ignored("node_modules/package.json"));
        assert!(cache.is_ignored("build/output.js"));
        assert!(!cache.is_ignored("builder.js"));
    }

    #[test]
    fn glob_star() {
        let cache = PatternCache::new(&["*.log", "*.tmp"]);
        assert!(cache.is_ignored("error.log"));
        assert!(cache.is_ignored("debug.tmp"));
        assert!(cache.is_ignored("src/debug.log"));
        assert!(!cache.is_ignored("log.txt"));
    }

    #[test]
    fn glob_question() {
        let cache = PatternCache::new(&["test?.txt"]);
        assert!(cache.is_ignored("test1.txt"));
        assert!(cache.is_ignored("testA.txt"));
        assert!(!cache.is_ignored("test12.txt"));
    }

    #[test]
    fn double_star() {
        let cache = PatternCache::new(&["**/*.tmp"]);
        assert!(cache.is_ignored("file.tmp"));
        assert!(cache.is_ignored("src/file.tmp"));
        assert!(cache.is_ignored("a/b/c/file.tmp"));
        assert!(!cache.is_ignored("file.log"));
    }

    #[test]
    fn double_star_with_prefix() {
        let cache = PatternCache::new(&["test/**"]);
        assert!(cache.is_ignored("test/file.txt"));
        assert!(cache.is_ignored("test/sub/file.txt"));
        assert!(!cache.is_ignored("src/file.txt"));
    }

    #[test]
    fn ivaldiignore_never_ignored() {
        let cache = PatternCache::new(&[".*", ".ivaldiignore"]);
        assert!(!cache.is_ignored(".ivaldiignore"));
        assert!(!cache.is_ignored("src/.ivaldiignore"));
    }

    #[test]
    fn security_auto_excluded() {
        let cache = PatternCache::new(&[]);
        assert!(cache.is_ignored(".env"));
        assert!(cache.is_ignored(".env.local"));
        assert!(cache.is_ignored(".env.production"));
        assert!(cache.is_ignored(".venv"));
        assert!(cache.is_ignored(".venv/lib/python3/site-packages"));
    }

    #[test]
    fn default_patterns() {
        let cache = PatternCache::new(DEFAULT_PATTERNS);
        assert!(cache.is_ignored(".git/config"));
        assert!(cache.is_ignored(".svn/entries"));
    }

    #[test]
    fn dir_ignored_for_pruning() {
        let cache = PatternCache::new(&["node_modules/", "dist/"]);
        assert!(cache.is_dir_ignored("node_modules"));
        assert!(cache.is_dir_ignored("dist"));
        assert!(!cache.is_dir_ignored("src"));
    }

    #[test]
    fn load_patterns_from_file() {
        let dir = tempfile::tempdir().unwrap();
        let ignore_path = dir.path().join(".ivaldiignore");
        fs::write(&ignore_path, "# Comment\n\n*.log\nbuild/\nnode_modules/\n").unwrap();

        let patterns = load_patterns(dir.path());
        assert_eq!(patterns, vec!["*.log", "build/", "node_modules/"]);
    }

    #[test]
    fn leading_slash_patterns_match() {
        let cache = PatternCache::new(&["/target", "/build/", "/*.log"]);
        assert!(cache.is_ignored("target"));
        assert!(cache.is_dir_ignored("target"));
        assert!(cache.is_dir_ignored("build"));
        assert!(cache.is_ignored("build/out.o"));
        assert!(cache.is_ignored("debug.log"));
        assert!(!cache.is_ignored("src/main.rs"));
    }

    #[test]
    fn gitignore_is_honored_with_negations() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(".gitignore"),
            "node_modules/\n*.tmp\n!keep.tmp\n",
        )
        .unwrap();
        let cache = load_pattern_cache(dir.path());
        assert!(cache.is_dir_ignored("node_modules"));
        assert!(cache.is_ignored("x.tmp"));
        assert!(!cache.is_ignored("keep.tmp"), "a later ! re-includes");
        assert!(!cache.is_ignored("src/lib.rs"));
    }

    #[test]
    fn anchored_patterns_match_only_at_the_root() {
        let cache = PatternCache::new(&["/vendor", "/*.log"]);
        assert!(cache.is_dir_ignored("vendor"));
        assert!(cache.is_ignored("vendor/lib.rs"));
        assert!(!cache.is_dir_ignored("pkg/vendor"));
        assert!(!cache.is_ignored("pkg/vendor/patch.rs"));
        assert!(cache.is_ignored("debug.log"));
        assert!(
            !cache.is_ignored("logs/debug.log"),
            "anchored * stays in one segment"
        );
    }

    #[test]
    fn whitelist_ignore_file_keeps_only_what_it_reincludes() {
        let cache = PatternCache::new(&["/*", "!/src/", "!/Cargo.toml"]);
        assert!(cache.is_ignored("README.md"));
        assert!(cache.is_dir_ignored("target"));
        assert!(!cache.is_ignored("Cargo.toml"));
        assert!(!cache.is_dir_ignored("src"));
        assert!(!cache.is_ignored("src/main.rs"));
        // Walk-style checks agree once parents are known to be included.
        assert!(!cache.is_walked_dir_ignored("src"));
        assert!(!cache.is_walked_file_ignored("src/main.rs"));
        assert!(cache.is_walked_file_ignored("README.md"));
    }

    #[test]
    fn nothing_under_an_excluded_directory_is_reincluded() {
        let cache = PatternCache::new(&["build/", "!build/keep.txt"]);
        assert!(
            cache.is_ignored("build/keep.txt"),
            "as in git: the parent is excluded"
        );
        assert!(cache.is_ignored("a/build/out.o"));
        let later_wins = PatternCache::new(&["*.log", "!important.log", "important.log"]);
        assert!(later_wins.is_ignored("important.log"));
    }

    #[test]
    fn repository_metadata_is_reserved_at_any_depth_and_case() {
        for path in [
            ".ivaldi/HEAD",
            ".IVALDI/FORMAT",
            ".git/config",
            "sub/.Git/x",
            ".git",
        ] {
            assert!(is_reserved(path), "{path}");
            assert!(is_security_blocked(path), "{path}");
        }
        for path in [
            ".github/workflows/ci.yml",
            ".gitignore",
            ".gitattributes",
            "ivaldi/x",
        ] {
            assert!(!is_reserved(path), "{path}");
        }
    }

    #[test]
    fn a_middle_slash_anchors_and_star_stays_in_its_segment() {
        let cache = PatternCache::new(&["src/*.md", "docs/api"]);
        assert!(cache.is_ignored("src/notes.md"));
        assert!(!cache.is_ignored("src/gen/deep.md"), "* crossed a /");
        assert!(!cache.is_ignored("lib/src/notes.md"), "not anchored");
        assert!(cache.is_dir_ignored("docs/api"));
        assert!(!cache.is_dir_ignored("x/docs/api"));
    }

    #[test]
    fn double_star_suffix_may_span_segments() {
        let cache = PatternCache::new(&["**/obj/*.o", "a/**/b/c.txt"]);
        assert!(cache.is_ignored("obj/x.o"));
        assert!(cache.is_ignored("build/obj/x.o"));
        assert!(cache.is_ignored("deep/build/obj/x.o"));
        assert!(!cache.is_ignored("build/obj/sub/x.o"));
        assert!(!cache.is_ignored("build/x.o"));
        assert!(cache.is_ignored("a/b/c.txt"));
        assert!(cache.is_ignored("a/x/y/b/c.txt"));
        assert!(!cache.is_ignored("z/a/b/c.txt"));
    }

    #[test]
    fn nested_ignore_files_apply_below_their_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src/gen")).unwrap();
        fs::create_dir_all(root.join("lib/gen")).unwrap();
        fs::create_dir_all(root.join("vendor/pkg")).unwrap();
        fs::write(root.join(".ivaldiignore"), "*.log\nvendor/\n").unwrap();
        fs::write(
            root.join("src/.ivaldiignore"),
            "gen/\n/top.txt\n!keep.log\n",
        )
        .unwrap();
        fs::write(root.join("lib/.gitignore"), "*.tmp\n").unwrap();
        // Inside an excluded directory: never consulted.
        fs::write(root.join("vendor/pkg/.ivaldiignore"), "!*.log\n").unwrap();

        let cache = load_pattern_cache(root);
        assert!(cache.is_dir_ignored("src/gen"));
        assert!(cache.is_dir_ignored("src/a/gen"), "unslashed: any depth");
        assert!(!cache.is_dir_ignored("lib/gen"), "only below src/");
        assert!(cache.is_ignored("src/top.txt"));
        assert!(
            !cache.is_ignored("src/a/top.txt"),
            "slashed: anchored at src/"
        );
        assert!(cache.is_ignored("src/x.log"), "root rules still apply");
        assert!(!cache.is_ignored("src/keep.log"), "deeper file wins");
        assert!(cache.is_ignored("keep.log"), "negation scoped to src/");
        assert!(cache.is_ignored("lib/a.tmp"));
        assert!(!cache.is_ignored("a.tmp"));
        assert!(cache.is_ignored("vendor/pkg/x.log"));
    }

    #[test]
    fn rules_exclude_ignores_the_dotfile_policy() {
        let cache = PatternCache::new(&[".DS_Store", "*.log"]);
        assert!(cache.rules_exclude(".DS_Store", false));
        assert!(!cache.rules_exclude(".npmrc", false));
        assert!(cache.rules_exclude("a/b.log", false));
    }

    #[test]
    fn load_patterns_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let patterns = load_patterns(dir.path());
        assert!(patterns.is_empty());
    }

    #[test]
    fn load_pattern_cache_includes_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let cache = load_pattern_cache(dir.path());
        // Default patterns should work
        assert!(cache.is_dir_ignored(".git"));
    }

    #[test]
    fn glob_character_class() {
        let cache = PatternCache::new(&["file[0-9].txt"]);
        assert!(cache.is_ignored("file3.txt"));
        assert!(cache.is_ignored("file9.txt"));
        assert!(!cache.is_ignored("fileA.txt"));
    }

    #[test]
    fn dotfiles_auto_excluded() {
        let cache = PatternCache::new(&[]);
        assert!(cache.is_ignored(".npmrc"));
        assert!(cache.is_ignored(".prettierrc"));
        assert!(cache.is_ignored(".gitignore"));
        assert!(cache.is_ignored("src/.hidden"));
        assert!(!cache.is_ignored("visible.txt"));
    }

    #[test]
    fn ivaldiignore_not_excluded() {
        let cache = PatternCache::new(&[]);
        assert!(!cache.is_ignored(".ivaldiignore"));
    }

    #[test]
    fn security_blocked_standalone() {
        assert!(is_security_blocked(".env"));
        assert!(is_security_blocked(".env.local"));
        assert!(is_security_blocked(".env.production"));
        assert!(is_security_blocked(".venv"));
        assert!(is_security_blocked("subdir/.env"));
    }

    #[test]
    fn security_blocked_non_env() {
        assert!(!is_security_blocked(".prettierrc"));
        assert!(!is_security_blocked(".npmrc"));
        assert!(!is_security_blocked("README.md"));
    }

    #[test]
    fn combined_patterns() {
        let cache =
            PatternCache::new(&["*.log", "build/", "node_modules/", ".DS_Store", "**/*.bak"]);
        assert!(cache.is_ignored("error.log"));
        assert!(cache.is_ignored("build/output.js"));
        assert!(cache.is_ignored("node_modules/express/index.js"));
        assert!(cache.is_ignored(".DS_Store"));
        assert!(cache.is_ignored("src/old.bak"));
        assert!(!cache.is_ignored("README.md"));
    }
}
