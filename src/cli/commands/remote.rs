//! Network commands: portal, auth, download, upload, scout, harvest, sync, serve, peer.

use super::*;
use crate::portal::Transport;

/// "portal 'x' not found" error naming the configured portals, so a typo is
/// fixable from the message alone.
fn portal_not_found(mgr: &PortalManager, repr: &str) -> String {
    let available: Vec<String> = match mgr.list() {
        Ok(portals) => portals.iter().map(|p| p.to_string_repr()).collect(),
        Err(_) => Vec::new(),
    };
    if available.is_empty() {
        format!(
            "portal '{repr}' not found — no portals configured. Run 'ivaldi portal add owner/repo'."
        )
    } else {
        format!(
            "portal '{repr}' not found. Configured portals: {}",
            available.join(", ")
        )
    }
}

/// Resolve which portal a remote command targets: the one named by
/// `--portal`, else the configured default (the first portal).
fn resolve_portal(mgr: &PortalManager, name: Option<&str>) -> Result<Portal, String> {
    match name {
        Some(repr) => mgr
            .get(repr)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| portal_not_found(mgr, repr)),
        None => mgr
            .get_default()
            .map_err(|e| e.to_string())?
            .ok_or("no portal configured. Run 'ivaldi portal add owner/repo'.".into()),
    }
}

/// Follow the portal's repository if it was renamed or transferred remotely,
/// updating the stored portal so the user never has to.
fn follow_portal(
    ivaldi_dir: &std::path::Path,
    portal: &mut Portal,
    client: &crate::github::GitHubClient,
    quiet: bool,
) {
    if let Some(moved) = crate::sync::refresh_portal(ivaldi_dir, portal, client)
        && !quiet
    {
        eprintln!(
            "Portal {} moved on the remote to {}; portal updated.",
            moved.from, moved.to
        );
    }
}

/// This machine's key, which peers and hubs know it by.
fn load_identity() -> Result<crate::identity::Identity, String> {
    let path =
        crate::identity::default_path().ok_or("could not resolve $HOME for ~/.ivaldi/identity")?;
    crate::identity::Identity::load_or_create(&path).map_err(|e| e.to_string())
}

pub(super) fn cmd_portal(args: PortalArgs, quiet: bool) -> Result<(), String> {
    let ctx = find_repo()?;
    let mgr = PortalManager::new(&ctx.ivaldi_dir);
    match args.command {
        PortalCommands::Add(add_args) => {
            // `hub://` and `ivaldi://` URLs make a portal directly. Other inputs go through the parse_repo_spec
            // pipeline and preserve SSH origin in base_url for transport
            // dispatch.
            let mut portal = if let Some(p) = Portal::parse(&add_args.repo) {
                if p.base_url.is_some() {
                    p
                } else {
                    let spec = parse_repo_arg(&add_args.repo)?;
                    Portal {
                        owner: spec.owner,
                        repo: spec.repo,
                        platform: spec.platform,
                        base_url: None,
                    }
                }
            } else {
                let spec = parse_repo_arg(&add_args.repo)?;
                Portal {
                    owner: spec.owner,
                    repo: spec.repo,
                    platform: spec.platform,
                    base_url: None,
                }
            };
            if add_args.gitlab {
                portal.platform = Platform::GitLab;
            }
            if let Some(url) = add_args.url {
                portal.base_url = Some(url);
            }
            let added = mgr.add(&portal).map_err(|e| e.to_string())?;
            if !quiet {
                if added {
                    println!("Added portal: {}", portal.to_string_repr());
                } else {
                    println!("Portal already configured: {}", portal.to_string_repr());
                }
            }
        }
        PortalCommands::List(list_args) => {
            let portals = mgr.list().map_err(|e| e.to_string())?;
            if list_args.json {
                let out: Vec<json::PortalJson> = portals
                    .iter()
                    .enumerate()
                    .map(|(i, p)| json::PortalJson {
                        repo: p.to_string_repr(),
                        platform: match p.platform {
                            Platform::GitHub => "github",
                            Platform::GitLab => "gitlab",
                        }
                        .to_string(),
                        url: p.base_url.clone(),
                        default: i == 0,
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
                );
            } else if portals.is_empty() {
                println!("No portals configured.");
            } else {
                println!("Configured portals:");
                for (i, p) in portals.iter().enumerate() {
                    // Report the transport, not `platform`. A peer portal
                    // carries a placeholder platform it never uses, so
                    // reading that field would label every `ivaldi://` remote
                    // "github".
                    let kind = match p.transport() {
                        crate::portal::Transport::Peer(url) if url.owner.is_some() => {
                            "hub".to_string()
                        }
                        crate::portal::Transport::Peer(_) => "ivaldi".to_string(),
                        crate::portal::Transport::Ssh(_) => "ssh".to_string(),
                        crate::portal::Transport::GenericHttps(_) => "git/https".to_string(),
                        crate::portal::Transport::Https => match p.platform {
                            Platform::GitHub => "github".to_string(),
                            Platform::GitLab => "gitlab".to_string(),
                        },
                    };
                    print!("  {} ({})", p.to_string_repr(), kind);
                    if let Some(url) = &p.base_url {
                        print!(" [{}]", url);
                    }
                    if i == 0 {
                        print!(" (default)");
                    }
                    println!();
                }
            }
        }
        PortalCommands::Remove(remove_args) => {
            let removed = mgr.remove(&remove_args.repo).map_err(|e| e.to_string())?;
            if !quiet {
                if removed {
                    println!("Removed portal: {}", remove_args.repo);
                } else {
                    println!("Portal not found: {}", remove_args.repo);
                }
            }
        }
        PortalCommands::SetDefault(sd_args) => {
            if !mgr.set_default(&sd_args.repo).map_err(|e| e.to_string())? {
                return Err(portal_not_found(&mgr, &sd_args.repo));
            }
            if !quiet {
                // Show the canonical stored casing, not the user's spelling.
                let repr = mgr
                    .get(&sd_args.repo)
                    .map_err(|e| e.to_string())?
                    .map(|p| p.to_string_repr())
                    .unwrap_or_else(|| sd_args.repo.clone());
                println!("Default portal set to: {repr}");
            }
        }
    }
    Ok(())
}

/// Try to open `url` in the user's default browser. Best-effort: returns
/// false when no opener exists, the environment is headless, or the user
/// opted out via IVALDI_NO_BROWSER. The caller still prints the URL so the
/// user can fall back to copy/paste.
pub(super) fn open_in_browser(url: &str) -> bool {
    if std::env::var_os("IVALDI_NO_BROWSER").is_some() {
        return false;
    }
    use std::process::{Command, Stdio};
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = Command::new("open");
        c.arg(url);
        c
    } else if cfg!(target_os = "windows") {
        let mut c = Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    } else {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    };
    cmd.stdout(Stdio::null())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .spawn()
        .is_ok()
}

