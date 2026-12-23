//! Scout, harvest, sync and upload over Ivaldi's own protocol.
//!
//! The remote is a hub (`hub://address/owner/repo`) or a peer's
//! `ivaldi serve` (`ivaldi://address`). Both serve seals as they are, so
//! nothing here translates history: a remote seal, once landed, is a local
//! seal, and comparing the two sides is a walk over the local history.
//!
//! What a push does differs. A peer files it under `peers/<you>/` for its
//! owner to fuse. A hub moves the timeline the push names, but only forward,
//! so [`upload`] first brings in whatever the hub has that is missing here.

use std::collections::BTreeSet;

use crate::identity::Identity;
use crate::known_peers::TofuPolicy;
use crate::p2p::{Fetched, PeerUrl, PushSummary, Session};
use crate::repo::Repo;

use super::timeline_sync::{
    self, Incoming, SyncResult, finish_interrupted_checkout, native_tip, recover_interrupted_sync,
    up_to_date_result,
};
use super::{
    Collisions, Harvested, RemoteTimelineInfo, RemoteTimelineState, SyncError, land_branch,
};

/// A remote, and how this machine introduces itself to it.
pub struct Remote<'a> {
    pub url: &'a PeerUrl,
    pub identity: &'a Identity,
    /// What to do the first time this remote's key is seen.
    pub tofu: TofuPolicy,
}

impl Remote<'_> {
    fn connect(&self) -> Result<Session, SyncError> {
        Ok(Session::connect(self.url, self.identity, self.tofu)?)
    }

    /// Timelines the remote offers, by name.
    pub fn timelines(&self) -> Result<Vec<String>, SyncError> {
        Ok(self.connect()?.timelines()?)
    }

    /// Names the repository without the timeline the address may pin.
    fn label(&self) -> String {
        PeerUrl {
            timeline: None,
            ..self.url.clone()
        }
        .to_url()
    }
}

/// Remote timelines and how each compares with the local one of that name.
///
/// A remote running an Ivaldi that cannot list seals can only be compared by
/// downloading it, so there every local timeline is reported as `LocalOnly`.
pub fn scout(remote: &Remote<'_>, repo: &Repo) -> Result<Vec<RemoteTimelineInfo>, SyncError> {
    let mut session = remote.connect()?;
    let mut found = Vec::new();
    for name in session.timelines()? {
        let state = match repo.get_timeline_head(&name)? {
            None => RemoteTimelineState::NotDownloaded,
            Some(_) if !session.lists_seals() => RemoteTimelineState::LocalOnly,
            Some(head) if session.find_tip(repo, &name)? == Some(head) => {
                RemoteTimelineState::UpToDate
            }
            Some(_) => RemoteTimelineState::OutOfSync,
        };
        found.push(RemoteTimelineInfo {
            name,
            remote_sha: String::new(),
            state,
        });
    }
    Ok(found)
}

/// Bring remote timelines in. As [`super::harvest`], a local timeline only
/// ever moves forward, and a diverged one is parked beside it.
pub fn harvest(
    remote: &Remote<'_>,
    repo: &mut Repo,
    names: &[String],
) -> Result<Vec<Harvested>, SyncError> {
    let mut session = remote.connect()?;
    let available = session.timelines()?;
    if let Some(missing) = names.iter().find(|n| !available.contains(n)) {
        return Err(no_such_timeline(missing));
    }
    let mut harvested = Vec::new();
    for name in names {
        eprintln!("Harvesting timeline '{name}'...");
        let (fetched, parked_on) = land_branch(repo, name, |repo, onto| {
            let fetched = session.fetch(repo, name, onto)?;
            let tip = native_tip(&fetched.remote_tip);
            Ok((fetched, tip))
        })?;
        eprintln!(
            "  {} new seals ({} already present)",
            fetched.seals_landed, fetched.seals_known
        );
        harvested.push(Harvested {
            timeline: name.clone(),
            parked_on,
        });
    }
    Ok(harvested)
}

