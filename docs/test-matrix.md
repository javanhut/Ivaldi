# Correctness and Test-Evidence Matrix

Ivaldi's tests are executable evidence for the guarantees of its native VCS.
This document maps those guarantees to test layers so test counts are never
used as a substitute for examining what the suite proves.

Run every normal Rust target, integration test, feature, and deterministic
failpoint with:

```bash
cargo test --locked --all-targets --all-features
```

The two HAMT scale benchmarks are intentionally ignored by the normal suite;
their source files document the release-mode commands used to run them.
`tests/workspace_bench.rs` adds an opt-in release benchmark for filesystem
status and gather, with and without the working-file hash cache.

Workspace regressions cover timestamp race exclusion, same-size edits with
restored modification times, corrupt-cache fallback, status-to-gather CAS
publication, unchanged gathers making zero CAS puts, and selective parent
tree lookup. Native push tests also require zero object and leaf payloads
on repeat upload and correct parent remapping for the next incremental seal.

| Guarantee | Executable evidence |
|---|---|
| CAS identity and durability | File and memory CAS round trips, hash-mismatch rejection, idempotent and concurrent puts, shard durability tracking, and atomic-I/O cleanup tests |
| Append-only verifiable history | MMR roots, peaks, inclusion proofs, invalid-proof rejection, persisted checkpoints, parent validation, leaf-gap detection, and tampered-history rejection |
| Atomic metadata publication | `redb` batch validation, commit rollback tests, process-level failpoints, and reopen verification |
| Writer isolation | Two-process seal races, same-timeline creation races, lock contention, and lock release after process abort |
| Crash-safe local operations | Kill/reopen matrices for seal, gather, reseal, fuse, weld, undo, rewind, reverse, timeline removal and rename, journaled timeline switching, Git and GitHub-compatible import landing, journaled diverged sync including user/scratch namespace collisions, atomic pack publication and idempotent verified receive, conservative recovery, and garbage collection |
| Repository format migration and rollback | Immutable format fixtures, contentful format-1 promotion, byte-and-mode exact rollback, checksummed full snapshots, corrupt source/backup rejection, too-new non-mutation, post-migration work protection, and process-abort retry at every migration and rollback publication boundary |
| Old-or-new visibility | Failpoints before, during, and after publication assert that reopen exposes complete old state, complete new state, or a documented recovery state—never silently accepted partial state |
| Idempotent recovery | Repeated crash, retry, resume, rollback, and reverse tests verify convergence without losing prior history or shelved work |
| Fuse finishes in one command | Engine line-merge of files changed on both sides (and refusal to line-merge binary or non-UTF-8 content), structured `Merge3` collisions and every resolution kind, `--prefer` settling only the collisions, scripted-terminal sessions answering per collision, `edit` via `$VISUAL`, quit-changes-nothing, refusal with no terminal leaving no trace, and re-answering after `oops` |
| Diverged sync and the TUI fuse the same way | Mock-remote diverged syncs that collide: settled by preference and fused in one call, refused or cancelled leaving no trace (head, files, scratch timeline, journal, open merge, `oops` history), and parked then finished by fusing the scratch timeline with the next sync seeing nothing to do; TUI Fuse-tab tests driven by key events against a real repository (answers per collision, real merge seal, materialized tree, carried uncommitted work, cancel-changes-nothing) and a rendered-screen check; `Questions` answer/apply unit tests |
| Carried collisions asked up front; edit in the TUI | Carried-round TUI tests (asked before sealing, cancel leaves work untouched, both rounds in sequence with the second reflecting the first's answers, a file changed mid-modal is marked rather than mis-answered), TUI edit request/accept/reject/editor-failure tests, replayed answers refused for a changed collision, edit-buffer round trip, and a CLI test that quitting at a carried collision changes nothing |
| Uncommitted work survives workspace-rewriting commands | CLI process tests for fuse carry-through (clean merge, colliding edits, gathered files, conflicted fuse via `--continue` and `--abort`), `oops` undo/redo of fuse and reverse, re-apply outcome unit tests (binary, modify/delete), snapshot truncation and malformed-line refusal, and kill/reopen cases at every carry and `oops` boundary |
| Automatic per-timeline shelving | CLI process tests and switch-journal tests verify dirty work is shelved, isolated, restored, and preserved through interruption |
| Filesystem integrity | Canonical blob/tree encodings, structural sharing, additions, modifications, deletions, executable bits, symlinks, ignored files, dotfile controls, and materialization tests |
| Chunked large-file correctness | Hand-built canonical shapes, every size across level boundaries at small parameters, stream-in-any-pieces determinism, single-chunk dedup and edit-rewrites-only-its-path object counts, rejection of short or partial non-final nodes, single-child and under-threshold roots, wrong heights, size mismatches, tampered children, and non-canonical varints; format-2/format-3 write gating; streamed gather, status, and materialize; pre-migration whole blobs kept unchanged until edited; native-transfer traversal, full verification (including a missing chunk), rescue, and a CLI lifecycle and format 2 → 3 migration |
| HAMT directory correctness | Golden encodings, randomized `BTreeMap` mirroring, insertion/removal-order independence, malformed-node rejection, structural diff, format-1/format-2 lifecycle, rescue, and native-transfer traversal |
| Fusion semantics | Three-way additions, changes, deletions, clean and conflicted results, every resolution strategy, fast-forward detection, large merges, and crash-interrupted fusion |
| Native authenticated transfer | Real localhost fetch and push, Noise trust rejection, concurrent clients, protobuf round trips, parent-index remapping, received-tip verification, peer-namespace landing, and idempotent repeat transfer |
| Hosted repositories (`hub://`) | Localhost hub that lands pushes as IvaldiHub does: first upload and no-op repeat, diverged upload fused and landed in one call with every seal kept, collisions leaving both sides untouched, a held push reported as waiting, consented fast-forward transferring exactly the changed objects, harvest of new and diverged timelines, owner passed and refusal shown, re-fetch without duplicate seals across remapped indices; address parsing and portal storage beside a same-named GitHub portal |
| Git-bridge object formats | SHA-1 and SHA-256 discovery, mixed-format rejection, per-format identity persistence, SHA-256 ref deltas, and a local Git SHA-256 upload-pack → Ivaldi → receive-pack round trip with an incremental seal and strict fsck |
| Git-bridge incremental upload | Advertised-tip ancestor expansion, unchanged snapshot-object omission, deterministic parallel pack construction, tag planning, fast-forward refusal, and report-status parsing |
| Git-bridge portal follows remote renames | Mock-server ref discovery following a permanent rename with the token kept on the same host, dropped across hosts and refused on an `https` → `http` downgrade; temporary redirects used without being remembered; GitHub `full_name` and generic-host relocation rewriting the stored portal in place (position, default, `portal.default`), with unchanged repositories left alone |
| Bounded large-object transfer | Chunked multi-megabyte blob transfer, contiguous assembly, declared-length and BLAKE3 verification, hostile sequence rejection, and truncated-stream cleanup |
| Import landing integrity | Empty and unrelated repositories, merge-parent preservation, local-index remapping, identical content at distinct indices, failed-landing authority, authenticated source-SHA recovery after process death between leaf and mapping publication, temporary-timeline tip restoration after an all-skipped retry, repeated-abort non-duplication, and idempotent retry |
| Fail-closed repository verification | Corrupt objects, malformed and dangling refs, missing reachable trees/blobs, invalid parents, unsafe persisted names, and mismatched checkpoints |
| Evidence-preserving recovery | Destroyed refs, corrupt stores, orphan sweeping, tampered-object quarantine, path-traversal rejection, nested timelines, shared subtrees, excessive depth, and HAMT recovery |
| Hostile-input resistance | Bounded readers, overflowing/truncated varints, forged sizes and entry counts, delta bombs and cycles, excessive nesting, malformed packs, invalid tree/HAMT nodes, and malformed protocol messages |
| Command-level behavior | Multi-process CLI smoke tests cover forge, status, timelines, automatic shelving, divergent fusion, temporary staging exclusion (`skip`/`unskip`, including explicit-gather refusal and deletion guard), error exit status, and malformed-state reporting without repository damage |

In addition to the deterministic suite, `fuzz/` contains targets for native
readers and encodings, HAMT and chunk nodes, and compatibility-boundary pack and delta
formats. CI runs formatting, Clippy with warnings denied, the all-features test
suite on Linux/macOS/Windows, the minimum supported Rust version, dependency
policy checks, and scheduled fuzzing.