pub(super) fn cmd_auth(args: AuthArgs) -> Result<(), String> {
    match args.command {
        AuthCommands::Login(login_args) => {
            use crate::auth::TokenStore;
            use crate::github::GitHubClient;
            use crate::gitlab;

            if login_args.gitlab {
                let host = gitlab::resolve_host(login_args.gitlab_host.as_deref());
                println!("Initiating GitLab authentication against {}...", host);
                let device_code = gitlab::request_device_code(&host).map_err(|e| e.to_string())?;
                println!(
                    "\nFirst, copy your one-time code: {}",
                    device_code.user_code
                );
                let url = device_code.browser_url();
                if open_in_browser(url) {
                    println!("Opened {} in your browser.", url);
                    println!("(If nothing opened, visit the URL above manually.)");
                } else {
                    println!("Then visit: {}", url);
                }
                println!("\nWaiting for authentication...");
                let token =
                    gitlab::poll_for_token(&host, &device_code.device_code, device_code.interval)
                        .map_err(|e| e.to_string())?;
                let store = TokenStore::new().map_err(|e| e.to_string())?;
                store
                    .save_token(Platform::GitLab, token)
                    .map_err(|e| e.to_string())?;
                println!("\nAuthentication successful!");
                return Ok(());
            }

            // PAT path: store a Personal Access Token read from stdin instead of
            // running the device flow. PATs are independent per device and are
            // immune to GitHub's 10-token-per-OAuth-app eviction, so this is the
            // most reliable option when ivaldi is used on many machines.
            if login_args.with_token {
                use std::io::BufRead;
                eprintln!(
                    "Paste a GitHub Personal Access Token (needs 'repo' scope) and press Enter:"
                );
                let mut input = String::new();
                std::io::stdin()
                    .lock()
                    .read_line(&mut input)
                    .map_err(|e| e.to_string())?;
                let pat = input.trim().to_string();
                if pat.is_empty() {
                    return Err("no token provided on stdin".into());
                }
                if GitHubClient::with_token(pat.clone()).verify_token() == Some(false) {
                    return Err(
                        "GitHub rejected that token. Check it is valid and has 'repo' scope."
                            .into(),
                    );
                }
                let token = crate::auth::Token {
                    access_token: pat,
                    token_type: "pat".to_string(),
                    scope: String::new(),
                    created_at: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0),
                };
                let store = TokenStore::new().map_err(|e| e.to_string())?;
                store
                    .save_token(Platform::GitHub, token)
                    .map_err(|e| e.to_string())?;
                println!("Stored your GitHub Personal Access Token for this device.");
                return Ok(());
            }

            // Reuse-aware: don't mint another OAuth token if a usable one
            // already resolves. Every extra token counts against GitHub's
            // 10-per-OAuth-app/scope limit and can silently evict an older
            // device, which is the root cause of the cross-device logouts.
            // `--force` skips this entirely.
            if !login_args.force {
                // If our own stored token is no longer accepted by GitHub, drop
                // it so we can fall back to gh / env / .netrc instead of piling
                // on yet another token. Only delete on a definitive rejection,
                // never on a transient network error (verify_token -> None).
                if let Some(existing) = crate::auth::resolve_auth(Platform::GitHub)
                    && existing.name == "ivaldi"
                    && GitHubClient::with_token(existing.token.clone()).verify_token()
                        == Some(false)
                    && let Ok(store) = TokenStore::new()
                {
                    let _ = store.delete_token(Platform::GitHub);
                }

                // A surviving credential (a valid ivaldi token, or a gh / env /
                // .netrc one) means there is nothing to do.
                if let Some(existing) = crate::auth::resolve_auth(Platform::GitHub) {
                    let trustworthy = existing.name != "ivaldi"
                        || GitHubClient::with_token(existing.token.clone()).verify_token()
                            != Some(false);
                    if trustworthy {
                        println!("Already authenticated with GitHub via {}.", existing.name);
                        println!("  {}", existing.description);
                        println!(
                            "Ivaldi will use this credential automatically — no new login needed."
                        );
                        println!(
                            "(Run 'ivaldi auth login --force' to mint a separate ivaldi token, or"
                        );
                        println!(
                            " 'ivaldi auth login --with-token' to paste a Personal Access Token.)"
                        );
                        return Ok(());
                    }
                }
            }

            println!("Initiating GitHub authentication...");
            let device_code = GitHubClient::request_device_code().map_err(|e| e.to_string())?;

            println!(
                "\nFirst, copy your one-time code: {}",
                device_code.user_code
            );
            if open_in_browser(&device_code.verification_uri) {
                println!("Opened {} in your browser.", device_code.verification_uri);
                println!("(If nothing opened, visit the URL above manually.)");
            } else {
                println!("Then visit: {}", device_code.verification_uri);
            }
            println!("\nWaiting for authentication...");

            let token =
                GitHubClient::poll_for_token(&device_code.device_code, device_code.interval)
                    .map_err(|e| e.to_string())?;

            let store = TokenStore::new().map_err(|e| e.to_string())?;
            store
                .save_token(Platform::GitHub, token)
                .map_err(|e| e.to_string())?;
            println!("\nAuthentication successful!");
        }
        AuthCommands::Status => {
            use crate::auth;
            for (platform, name) in &[(Platform::GitHub, "GitHub"), (Platform::GitLab, "GitLab")] {
                if let Some(method) = auth::resolve_auth(*platform) {
                    println!("{}: {}", name, method.description);
                } else {
                    println!("{}: Not authenticated", name);
                }
            }
        }
        AuthCommands::Logout(logout_args) => {
            use crate::auth::TokenStore;
            let platform = if logout_args.gitlab {
                Platform::GitLab
            } else {
                Platform::GitHub
            };
            match TokenStore::new() {
                Ok(store) => {
                    store.delete_token(platform).map_err(|e| e.to_string())?;
                    println!("Logged out successfully");
                }
                Err(e) => println!("Warning: {}", e),
            }
        }
    }
    Ok(())
}

