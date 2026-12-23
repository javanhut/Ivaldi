# Git Pack Writer (`git_pack_writer.rs`)

Encodes a set of git objects into a v2 packfile, as accepted by
`git-receive-pack`. Used by HTTPS and SSH push (see [`docs/ssh.md`](ssh.md)) to
serialize the output of [`git_export.rs`](git_export.md).

This is **not** Ivaldi's native pack format (that lives in `src/pack.rs`
and is BLAKE3-keyed). This module is git-compatible only.

## Format

```text
"PACK"               4 bytes  magic
0x0000_0002          4 bytes  version (BE)
0xNN_NN_NN_NN        4 bytes  object count (BE)
{   per object:
    <var-len header>            type:3 + size + continuation bits
    <zlib-deflated body>
}
<checksum of pack bytes>         20 bytes (SHA-1) or 32 bytes (SHA-256)
```

### Object header

First byte:

```
bit 7   = continuation
bits 6-4 = type (1=commit, 2=tree, 3=blob, 4=tag, 6=ofs-delta, 7=ref-delta)
bits 3-0 = low 4 bits of size
```

Subsequent bytes (if continuation):

```
bit 7   = continuation
bits 6-0 = next 7 bits of size
```

We only emit base types (1/2/3/4); the writer never produces deltas.

### Pack trailer

The trailer covers everything from the magic through the last byte of
the last zlib stream. The writer hashes that slice with the remote’s
object hash algorithm. Ref update commands preceding the pack are excluded.

## What we don't do (yet)

- **Deltas**. Every object is shipped as a full base. Wire size is
  larger than what `git push` would send, but the receiving side
  doesn't care — `git-receive-pack` indexes the pack normally.
- **Pack idx files** (`.idx`). Not needed for push; the server builds
  its own index after receiving.
- **Multi-pass / streaming**. The whole pack is built in memory and
  shipped at once. For repos in the millions of commits this would need
  rework; for typical use it's fine.

## Verification

The SHA-1 writer tests in `src/git_pack_writer.rs` check object headers,
empty packs, and round trips through Ivaldi’s parser.
`sha256_wire_round_trip_and_incremental_push` in `src/push_identity_tests.rs`
uses local Git processes to check a SHA-256 history transfer and a subsequent
incremental push. It verifies the original commit ID and file contents, then
runs `git fsck --strict`.