/// Bring the checked-out timeline up to date with the remote's. The rules are
/// those of [`super::sync_timeline`].
pub fn sync(
    remote: &Remote<'_>,
    repo: &mut Repo,
    timeline: &str,
    consent: &mut dyn FnMut(usize, usize) -> bool,
    force: bool,
    collisions: Collisions<'_>,
) -> Result<SyncResult, SyncError> {
    if repo.current_timeline()? != timeline {
        return Err(SyncError::Other(format!(
            "switch to timeline '{timeline}' before syncing it"
        )));
    }
    recover_interrupted_sync(repo)?;
    if finish_interrupted_checkout(repo)? {
        return Ok(up_to_date_result());
    }
    let fetched = fetch_tip(remote, repo, timeline)?.0;
    let fetched = fetched.ok_or_else(|| no_such_timeline(timeline))?;
    integrate(remote, repo, timeline, &fetched, consent, force, collisions)
}

/// How an [`upload`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Landed {
    /// The remote's timeline already had every local seal.
    NothingToPush,
    /// Confirmed: the remote's timeline is now at the local tip.
    OnTimeline,
    /// The remote kept the push but its timeline has not moved to it.
    Waiting,
    /// The remote took the push; it is too old to be asked cheaply where its
    /// timeline ended up.
    Unconfirmed,
}

#[derive(Debug)]
pub struct HubUpload {
    /// Remote seals that were brought in first, if there were any.
    pub integrated: Option<SyncResult>,
    pub pushed: Option<PushSummary>,
    pub landed: Landed,
}

/// Rounds of catching up with other people's pushes before giving up.
const UPLOAD_ATTEMPTS: usize = 3;

/// Push `timeline` to a hub, first fast-forwarding or fusing in any seals the
/// hub has that are missing here.
///
/// Asking for the upload is the consent to integrate. Only the checked-out
/// timeline can be integrated into, since a fuse needs its files.
pub fn upload(
    remote: &Remote<'_>,
    repo: &mut Repo,
    timeline: &str,
    mut collisions: Collisions<'_>,
) -> Result<HubUpload, SyncError> {
    if repo.current_timeline()? == timeline {
        recover_interrupted_sync(repo)?;
        finish_interrupted_checkout(repo)?;
    }
    let mut integrated = None;
    let mut pushed: Option<PushSummary> = None;
    let mut attempt = 0;
    loop {
        let local = repo
            .get_timeline_head(timeline)?
            .ok_or_else(|| SyncError::Other(format!("timeline '{timeline}' has no seals yet")))?;
        let (fetched, can_confirm) = fetch_tip(remote, repo, timeline)?;
        let remote_is_behind = match &fetched {
            None => true,
            Some(f) => repo.is_ancestor(f.tip, local)?,
        };
        let has_all = matches!(&fetched, Some(f) if f.tip == local);
        if has_all || (remote_is_behind && pushed.is_some()) || attempt == UPLOAD_ATTEMPTS {
            let landed = match (&pushed, has_all) {
                (None, _) => Landed::NothingToPush,
                (Some(_), true) => Landed::OnTimeline,
                (Some(_), false) => Landed::Waiting,
            };
            return Ok(HubUpload {
                integrated,
                pushed,
                landed,
            });
        }
        attempt += 1;

        if let Some(fetched) = fetched.filter(|_| !remote_is_behind) {
            if repo.current_timeline()? != timeline {
                return Err(SyncError::Other(format!(
                    "the remote's '{timeline}' has seals you do not have. Switch to it with \
                     'ivaldi timeline switch {timeline}' and upload again to bring them together"
                )));
            }
            let result = integrate(
                remote,
                repo,
                timeline,
                &fetched,
                &mut |_, _| true,
                false,
                reborrow(&mut collisions),
            )?;
            let fast_forwarded = result.was_fast_forward;
            integrated = Some(result);
            if fast_forwarded {
                // The local side had nothing of its own.
                continue;
            }
        }

        pushed = Some(crate::p2p::push_to(
            remote.url,
            repo,
            remote.identity,
            timeline,
            remote.tofu,
        )?);
        if !can_confirm {
            return Ok(HubUpload {
                integrated,
                pushed,
                landed: Landed::Unconfirmed,
            });
        }
        // Go round again: the hub files a push first and moves the timeline
        // after, and someone else may have got there in between.
    }
}

fn reborrow<'a>(collisions: &'a mut Collisions<'_>) -> Collisions<'a> {
    match collisions {
        Collisions::Ask(resolver) => Collisions::Ask(&mut **resolver),
        Collisions::Refuse => Collisions::Refuse,
        Collisions::Park => Collisions::Park,
        Collisions::Markers => Collisions::Markers,
    }
}