pub(super) fn cmd_download(args: DownloadArgs, quiet: bool) -> Result<(), String> {
    use crate::github::GitHubClient;
    use crate::ssh_transport::SshTarget;
    use crate::sync;

    // `--skip-history` is "just the tip", i.e. depth 1. An explicit `--depth`
    // wins if both are given rather than silently picking one.
    let options = crate::sync::FetchOptions {
        depth: match (args.skip_history, args.depth) {
            (true, 0) => 1,
            (_, d) => d,
        },
        include_tags: args.include_tags,
    };

    // `ivaldi://host[:port][/timeline]` — peer-to-peer transport, no
    // GitHub / GitLab in the loop. The scheme may be left off when the
    // address starts with a host (`hub.example.com/atmo/main`).
    if let Some(url) = crate::p2p::PeerUrl::detect(&args.repo) {
        use crate::known_peers::TofuPolicy;
        let id = load_identity()?;
        let default_dir = url.default_dir();
        let target_dir =
            std::path::PathBuf::from(args.directory.as_deref().unwrap_or(&default_dir));
        let policy = if args.accept_new_peer {
            TofuPolicy::AcceptAll
        } else if args.strict_peer {
            TofuPolicy::StrictKnown
        } else {
            TofuPolicy::Prompt
        };
        let summary =
            crate::p2p::fetch_into_with_policy(&url, &target_dir, &id, policy).map_err(|e| {
                // Without the scheme, the address was read as Ivaldi's because
                // it starts with a host. Say so: a Git server at that host
                // needs its https:// URL instead.
                if args.repo.trim().contains("://") {
                    e.to_string()
                } else {
                    format!(
                        "{}\n  '{}' was read as {} — for a Git server, use https://{}",
                        e,
                        args.repo.trim(),
                        url.to_url(),
                        args.repo.trim()
                    )
                }
            })?;
        // A hub address is enough to come back to, so the clone is ready to
        // upload and sync.
        if url.owner.is_some()
            && let Some(portal) = Portal::parse(
                &crate::p2p::PeerUrl {
                    timeline: None,
                    ..url.clone()
                }
                .to_url(),
            )
        {
            PortalManager::new(&target_dir.join(".ivaldi"))
                .add(&portal)
                .map_err(|e| e.to_string())?;
        }
        if !quiet {
            println!("Cloned {} → {}", url.to_url(), target_dir.display());
            println!(
                "  timeline: {}, {} leaves, {} objects",
                summary.timeline, summary.leaves_imported, summary.blobs_imported
            );
        }
        return Ok(());
    }

    // Try SSH next — `git@host:owner/repo.git` and `ssh://...` go straight
    // to the SSH transport. Anything that doesn't parse as SSH falls
    // through to the existing HTTPS / GitHub flow.
    if let Some(target) = SshTarget::parse(&args.repo) {
        let default_dir = target
            .repo_path
            .trim_end_matches('/')
            .trim_end_matches(".git")
            .rsplit('/')
            .next()
            .unwrap_or("repo")
            .to_string();
        let target_dir =
            std::path::PathBuf::from(args.directory.as_deref().unwrap_or(&default_dir));
        let result =
            sync::download_ssh(&target, &target_dir, None, options).map_err(|e| e.to_string())?;
        if !quiet {
            println!(
                "Cloned {}@{}:{} → {}",
                target.user,
                target.host,
                target.repo_path,
                target_dir.display()
            );
            println!("  {} files downloaded", result.files_downloaded);
        }
        return Ok(());
    }

    // Generic Git smart-HTTP host (AUR, Gitea, cgit, self-hosted, ...).
    // GitHub/GitLab return None and keep their existing REST-aware path below.
    if let Some((base, owner, repo)) = parse_generic_git_url(&args.repo) {
        let target_dir = std::path::PathBuf::from(args.directory.as_deref().unwrap_or(&repo));
        let result = sync::download_url(&base, &owner, &repo, &target_dir, None, None, options)
            .map_err(|e| e.to_string())?;
        if !quiet {
            println!("Cloned {} → {}", base, target_dir.display());
            println!("  {} files downloaded", result.files_downloaded);
        }
        return Ok(());
    }

    let spec = parse_repo_arg(&args.repo)?;
    let target_dir = std::path::PathBuf::from(args.directory.as_deref().unwrap_or(&spec.repo));
    let branch = spec.branch_hint.as_deref();

    let is_gitlab = args.gitlab || spec.platform == Platform::GitLab;
    let host = resolve_download_host(args.url.as_deref(), is_gitlab);

    let result = match &host {
        // GitHub keeps its own path: the REST-aware client also carries the
        // stored GitHub credential.
        None => {
            let client = GitHubClient::new();
            sync::download(
                &client,
                &spec.owner,
                &spec.repo,
                &target_dir,
                branch,
                options,
            )
        }
        Some(host) => {
            let base = format!("{}/{}/{}.git", host, spec.owner, spec.repo);
            let token = download_token(host, is_gitlab);
            sync::download_url(
                &base,
                &spec.owner,
                &spec.repo,
                &target_dir,
                token.as_deref(),
                branch,
                options,
            )
        }
    }
    .map_err(|e| e.to_string())?;

    if !quiet {
        match &host {
            Some(host) => println!(
                "Cloned {}/{}/{} → {}",
                host,
                spec.owner,
                spec.repo,
                target_dir.display()
            ),
            None => println!(
                "Cloned {}/{} → {}",
                spec.owner,
                spec.repo,
                target_dir.display()
            ),
        }
        println!("  {} files downloaded", result.files_downloaded);
    }
    Ok(())
}

