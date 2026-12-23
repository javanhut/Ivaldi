# Sync Module (`sync/`)

Download, upload, scout, and harvest operations for Ivaldi VCS. The
transport-agnostic orchestration layer; the actual wire work lives in
`git_remote` (HTTPS Smart), `ssh_transport` (SSH), or `p2p` (Ivaldi
peer-to-peer).

## Module layout

| File | Contents |
|------|----------|
| `sync/mod.rs` | `SyncError`, `RemoteFetcher`, download/scout/harvest, shared helpers, re-exports |
| `sync/upload.rs` | `upload`: push to GitHub, integrating incoming seals first |
| `sync/import.rs` | `import_full_history(_into)` and its phase helpers |
| `sync/timeline_sync.rs` | `sync_timeline` (fast-forward and diverged-merge paths) |

Sync integrates into the checked-out timeline. Switch to the named timeline
before syncing it. If a fast-forward advances the timeline but the file
update stops, run `ivaldi sync` again to finish the checkout or `ivaldi oops`
to restore the previous head, files, and staging.

**Diverged sync and collisions.** When both sides have new seals, sync fuses
them with the same engine as `ivaldi fuse`, so edits to the same file in
different places merge by themselves. What `sync_timeline` does about true
collisions is the caller's choice, passed as `Collisions`:

| `Collisions::` | Used by | Effect |
|---|---|---|
| `Ask(resolver)` | CLI on a terminal, or with `--prefer` | Settled in memory, then fused in the same call. Cancelling integrates nothing |
| `Refuse` | CLI with no terminal and no `--prefer` | `SyncError::Collisions(files)`; nothing integrated |
| `Park` | TUI (its sync thread cannot ask) | `SyncError::Parked { timeline, files }`; nothing integrated, but the fetched seals stay on scratch timeline `timeline` for the Fuse tab to fuse |
| `Markers` | CLI `--markers` | Conflict markers written, merge left open for `fuse --continue` |