fn no_such_timeline(name: &str) -> SyncError {
    SyncError::Other(format!("remote timeline '{name}' not found"))
}

/// Land the remote's seals for `timeline` without moving any local timeline.
/// `None` when the remote has no such timeline. The flag says whether asking
/// again would be cheap.
///
/// The connection is closed on return: a host holds the repository for as long
/// as one is open, and what follows may wait on a person.
fn fetch_tip(
    remote: &Remote<'_>,
    repo: &mut Repo,
    timeline: &str,
) -> Result<(Option<Fetched>, bool), SyncError> {
    let mut session = remote.connect()?;
    let cheap = session.lists_seals();
    if !session.timelines()?.iter().any(|n| n == timeline) {
        return Ok((None, cheap));
    }
    if !cheap {
        eprintln!("This remote runs an older Ivaldi, so its whole history is being transferred.");
    }
    let scratch = timeline_sync::allocate_temp_timeline(repo, timeline)?;
    let fetched = session.fetch(repo, timeline, &scratch);
    timeline_sync::cleanup_temp_timeline(repo, &scratch);
    Ok((Some(fetched?), cheap))
}

fn integrate(
    remote: &Remote<'_>,
    repo: &mut Repo,
    timeline: &str,
    fetched: &Fetched,
    consent: &mut dyn FnMut(usize, usize) -> bool,
    force: bool,
    collisions: Collisions<'_>,
) -> Result<SyncResult, SyncError> {
    let local = repo.get_timeline_head(timeline)?;
    let ours = seals_reachable(repo, local)?;
    if ours.contains(&fetched.tip) {
        return Ok(up_to_date_result());
    }
    let theirs = seals_reachable(repo, Some(fetched.tip))?;
    let common_ancestor = match local {
        Some(head) => repo.merge_base(head, fetched.tip)?,
        None => None,
    };
    let tip = fetched.tip;
    timeline_sync::integrate(
        repo,
        Incoming {
            timeline,
            remote: &remote.label(),
            remote_tip: &native_tip(&fetched.remote_tip),
            common_ancestor,
            remote_seals: theirs.difference(&ours).count(),
            local_seals: ours.difference(&theirs).count(),
        },
        |repo, onto| Ok(repo.set_timeline_head(onto, tip)?),
        consent,
        force,
        collisions,
    )
}