/// Which host serves a `download`, or `None` for GitHub (whose REST-aware
/// client path also carries the stored GitHub credential).
///
/// `--url` wins, then GitLab — either `--gitlab` or a gitlab.com argument —
/// resolved through `IVALDI_GITLAB_HOST` exactly like `auth login --gitlab`.
/// Before this, a `https://gitlab.com/owner/repo` argument parsed as GitLab
/// and was then downloaded from github.com: a silently wrong repository, not
/// just an ignored flag.
fn resolve_download_host(url: Option<&str>, is_gitlab: bool) -> Option<String> {
    match (url, is_gitlab) {
        (Some(url), _) => Some(url.trim_end_matches('/').to_string()),
        (None, true) => Some(crate::gitlab::resolve_host(None)),
        (None, false) => None,
    }
}

/// Credential for a non-GitHub download host.
///
/// `generic_git_token` already offers the stored GitLab credential to the
/// configured GitLab host. `--gitlab --url https://gitlab.example.com` is the
/// one case it can't see: the user named a self-hosted instance on the command
/// line rather than through `IVALDI_GITLAB_HOST`, and said outright that it is
/// GitLab, so honour that.
fn download_token(host: &str, is_gitlab: bool) -> Option<String> {
    let http_host = crate::portal::http_host(host).unwrap_or_default();
    crate::auth::generic_git_token(&http_host).or_else(|| {
        if !is_gitlab {
            return None;
        }
        crate::auth::TokenStore::new()
            .and_then(|store| store.load_token(Platform::GitLab))
            .ok()
            .flatten()
            .map(|token| token.access_token)
    })
}

/// Parse a generic Git smart-HTTP URL into `(base_url, owner, repo)`.
///
/// Returns `None` for non-URLs (bare `owner/repo` shorthand) and for
/// github.com/gitlab.com, which keep their platform-specific download path.
/// The base URL is returned verbatim (trailing slash trimmed); owner/repo are
/// display/portal labels derived from the path (host stands in for owner when
/// the path is a single segment, e.g. AUR's `/yay.git`).
pub(super) fn parse_generic_git_url(raw: &str) -> Option<(String, String, String)> {
    let raw = raw.trim();
    let after = raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("http://"))?;
    let (host, path) = after.split_once('/')?;
    if host.eq_ignore_ascii_case("github.com") || host.eq_ignore_ascii_case("gitlab.com") {
        return None;
    }
    let path_clean = path.trim_end_matches('/');
    let path_clean = path_clean.strip_suffix(".git").unwrap_or(path_clean);
    let segs: Vec<&str> = path_clean.split('/').filter(|s| !s.is_empty()).collect();
    let (owner, repo) = match segs.as_slice() {
        [] => return None,
        [one] => (host.to_string(), (*one).to_string()),
        many => (
            many[many.len() - 2].to_string(),
            many[many.len() - 1].to_string(),
        ),
    };
    Some((raw.trim_end_matches('/').to_string(), owner, repo))
}

/// Tell the user about tags a push deliberately left alone. Always printed,
/// never gated on `-v`: a tag they asked to push that didn't go is the
/// outcome most likely to be mistaken for success.
fn report_skipped_tags(report: &crate::git_remote::PushReport) {
    for skipped in &report.skipped_tags {
        eprintln!("  {} not pushed: {}", color::bold_yellow("~~"), skipped);
    }
}

/// The error for incoming seals that collide with local ones when there is
/// nobody to ask.
fn unattended_collisions(files: &[String]) -> String {
    let mut lines = vec![format!(
        "{} file(s) changed both here and on the remote in ways that collide, and \
         there is no terminal to ask which to keep:",
        files.len()
    )];
    lines.extend(files.iter().map(|f| format!("  {f}")));
    lines.push(
        "\nNothing was integrated. Choose how to settle them:\n  \
         ivaldi sync --prefer mine|theirs|both   settle every collision that way\n  \
         ivaldi sync --markers                   write conflict markers, resolve by hand\n  \
         ivaldi sync                             from a terminal, to be asked one at a time"
            .to_string(),
    );
    lines.join("\n")
}