Except for `Markers`, a sync that does not integrate leaves no trace: no
scratch timeline (bar `Park`'s), no journal, no open merge, no `oops` entry.

**The fuse seal never borrows the remote tip's identity.** A diverged sync
records the tip it merged in the fuse seal's `sync.remote_tip` metadata, is
authored by the configured `user.name <user.email>` (falling back to
`ivaldi-sync <ivaldi-sync@localhost>`), and keeps the remote tip's SHA-1
mapped to the *imported* seal that really is that commit — the fuse seal's
merge parent. The next sync still finds the tip there, because merge parents
of the local chain count as reachable. Older versions mapped the tip to the
fuse seal itself; push then believed the server already had the fuse seal
and every file in it, left the merged files out of the pack, and the server
rejected it with "index-pack failed". `remote::heal_sync_fuse_aliases`
repairs such mappings: `plan_push` runs it before every push, and
`sync_timeline` before every full ancestor search.

All public paths are re-exported from `mod.rs`, so callers still use
`crate::sync::upload(...)` etc. `SyncError` carries typed `#[from]`
variants (`Repo`, `Forge`, `GitRemote`, `Cas`, `FsMerkle`, `Remote`,
`Store`, `Io`, `GitHub`); `Other(String)` is reserved for genuinely
ad-hoc messages.

## Overview

Bridges Ivaldi's BLAKE3-based internal storage with the various wire
formats: GitHub/GitLab SHA-1 objects (HTTPS + SSH) and Ivaldi-native
objects (`ivaldi://`). Internal hashing is always BLAKE3; SHA-1 only
appears at HTTPS / SSH boundaries.

Authentication is **optional** for read operations on public repos
(`download`, `scout`, `harvest` over HTTPS). SSH uses your system SSH
agent. P2P uses each user's ed25519 identity. See [auth.md](auth.md),
[ssh.md](ssh.md), [p2p.md](p2p.md) and [hub.md](hub.md) for the per-transport
details.

## Transport dispatch — `RemoteFetcher`

`Transport::Peer` portals (`hub://` and `ivaldi://`) go to `sync::hub`, which
has its own `scout`, `harvest`, `sync` and `upload`. For the Git transports,
`scout`, `scout_with_status`, and `harvest` all take a `&Portal` and
internally build a `RemoteFetcher` based on `portal.transport()`:

```rust
pub enum RemoteFetcher {
    Https { token: Option<String> },
    Ssh   { target: SshTarget },
}

impl RemoteFetcher {
    fn list_branches(&self, owner, repo)        -> Result<Vec<String>, ...>
    fn list_branch_refs(&self, owner, repo)     -> Result<Vec<RemoteBranch>, ...>
    fn fetch_repo(&self, owner, repo, branch)   -> Result<FetchResult, ...>
}
```

For `download` and `upload`, dispatch happens at the CLI layer
(`cmd_download` / `cmd_upload` in `src/cli/commands.rs`):

| Portal transport | `download` calls | `upload` calls |
|---|---|---|
| `Https` | `sync::download` | `sync::upload` (git pack) |
| `Ssh(target)` | `sync::download_ssh` | `SshClient::push_repo` (git pack) |
| `Peer(url)` on a hub | `p2p::fetch_into` | `sync::hub::upload` |
| `Peer(url)` to an `ivaldi serve` | `p2p::fetch_into` | `p2p::push_to` |

## Commands

### Download (Clone)
```bash
ivaldi download <repo> [directory]
```

`<repo>` accepts any format supported by [`parse_repo_spec`](portal.md):

```bash
ivaldi download owner/repo
ivaldi download https://github.com/owner/repo.git
ivaldi download git@github.com:owner/repo.git
ivaldi download github:owner/repo
ivaldi download https://github.com/owner/repo/tree/feature-branch  # auto-selects branch
```

Flow:
1. Gets repo info and default branch (or the URL-encoded branch hint)
2. Fetches the packfile via Git smart-HTTP (`.../info/refs` + `git-upload-pack`),
   spooling it to a file in the target directory and indexing it as it arrives
3. Loads commits, trees, and tags from the spool
4. Streams blobs from the spool into the CAS with BLAKE3 hashing, one delta
   tree at a time, then imports trees level by level in parallel
5. Creates SHA1↔BLAKE3 mappings
6. Writes files to working directory
7. Creates the initial Ivaldi timeline

Memory stays bounded regardless of repository size: the pack is never held
in RAM, and blobs are rebuilt and written a few per thread
(`src/git_unpack.rs`). The spool sits beside the repository rather than in
the system temp directory, which is often RAM-backed; it is unlinked as soon
as it is created, so it cannot outlive the process. `harvest` spools under
`.ivaldi/`.

Public repos require no authentication; a stale token triggers automatic
anonymous retry.

### Upload (Push)
```bash
ivaldi upload [branch] [--force]
```
1. Reads the remote's advertised refs
2. If the remote has seals the timeline lacks, integrates them (below)
3. Sends the missing objects as one pack over `git-receive-pack`, which also
   moves (or creates) the branch

**Requires authentication** (`ivaldi auth login` or `GITHUB_TOKEN`).

Remote seals that arrived since the last sync (`sync/upload.rs`) are brought
in as `ivaldi sync --yes` would, then the result is pushed: the timeline is
fast-forwarded if it has no seals of its own, fused otherwise. This matters for
repositories whose CI commits back after each push. Colliding changes are asked
about in a terminal and refused without one. Nothing is integrated over
unsealed work, or into a timeline that is not checked out. `ivaldi oops` takes
the integration back off locally.

This applies to GitHub portals. SSH and generic HTTPS portals refuse the push
instead; `ivaldi harvest <timeline>` brings the remote seals in.

### Scout
```bash
ivaldi scout
```
Lists remote branches — metadata only, no data downloaded. Works on public
repos without auth.

### Harvest
```bash
ivaldi harvest branch-a branch-b
```
Downloads specific branches into CAS and creates local timelines. Works on
public repos without auth.

A timeline that already exists locally only moves forward; local seals are
never dropped from it:

- Remote ahead: the timeline is fast-forwarded. If it is checked out, its files
  move with it, which requires a clean working directory.
- Local ahead: nothing changes.
- Diverged: the timeline is left alone and the remote seals are parked on
  `__sync_<timeline>`. `ivaldi fuse __sync_<timeline>` combines the two and
  removes the scratch timeline.

Only what is missing is transferred. Harvest offers the server the git id of
every local seal that has one (`have` lines — timeline heads first, then
newest to oldest, capped at `MAX_HAVES`), and the server replies with a pack
that leaves out everything reachable from them:

- A branch whose tip is already sealed locally costs no pack request at all.
- Boundaries of a `--depth` clone are sent as `shallow` lines, so the server
  does not assume the history behind them is present.
- A new annotated tag on a commit already held is requested explicitly; the
  server only volunteers tags for commits it is sending.
- The import resolves objects the pack omits (parents, unchanged trees and
  blobs) from the local store, and only trusts a hash-map entry whose object
  is really in the CAS. If something the haves promised turns out to be gone
  (pruned by `gc`, or uploaded by a build that recorded no mapping), the
  import stops before sealing anything and harvest retries once with a full,
  un-negotiated fetch.

## Force Push Safety
```bash
ivaldi upload --force
# Prompts: "Type 'force push' to confirm:"
```