fn seals_reachable(repo: &Repo, head: Option<u64>) -> Result<BTreeSet<u64>, SyncError> {
    let mut seen = BTreeSet::new();
    let mut queue: Vec<u64> = head.into_iter().collect();
    while let Some(idx) = queue.pop() {
        if seen.insert(idx)
            && let Some(leaf) = repo.get_leaf(idx)?
        {
            queue.extend(leaf.all_parents());
        }
    }
    Ok(seen)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::fsmerkle::{Entry, FsStore, MODE_FILE, NodeKind};
    use crate::p2p::{Channel, Message, MessageChannel, P2pError, serve_connection};

    /// Counts the objects the server sends.
    struct Tap<'a> {
        chan: &'a mut Channel,
        objects_sent: &'a AtomicUsize,
    }

    impl MessageChannel for Tap<'_> {
        fn send(&mut self, msg: &Message) -> Result<(), P2pError> {
            if let Message::Bundle { blobs, .. } = msg {
                self.objects_sent.fetch_add(blobs.len(), Ordering::SeqCst);
            }
            self.chan.send(msg)
        }
        fn recv(&mut self) -> Result<Message, P2pError> {
            self.chan.recv()
        }
    }

    /// A hub holding one repository, `raven/atmo`. Pushes land the way
    /// IvaldiHub lands them: filed by the protocol, then the named timeline is
    /// moved forward once the connection ends.
    struct Hub {
        dir: tempfile::TempDir,
        repo: Arc<Mutex<Repo>>,
        url: PeerUrl,
        objects_sent: Arc<AtomicUsize>,
        promotes: Arc<AtomicBool>,
    }

    fn forged() -> (tempfile::TempDir, Repo) {
        let dir = tempfile::tempdir().unwrap();
        crate::forge::forge(dir.path()).unwrap();
        let repo = Repo::open(dir.path()).unwrap();
        (dir, repo)
    }

    fn hub() -> Hub {
        let (dir, repo) = forged();
        let repo = Arc::new(Mutex::new(repo));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = PeerUrl::parse(&format!(
            "hub://127.0.0.1:{}/raven/atmo",
            listener.local_addr().unwrap().port()
        ))
        .unwrap();
        let objects_sent = Arc::new(AtomicUsize::new(0));
        let promotes = Arc::new(AtomicBool::new(true));
        let (served, sent, moves) = (repo.clone(), objects_sent.clone(), promotes.clone());
        let identity = Identity::generate().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let Ok(mut chan) = Channel::accept(stream, &identity) else {
                    continue;
                };
                if (chan.remote_owner.as_str(), chan.remote_repo.as_str()) != ("raven", "atmo") {
                    let _ = chan.send(&Message::Error {
                        message: "no such repository".into(),
                    });
                    // Let the client read that before the socket closes.
                    let _ = chan.recv();
                    continue;
                }
                let mut repo = served.lock().unwrap();
                let mut tap = Tap {
                    chan: &mut chan,
                    objects_sent: &sent,
                };
                let _ = serve_connection(&mut repo, &mut tap, "me");
                if !moves.load(Ordering::SeqCst) {
                    continue;
                }
                for (name, tip) in repo.list_timelines().unwrap() {
                    let Some(timeline) = name.strip_prefix("peers/me/") else {
                        continue;
                    };
                    let forward = match repo.get_timeline_head(timeline).unwrap() {
                        Some(head) => repo.is_ancestor(head, tip).unwrap(),
                        None => true,
                    };
                    if forward {
                        repo.set_timeline_head(timeline, tip).unwrap();
                    }
                }
            }
        });
        Hub {
            dir,
            repo,
            url,
            objects_sent,
            promotes,
        }
    }

    /// Seal exactly `files` on the current timeline, leaving them on disk.
    fn seal(repo: &mut Repo, files: &[(&str, &str)], message: &str) -> u64 {
        let tree = {
            let store = FsStore::new(&repo.cas);
            let mut entries = Vec::new();
            for (name, text) in files {
                std::fs::write(repo.work_dir.join(name), text).unwrap();
                entries.push(Entry {
                    name: name.to_string(),
                    mode: MODE_FILE,
                    kind: NodeKind::Blob,
                    hash: store.put_blob(text.as_bytes()).unwrap().0,
                });
            }
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            store.put_tree(entries).unwrap()
        };
        repo.commit(tree, "t <t@x>", message).unwrap().index
    }

    fn read(dir: &Path, name: &str) -> String {
        std::fs::read_to_string(dir.join(name)).unwrap()
    }

    fn head(repo: &Repo) -> u64 {
        repo.get_timeline_head("main").unwrap().unwrap()
    }

    /// Run `f` as a client of `hub`, with the known-peers file kept out of
    /// the developer's home directory.
    fn as_client<R>(hub: &Hub, f: impl FnOnce(&Remote<'_>) -> R) -> R {
        let identity = Identity::generate().unwrap();
        crate::p2p::with_isolated_known_peers(|| {
            f(&Remote {
                url: &hub.url,
                identity: &identity,
                tofu: TofuPolicy::AcceptAll,
            })
        })
    }

    fn clone_of(hub: &Hub, remote: &Remote<'_>) -> (tempfile::TempDir, Repo) {
        let dir = tempfile::tempdir().unwrap();
        crate::p2p::fetch_into_with_policy(&hub.url, dir.path(), remote.identity, remote.tofu)
            .unwrap();
        let repo = Repo::open(dir.path()).unwrap();
        (dir, repo)
    }

    #[test]
    fn first_upload_creates_the_timeline_and_a_repeat_has_nothing_to_push() {
        let hub = hub();
        let (_dir, mut repo) = forged();
        seal(&mut repo, &[("a.txt", "one")], "one");
        as_client(&hub, |remote| {
            let first = upload(remote, &mut repo, "main", Collisions::Refuse).unwrap();
            assert_eq!(first.landed, Landed::OnTimeline);
            assert!(first.integrated.is_none());
            let again = upload(remote, &mut repo, "main", Collisions::Refuse).unwrap();
            assert_eq!(again.landed, Landed::NothingToPush);
            assert!(again.pushed.is_none());
        });
        assert!(
            hub.repo
                .lock()
                .unwrap()
                .get_timeline_head("main")
                .unwrap()
                .is_some()
        );
    }

    /// The bug that prompted all this, against a hub: someone else pushed, and
    /// the upload must still go through on the first attempt, losing nothing.
    #[test]
    fn upload_fuses_what_the_hub_has_and_lands_in_one_go() {
        let hub = hub();
        seal(&mut hub.repo.lock().unwrap(), &[("a.txt", "one")], "base");
        as_client(&hub, |remote| {
            let (dir, mut repo) = clone_of(&hub, remote);
            let theirs = [("a.txt", "one"), ("hub.txt", "theirs")];
            seal(&mut hub.repo.lock().unwrap(), &theirs, "on the hub");
            let mine = seal(&mut repo, &[("a.txt", "one"), ("me.txt", "mine")], "mine");

            let done = upload(remote, &mut repo, "main", Collisions::Refuse).unwrap();

            assert_eq!(done.landed, Landed::OnTimeline);
            assert!(done.integrated.unwrap().was_fused);
            assert!(repo.is_ancestor(mine, head(&repo)).unwrap());
            assert_eq!(read(dir.path(), "hub.txt"), "theirs");
            assert_eq!(read(dir.path(), "me.txt"), "mine");
        });
        let served = hub.repo.lock().unwrap();
        let messages: Vec<String> = seals_reachable(&served, Some(head(&served)))
            .unwrap()
            .into_iter()
            .map(|idx| served.get_leaf(idx).unwrap().unwrap().message)
            .collect();
        assert_eq!(messages.len(), 4, "{messages:?}");
        assert!(messages.contains(&"on the hub".to_string()));
        assert!(messages.contains(&"mine".to_string()));
    }

    #[test]
    fn colliding_upload_changes_nothing_on_either_side() {
        let hub = hub();
        seal(&mut hub.repo.lock().unwrap(), &[("a.txt", "one\n")], "base");
        as_client(&hub, |remote| {
            let (dir, mut repo) = clone_of(&hub, remote);
            let on_hub = seal(&mut hub.repo.lock().unwrap(), &[("a.txt", "hub\n")], "hub");
            let mine = seal(&mut repo, &[("a.txt", "mine\n")], "mine");

            let err = upload(remote, &mut repo, "main", Collisions::Refuse).unwrap_err();

            assert!(matches!(err, SyncError::Collisions(_)), "{err}");
            assert_eq!(head(&repo), mine);
            assert_eq!(read(dir.path(), "a.txt"), "mine\n");
            assert_eq!(repo.list_timelines().unwrap().len(), 1, "no scratch left");
            assert_eq!(head(&hub.repo.lock().unwrap()), on_hub);
        });
    }

    #[test]
    fn a_push_the_hub_does_not_move_its_timeline_to_is_reported_as_waiting() {
        let hub = hub();
        seal(&mut hub.repo.lock().unwrap(), &[("a.txt", "one")], "base");
        hub.promotes.store(false, Ordering::SeqCst);
        as_client(&hub, |remote| {
            let (_dir, mut repo) = clone_of(&hub, remote);
            seal(&mut repo, &[("a.txt", "two")], "mine");
            let done = upload(remote, &mut repo, "main", Collisions::Refuse).unwrap();
            assert_eq!(done.landed, Landed::Waiting);
        });
    }

    /// Sync transfers the files that changed, not the tree they sit in, and
    /// asks before moving anything.
    #[test]
    fn sync_asks_then_fast_forwards_transferring_only_what_changed() {
        let hub = hub();
        let names: Vec<String> = (0..50).map(|i| format!("f{i:02}.txt")).collect();
        let mut files: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), n.as_str())).collect();
        seal(&mut hub.repo.lock().unwrap(), &files, "base");
        as_client(&hub, |remote| {
            let (dir, mut repo) = clone_of(&hub, remote);
            let before = head(&repo);
            files[0].1 = "changed";
            seal(&mut hub.repo.lock().unwrap(), &files, "hub");
            hub.objects_sent.store(0, Ordering::SeqCst);

            let mut asked = None;
            let declined = sync(
                remote,
                &mut repo,
                "main",
                &mut |theirs, ours| {
                    asked = Some((theirs, ours));
                    false
                },
                false,
                Collisions::Refuse,
            );
            assert!(matches!(declined, Err(SyncError::Declined)));
            assert_eq!(asked, Some((1, 0)));
            assert_eq!(head(&repo), before);
            assert_eq!(read(dir.path(), "f00.txt"), "f00.txt");
            assert_eq!(
                hub.objects_sent.load(Ordering::SeqCst),
                2,
                "one file and the directory listing it"
            );

            let mut yes = |_: usize, _: usize| true;
            let synced = sync(
                remote,
                &mut repo,
                "main",
                &mut yes,
                false,
                Collisions::Refuse,
            );
            assert!(synced.unwrap().was_fast_forward);
            assert_eq!(read(dir.path(), "f00.txt"), "changed");
            let again = sync(
                remote,
                &mut repo,
                "main",
                &mut yes,
                false,
                Collisions::Refuse,
            );
            assert!(again.unwrap().no_changes);
            assert_eq!(hub.objects_sent.load(Ordering::SeqCst), 2);
        });
    }

    #[test]
    fn harvest_brings_in_new_timelines_and_parks_a_diverged_one() {
        let hub = hub();
        {
            let mut served = hub.repo.lock().unwrap();
            let base = seal(&mut served, &[("a.txt", "one")], "base");
            served.set_timeline_head("feature/x", base).unwrap();
            served
                .set_timeline_head("peers/someone/main", base)
                .unwrap();
        }
        as_client(&hub, |remote| {
            let (_dir, mut repo) = clone_of(&hub, remote);
            let state = |repo: &Repo| -> Vec<(String, RemoteTimelineState)> {
                let found = scout(remote, repo).unwrap();
                found.into_iter().map(|t| (t.name, t.state)).collect()
            };
            assert_eq!(
                state(&repo),
                [
                    ("feature/x".into(), RemoteTimelineState::NotDownloaded),
                    ("main".into(), RemoteTimelineState::UpToDate),
                ],
                "landing refs are not timelines to harvest"
            );

            seal(&mut hub.repo.lock().unwrap(), &[("a.txt", "hub")], "hub");
            let mine = seal(&mut repo, &[("a.txt", "mine")], "mine");
            assert_eq!(state(&repo)[1].1, RemoteTimelineState::OutOfSync);

            let names = ["main".to_string(), "feature/x".to_string()];
            let harvested = harvest(remote, &mut repo, &names).unwrap();
            assert_eq!(harvested[0].parked_on.as_deref(), Some("__sync_main"));
            assert_eq!(harvested[1].parked_on, None);
            assert_eq!(head(&repo), mine, "local seals are never dropped");
            assert!(repo.get_timeline_head("feature/x").unwrap().is_some());

            let err = harvest(remote, &mut repo, &["nope".to_string()]).unwrap_err();
            assert!(err.to_string().contains("'nope' not found"), "{err}");
        });
    }

    #[test]
    fn the_hub_is_told_whose_repository_was_meant_and_its_refusal_is_shown() {
        let mut hub = hub();
        seal(&mut hub.repo.lock().unwrap(), &[("a.txt", "one")], "base");
        hub.url.owner = Some("someone-else".into());
        as_client(&hub, |remote| {
            let err = remote.timelines().unwrap_err();
            assert!(err.to_string().contains("no such repository"), "{err}");
        });
    }

    #[test]
    fn repeated_fetches_do_not_duplicate_seals() {
        let hub = hub();
        seal(&mut hub.repo.lock().unwrap(), &[("a.txt", "one")], "base");
        // Local history first, so the hub's seals land at other indices here.
        let (_dir, mut repo) = forged();
        seal(&mut repo, &[("b.txt", "unrelated")], "unrelated");
        seal(&mut hub.repo.lock().unwrap(), &[("a.txt", "two")], "two");
        as_client(&hub, |remote| {
            let (first, _) = fetch_tip(remote, &mut repo, "main").unwrap();
            assert_eq!(first.unwrap().seals_landed, 2);
            let (again, _) = fetch_tip(remote, &mut repo, "main").unwrap();
            let again = again.unwrap();
            assert_eq!((again.seals_landed, again.objects_received), (0, 0));
        });
        assert!(hub.dir.path().exists());
    }
}