pub(super) fn cmd_upload(args: UploadArgs, quiet: bool) -> Result<(), String> {
    use crate::github::GitHubClient;
    use crate::portal::Transport;
    use crate::sync;

    let mut repo = open_repo()?;

    let client = GitHubClient::new();
    let portal_mgr = PortalManager::new(&repo.ivaldi_dir);
    let mut portal = resolve_portal(&portal_mgr, args.portal.as_deref())?;
    follow_portal(&repo.ivaldi_dir, &mut portal, &client, quiet);

    // SSH push — bypass the GitHub auth check entirely.
    if let Transport::Ssh(target) = portal.transport() {
        let timeline = args
            .branch
            .clone()
            .unwrap_or_else(|| repo.current_timeline().unwrap_or_else(|_| "main".into()));
        if args.force {
            print!(
                "WARNING: Force push will OVERWRITE remote history! Type 'force push' to confirm: "
            );
            std::io::stdout().flush().map_err(|e| e.to_string())?;
            let mut input = String::new();
            std::io::stdin()
                .read_line(&mut input)
                .map_err(|e| e.to_string())?;
            if input.trim() != "force push" {
                println!("Aborted.");
                return Ok(());
            }
        }
        let report = crate::ssh_transport::SshClient::new(target)
            .push_repo(&mut repo, &timeline, args.force, args.tags)
            .map_err(|e| e.to_string())?;

        if !report.unpack_ok {
            return Err(format!(
                "remote rejected pack: {}",
                report.unpack_error.unwrap_or_else(|| "unknown".into())
            ));
        }
        let mut had_failure = false;
        report_skipped_tags(&report);
        for r in &report.refs {
            match &r.error {
                Some(reason) => {
                    println!("  {} REJECTED: {}", r.name, reason);
                    had_failure = true;
                }
                None => {
                    if !quiet {
                        println!("  {} updated", r.name);
                    }
                }
            }
        }
        if had_failure {
            return Err("one or more refs were rejected".into());
        }
        if !quiet {
            println!("Pushed timeline '{}' over SSH.", timeline);
        }
        return Ok(());
    }

    // Peer-to-peer push — branch out before the GitHub auth check.
    if let Transport::Peer(peer_url) = portal.transport() {
        use crate::known_peers::TofuPolicy;

        let id = load_identity()?;
        let timeline = args
            .branch
            .clone()
            .unwrap_or_else(|| repo.current_timeline().unwrap_or_else(|_| "main".into()));
        if peer_url.is_hosted() {
            if args.force {
                return Err(
                    "a hub only ever moves a timeline forward, so --force does not apply. \
                     Upload without it: seals you are missing are brought in first."
                        .into(),
                );
            }
            if args.tags {
                eprintln!("warning: tags are not sent to a hub yet; only the timeline is uploaded");
            }
            return upload_to_hub(&peer_url, &id, &mut repo, &portal, &timeline, quiet);
        }
        let summary = crate::p2p::push_to(&peer_url, &mut repo, &id, &timeline, TofuPolicy::Prompt)
            .map_err(|e| e.to_string())?;
        if !quiet {
            println!(
                "Pushed timeline '{}' to ivaldi://{}:{}",
                timeline, peer_url.host, peer_url.port
            );
            println!(
                "  landed as: {} ({} leaves, {} objects)",
                summary.landed_as, summary.leaves_sent, summary.objects_sent
            );
        }
        return Ok(());
    }

    // Generic Git smart-HTTP host (AUR, Gitea, cgit, self-hosted). Push
    // straight to the portal's URL; auth resolves per-host (env / .netrc).
    if let Transport::GenericHttps(base_url) = portal.transport() {
        let host = crate::portal::http_host(&base_url).unwrap_or_default();
        let token = crate::auth::generic_git_token(&host);

        if args.force {
            print!(
                "WARNING: Force push will OVERWRITE remote history! Type 'force push' to confirm: "
            );
            std::io::stdout().flush().map_err(|e| e.to_string())?;
            let mut input = String::new();
            std::io::stdin()
                .read_line(&mut input)
                .map_err(|e| e.to_string())?;
            if input.trim() != "force push" {
                println!("Aborted.");
                return Ok(());
            }
        }

        let timeline = args
            .branch
            .clone()
            .unwrap_or_else(|| repo.current_timeline().unwrap_or_else(|_| "main".into()));

        let report = crate::git_remote::SmartHttpClient::new(token.as_deref())
            .push_repo_url(&mut repo, &base_url, &timeline, args.force, args.tags)
            .map_err(|e| e.to_string())?;

        if !report.unpack_ok {
            return Err(format!(
                "remote rejected pack: {}",
                report.unpack_error.unwrap_or_else(|| "unknown".into())
            ));
        }
        let mut had_failure = false;
        report_skipped_tags(&report);
        for r in &report.refs {
            match &r.error {
                Some(reason) => {
                    println!("  {} REJECTED: {}", r.name, reason);
                    had_failure = true;
                }
                None => {
                    if !quiet {
                        println!("  {} updated", r.name);
                    }
                }
            }
        }
        if had_failure {
            return Err("one or more refs were rejected".into());
        }
        if !quiet {
            println!("Uploaded timeline '{}' to {}.", timeline, base_url);
        }
        return Ok(());
    }

    if !client.is_authenticated() {
        return Err("not authenticated. Run 'ivaldi auth login' or set GITHUB_TOKEN.".into());
    }

    if args.force {
        print!("WARNING: Force push will OVERWRITE remote history! Type 'force push' to confirm: ");
        std::io::stdout().flush().map_err(|e| e.to_string())?;
        let mut input = String::new();
        std::io::stdin()
            .read_line(&mut input)
            .map_err(|e| e.to_string())?;
        if input.trim() != "force push" {
            println!("Aborted.");
            return Ok(());
        }
    }

    // Push the timeline as a single packfile over smart-HTTP
    // `git-receive-pack` (one request), instead of the old per-object REST
    // upload that fired hundreds of requests and tripped GitHub's rate limit.
    let timeline = args
        .branch
        .clone()
        .unwrap_or_else(|| repo.current_timeline().unwrap_or_else(|_| "main".into()));

    let mut resolver = make_resolver(None);
    let collisions = match resolver.as_deref_mut() {
        Some(resolver) => sync::Collisions::Ask(resolver),
        None => sync::Collisions::Refuse,
    };
    let outcome = sync::upload(
        &client,
        &mut repo,
        &portal.owner,
        &portal.repo,
        &timeline,
        args.force,
        args.tags,
        collisions,
    )
    .map_err(|e| match e {
        sync::SyncError::Collisions(files) => format!(
            "{}\n\nThen run 'ivaldi upload' again.",
            unattended_collisions(&files)
        ),
        // A push error reads the same whichever transport raised it.
        sync::SyncError::GitRemote(e) => e.to_string(),
        e => e.to_string(),
    })?;

    if let Some(integrated) = outcome.integrated.filter(|r| !r.no_changes && !quiet) {
        report_integrated(&integrated, &timeline);
    }
    let Some(report) = outcome.report else {
        if !quiet {
            println!("Timeline '{timeline}' has no seals of its own to push.");
        }
        return Ok(());
    };

    if !report.unpack_ok {
        return Err(format!(
            "remote rejected pack: {}",
            report.unpack_error.unwrap_or_else(|| "unknown".into())
        ));
    }
    let mut had_failure = false;
    report_skipped_tags(&report);
    for r in &report.refs {
        match &r.error {
            Some(reason) => {
                println!("  {} REJECTED: {}", r.name, reason);
                had_failure = true;
            }
            None => {
                if !quiet {
                    println!("  {} updated", r.name);
                }
            }
        }
    }
    if had_failure {
        return Err("one or more refs were rejected".into());
    }
    if !quiet {
        println!(
            "Uploaded timeline '{}' to {}/{}.",
            timeline, portal.owner, portal.repo
        );
    }
    Ok(())
}

