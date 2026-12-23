//! Upload to GitHub, integrating remote seals that arrived in the meantime.

use crate::git_remote::{GitRemoteError, PushReport, SmartHttpClient};
use crate::github::GitHubClient;
use crate::repo::Repo;
use crate::resolve::Collisions;

use super::{SyncError, SyncResult, sync_timeline};

/// What an [`upload`] did.
#[derive(Debug)]
pub struct UploadOutcome {
    /// The server's answer. `None` when the timeline had nothing of its own to
    /// push and was only fast-forwarded to the remote.
    pub report: Option<PushReport>,
    /// Set when remote seals had to be brought in first.
    pub integrated: Option<SyncResult>,
}

/// Push `timeline`. If the remote has seals the timeline lacks, fast-forward
/// or fuse them in exactly as `ivaldi sync` would, then push the result.
///
/// Portals whose CI commits back after every push (a version bump, say) are
/// one seal ahead each time, so refusing would make every upload fail once.
///
/// Only the checked-out timeline can be integrated, since that rewrites the
/// working directory; for any other the refusal is returned as is. The push is
/// retried once: a remote that moves again meanwhile is reported, not chased.
#[allow(clippy::too_many_arguments)]
pub fn upload(
    client: &GitHubClient,
    repo: &mut Repo,
    owner: &str,
    repo_name: &str,
    timeline: &str,
    force: bool,
    include_tags: bool,
    collisions: Collisions<'_>,
) -> Result<UploadOutcome, SyncError> {
    let http = SmartHttpClient::new(client.token());
    upload_with(
        client,
        repo,
        owner,
        repo_name,
        timeline,
        include_tags,
        collisions,
        |repo| http.push_repo(repo, owner, repo_name, timeline, force, include_tags),
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn upload_with(
    client: &GitHubClient,
    repo: &mut Repo,
    owner: &str,
    repo_name: &str,
    timeline: &str,
    include_tags: bool,
    collisions: Collisions<'_>,
    mut push: impl FnMut(&mut Repo) -> Result<PushReport, GitRemoteError>,
) -> Result<UploadOutcome, SyncError> {
    match push(repo) {
        Err(GitRemoteError::NonFastForward { .. }) if repo.current_timeline()? == timeline => {}
        done => {
            return Ok(UploadOutcome {
                report: Some(done?),
                integrated: None,
            });
        }
    }

    // Asking for the upload is the consent to integrate.
    let integrated = sync_timeline(
        client,
        repo,
        owner,
        repo_name,
        timeline,
        &mut |_, _| true,
        false,
        collisions,
    )?;
    // Local tags may still be missing on the remote after a fast-forward.
    let report = if integrated.was_fast_forward && !include_tags {
        None
    } else {
        Some(push(repo)?)
    };
    Ok(UploadOutcome {
        report,
        integrated: Some(integrated),
    })
}