fn upload_to_hub(
    url: &crate::p2p::PeerUrl,
    identity: &crate::identity::Identity,
    repo: &mut crate::repo::Repo,
    portal: &Portal,
    timeline: &str,
    quiet: bool,
) -> Result<(), String> {
    use crate::sync::hub::{self, Landed};

    let mut resolver = make_resolver(None);
    let collisions = match resolver.as_deref_mut() {
        Some(resolver) => crate::sync::Collisions::Ask(resolver),
        None => crate::sync::Collisions::Refuse,
    };
    let remote = hub::Remote {
        url,
        identity,
        tofu: crate::known_peers::TofuPolicy::Prompt,
    };
    let outcome = hub::upload(&remote, repo, timeline, collisions).map_err(|e| match e {
        crate::sync::SyncError::Collisions(files) => format!(
            "{}\n\nThen run 'ivaldi upload' again.",
            unattended_collisions(&files)
        ),
        e => e.to_string(),
    })?;

    if let Some(integrated) = outcome.integrated.as_ref().filter(|_| !quiet) {
        report_integrated(integrated, timeline);
    }
    let name = portal.to_string_repr();
    match outcome.landed {
        // Not gated on `quiet`: the hub's timeline is not where the user
        // asked for it to be.
        Landed::Waiting => println!(
            "Uploaded to {name}, but its '{timeline}' has not moved: the hub is holding the \
             push to be fused there."
        ),
        _ if quiet => {}
        Landed::NothingToPush => println!("Nothing to push: {name} already has '{timeline}'."),
        Landed::OnTimeline | Landed::Unconfirmed => {
            println!("Uploaded timeline '{timeline}' to {name}.");
            if let Some(pushed) = &outcome.pushed {
                println!(
                    "  {} seals, {} objects",
                    pushed.leaves_sent, pushed.objects_sent
                );
            }
        }
    }
    Ok(())
}

fn report_integrated(integrated: &crate::sync::SyncResult, timeline: &str) {
    println!(
        "The remote had new seals; {} '{}' ({} file(s) updated).",
        if integrated.was_fused {
            "fused them into"
        } else {
            "fast-forwarded"
        },
        timeline,
        integrated.added.len() + integrated.modified.len() + integrated.deleted.len()
    );
}

pub(super) fn cmd_scout(_args: ScoutArgs) -> Result<(), String> {
    use crate::github::GitHubClient;
    use crate::sync;

    let repo = open_repo()?;
    let client = GitHubClient::new();
    let portal_mgr = PortalManager::new(&repo.ivaldi_dir);
    let mut portal = portal_mgr
        .get_default()
        .map_err(|e| e.to_string())?
        .ok_or("no portal configured. Run 'ivaldi portal add owner/repo'.")?;
    follow_portal(&repo.ivaldi_dir, &mut portal, &client, false);

    let branches = match portal.transport() {
        Transport::Peer(url) => sync::hub::scout(
            &sync::hub::Remote {
                url: &url,
                identity: &load_identity()?,
                tofu: crate::known_peers::TofuPolicy::Prompt,
            },
            &repo,
        ),
        _ => sync::scout_with_status(&client, &repo, &portal),
    }
    .map_err(|e| e.to_string())?;

    println!("Remote timelines available:");
    for branch in &branches {
        let status = match branch.state {
            sync::RemoteTimelineState::NotDownloaded => "not downloaded",
            sync::RemoteTimelineState::UpToDate => "local, up to date",
            sync::RemoteTimelineState::OutOfSync => "local, out of sync",
            sync::RemoteTimelineState::LocalOnly => "local, no remote mapping",
        };
        println!("  {} [{}]", branch.name, status);
    }
    println!("\nUse 'ivaldi harvest <name>' to download");
    Ok(())
}

pub(super) fn cmd_harvest(args: HarvestArgs, quiet: bool) -> Result<(), String> {
    use crate::github::GitHubClient;
    use crate::sync;

    let mut repo = open_repo()?;
    let client = GitHubClient::new();
    let portal_mgr = PortalManager::new(&repo.ivaldi_dir);
    let mut portal = portal_mgr
        .get_default()
        .map_err(|e| e.to_string())?
        .ok_or("no portal configured. Run 'ivaldi portal add owner/repo'.")?;
    follow_portal(&repo.ivaldi_dir, &mut portal, &client, quiet);

    if args.timelines.is_empty() {
        // List available and prompt
        let branches = match portal.transport() {
            Transport::Peer(url) => sync::hub::Remote {
                url: &url,
                identity: &load_identity()?,
                tofu: crate::known_peers::TofuPolicy::Prompt,
            }
            .timelines(),
            _ => sync::scout(&client, &portal),
        }
        .map_err(|e| e.to_string())?;
        println!("Available remote timelines:");
        for b in &branches {
            println!("  {}", b);
        }
        println!("\nSpecify timelines to harvest: ivaldi harvest <name> [<name>...]");
        return Ok(());
    }

    let harvested = match portal.transport() {
        Transport::Peer(url) => sync::hub::harvest(
            &sync::hub::Remote {
                url: &url,
                identity: &load_identity()?,
                tofu: crate::known_peers::TofuPolicy::Prompt,
            },
            &mut repo,
            &args.timelines,
        ),
        _ => sync::harvest(&client, &mut repo, &portal, &args.timelines),
    }
    .map_err(|e| e.to_string())?;

    let current = repo.current_timeline().map_err(|e| e.to_string())?;
    for sync::Harvested {
        timeline,
        parked_on,
    } in &harvested
    {
        // Not gated on `quiet`: the harvested seals are not on the timeline
        // the user asked for until they act on this.
        if let Some(parked) = parked_on {
            println!(
                "Timeline '{timeline}' has seals the remote does not, so it was left as it is. \
                 The remote seals are on '{parked}'."
            );
            let switch = if *timeline == current {
                String::new()
            } else {
                format!("ivaldi timeline switch {timeline}, then ")
            };
            println!("  To bring them together: {switch}ivaldi fuse {parked}");
        } else if !quiet {
            println!("Harvested timeline: {timeline}");
        }
    }
    Ok(())
}

pub(super) fn cmd_sync(args: SyncArgs, quiet: bool) -> Result<(), String> {
    use crate::github::GitHubClient;
    use crate::sync;

    let mut repo = open_repo()?;
    let current = repo.current_timeline().map_err(|e| e.to_string())?;
    let timeline = args.timeline.unwrap_or_else(|| current.clone());
    if timeline != current {
        return Err(format!("switch to timeline '{timeline}' before syncing it"));
    }
    if sync::finish_interrupted_checkout(&repo).map_err(|e| e.to_string())? {
        if !quiet {
            println!(
                "Finished updating the working directory for '{}'.",
                color::timeline(&timeline)
            );
        }
        return Ok(());
    }

    let client = GitHubClient::new();
    let portal_mgr = PortalManager::new(&repo.ivaldi_dir);
    let mut portal = resolve_portal(&portal_mgr, args.portal.as_deref())?;
    follow_portal(&repo.ivaldi_dir, &mut portal, &client, quiet);

    if !quiet {
        println!(
            "Syncing timeline '{}' with {}/{}...\n",
            color::timeline(&timeline),
            portal.owner,
            portal.repo
        );
        if args.force {
            println!(
                "{}",
                color::yellow("--force: uncommitted changes will be overwritten")
            );
        }
    }

    // Consent-first: the sync fetches and reports what's incoming, then asks
    // before integrating anything. `--yes` (or a piped stdin with --yes)
    // skips the prompt; non-interactive without --yes declines safely.
    let mut consent = |incoming: usize, local: usize| -> bool {
        if args.yes {
            return true;
        }
        let what = if local == 0 {
            format!(
                "{} incoming seal(s) would fast-forward '{}'",
                incoming, timeline
            )
        } else {
            format!(
                "{} incoming seal(s) would fuse with {} local seal(s) on '{}'",
                incoming, local, timeline
            )
        };
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() {
            eprintln!(
                "{}. Refusing to integrate without confirmation in a non-interactive \
                 session — rerun with 'ivaldi sync --yes'.",
                what
            );
            return false;
        }
        eprint!("{}. Pull them in? [y/N] ", what);
        use std::io::Write;
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() {
            return false;
        }
        matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    };

    let prefer = args
        .prefer
        .as_deref()
        .map(str::parse::<crate::resolve::Prefer>)
        .transpose()?;
    let mut resolver = make_resolver(prefer);
    let collisions = match resolver.as_deref_mut() {
        _ if args.markers => sync::Collisions::Markers,
        Some(resolver) => sync::Collisions::Ask(resolver),
        None => sync::Collisions::Refuse,
    };

    let synced = match portal.transport() {
        Transport::Peer(url) => sync::hub::sync(
            &sync::hub::Remote {
                url: &url,
                identity: &load_identity()?,
                tofu: crate::known_peers::TofuPolicy::Prompt,
            },
            &mut repo,
            &timeline,
            &mut consent,
            args.force,
            collisions,
        ),
        _ => sync::sync_timeline(
            &client,
            &mut repo,
            &portal.owner,
            &portal.repo,
            &timeline,
            &mut consent,
            args.force,
            collisions,
        ),
    };
    let result = match synced {
        Ok(result) => result,
        // Backing out of the questions is a clean outcome too.
        Err(sync::SyncError::Cancelled) => {
            println!(
                "Sync cancelled — nothing was integrated and timeline '{}' is unchanged.",
                color::bold(&timeline)
            );
            return Ok(());
        }
        Err(sync::SyncError::Collisions(files)) => {
            return Err(unattended_collisions(&files));
        }
        // Declining is a clean outcome, not a failure: nothing was mutated.
        Err(sync::SyncError::Declined) => {
            println!(
                "Sync declined — timeline '{}' is unchanged. Run 'ivaldi sync' again when ready.",
                color::bold(&timeline)
            );
            return Ok(());
        }
        Err(e) => return Err(e.to_string()),
    };

    if result.no_changes {
        println!(
            "{} Timeline '{}' is already up to date",
            color::green("✓"),
            color::bold(&timeline)
        );
        return Ok(());
    }

    // A conflicted sync integrated nothing: the remote seals are downloaded,
    // the merge is recorded as in-progress, and the timeline head has not
    // moved. Saying "synced" here is how a half-done merge turns into an
    // upload that keeps getting rejected.
    if !result.conflicts.is_empty() {
        let source = repo
            .load_merge_state()
            .ok()
            .flatten()
            .map(|s| s.source_timeline)
            .unwrap_or_else(|| format!("__sync_{timeline}"));
        println!(
            "{} Merge conflicts — nothing was integrated:\n",
            color::red("!!")
        );
        for f in &result.conflicts {
            println!("  {} {}", color::red("CONFLICT"), f);
        }
        println!(
            "\nThe remote seals are downloaded and timeline '{}' is unchanged. \
             Conflicted files now hold both sides between conflict markers.",
            color::bold(&timeline)
        );
        println!("\nTo finish the merge:");
        println!("  edit the files above, then 'ivaldi fuse --continue'");
        println!("  or 'ivaldi fuse --strategy=theirs {source}' to take the remote wholesale");
        println!("  or 'ivaldi fuse --abort' (or 'ivaldi oops') to drop the merge");
        return Err(format!(
            "{} conflicted file(s) — merge not completed",
            result.conflicts.len()
        ));
    }

    for f in &result.added {
        println!("{} {}", color::green("++"), f);
    }
    for f in &result.modified {
        println!("{} {}", color::green("++"), f);
    }
    for f in &result.deleted {
        println!("{} {}", color::red("--"), f);
    }

    let total = result.added.len() + result.modified.len() + result.deleted.len();
    println!(
        "\n{} Synced {} file(s) from remote",
        color::green("✓"),
        total
    );
    if !result.added.is_empty() {
        println!("  Added: {}", color::green(&result.added.len().to_string()));
    }
    if !result.modified.is_empty() {
        println!(
            "  Modified: {}",
            color::blue(&result.modified.len().to_string())
        );
    }
    if !result.deleted.is_empty() {
        println!(
            "  Deleted: {}",
            color::red(&result.deleted.len().to_string())
        );
    }

    Ok(())
}

pub(super) fn cmd_serve(args: ServeArgs, _quiet: bool) -> Result<(), String> {
    use crate::identity;
    use crate::p2p;

    let ctx = find_repo()?;

    let id_path =
        identity::default_path().ok_or("could not resolve $HOME for ~/.ivaldi/identity")?;
    let id = identity::Identity::load_or_create(&id_path).map_err(|e| e.to_string())?;
    let peer_store_path = ctx.ivaldi_dir.join("authorized_peers");
    p2p::serve(&args.bind, ctx.work_dir.clone(), &id, peer_store_path)
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub(super) fn cmd_peer(args: PeerArgs, _quiet: bool) -> Result<(), String> {
    use crate::identity;
    use crate::peers::{PeerStore, decode_pubkey};

    match args.command {
        PeerCommands::Whoami => {
            let id_path =
                identity::default_path().ok_or("could not resolve $HOME for ~/.ivaldi/identity")?;
            let id = identity::Identity::load_or_create(&id_path).map_err(|e| e.to_string())?;
            println!("{}", id.pubkey_hex());
            Ok(())
        }
        PeerCommands::Trust(t) => {
            let ctx = find_repo()?;
            let pubkey = decode_pubkey(&t.pubkey)?;
            let store = PeerStore::repo_local(&ctx.ivaldi_dir);
            store
                .trust(pubkey, t.name.as_deref())
                .map_err(|e| e.to_string())?;
            println!(
                "Trusted peer {}{}",
                t.pubkey,
                t.name
                    .as_ref()
                    .map(|n| format!(" ({})", n))
                    .unwrap_or_default()
            );
            Ok(())
        }
        PeerCommands::List => {
            let ctx = find_repo()?;
            let store = PeerStore::repo_local(&ctx.ivaldi_dir);
            let entries = store.list().map_err(|e| e.to_string())?;
            if entries.is_empty() {
                println!("(no trusted peers)");
            } else {
                for e in entries {
                    let key = e.pubkey_hex();
                    match e.name {
                        Some(n) => println!("{}  {}", key, n),
                        None => println!("{}", key),
                    }
                }
            }
            Ok(())
        }
        PeerCommands::Forget(f) => {
            let ctx = find_repo()?;
            let store = PeerStore::repo_local(&ctx.ivaldi_dir);
            match store.forget(&f.prefix).map_err(|e| e.to_string())? {
                Some(removed) => {
                    println!("Forgot {}", removed.pubkey_hex());
                    Ok(())
                }
                None => Err(format!("no trusted peer matches '{}'", f.prefix)),
            }
        }
        PeerCommands::Known(known) => {
            use crate::known_peers::{KnownPeers, fingerprint};
            let store = KnownPeers::default_for_user()
                .ok_or("could not resolve $HOME for ~/.ivaldi/known_peers")?;
            match known.command {
                PeerKnownCommands::List => {
                    let entries = store.list().map_err(|e| e.to_string())?;
                    if entries.is_empty() {
                        println!("(no known peers)");
                    } else {
                        for (key, pk) in entries {
                            println!("{}  {}", key, fingerprint(&pk));
                        }
                    }
                    Ok(())
                }
                PeerKnownCommands::Forget(f) => {
                    let (host, port) = match f.host.rsplit_once(':') {
                        Some((h, p)) => match p.parse::<u16>() {
                            Ok(n) => (h.to_string(), n),
                            Err(_) => (f.host.clone(), crate::p2p::DEFAULT_PORT),
                        },
                        None => (f.host.clone(), crate::p2p::DEFAULT_PORT),
                    };
                    let removed = store.forget(&host, port).map_err(|e| e.to_string())?;
                    if removed {
                        println!("Forgot {}:{}", host, port);
                        Ok(())
                    } else {
                        Err(format!("no known peer at {}:{}", host, port))
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_host_is_none_for_github_and_set_for_gitlab() {
        assert_eq!(resolve_download_host(None, false), None);
        // `--gitlab`, or a gitlab.com argument, must leave the GitHub path.
        assert!(resolve_download_host(None, true).is_some());
    }

    #[test]
    fn explicit_url_wins_and_loses_its_trailing_slash() {
        assert_eq!(
            resolve_download_host(Some("https://git.example.com/"), false).as_deref(),
            Some("https://git.example.com")
        );
        // Even alongside --gitlab: the user named the instance.
        assert_eq!(
            resolve_download_host(Some("https://gitlab.example.com"), true).as_deref(),
            Some("https://gitlab.example.com")
        );
    }

    #[test]
    fn stored_gitlab_token_is_not_offered_to_an_arbitrary_url_host() {
        // A bare `--url` host is not GitLab, so only the generic resolver
        // applies — a stored GitLab credential must never reach it.
        assert_eq!(
            download_token("https://evil.example.com", false),
            crate::auth::generic_git_token("evil.example.com")
        );
    }
}
