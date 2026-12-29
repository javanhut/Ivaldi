# Hubs — `hub://`

A hub is a server that hosts Ivaldi repositories for a group of people, so a
team can share work without GitHub or any other Git host. The server is a
separate project, [IvaldiHub](https://github.com/javanhut/IvaldiHub): it owns
accounts, keys, who may reach which repository, and the web interface. Ivaldi
itself is the client, and speaks the same authenticated protocol it uses
between two machines ([p2p.md](p2p.md)). No Git format is involved.

## Addresses

```
hub://<address>[:port]/<owner>/<repo>[/<timeline>]
```

The port defaults to 9418. The timeline matters only to `download`; every other
command works on the timeline you name or have checked out.

`hub://` can be left off: `hub.example.com/raven/atmo` is the same address. Any
address that starts with a host and has two or more segments after it is read
this way. (Before, `hub.example.com/atmo/main` meant the timeline `main` of
`atmo`. It now means `main`, owned by `atmo`.)

`ivaldi://hub.example.com/atmo/main` still works, but says nothing about the
owner, and every portal to that hub gets the same name. Prefer `hub://`.

## Getting started

```bash
ivaldi peer whoami        # add this key to your account on the hub

# An existing repository (create an empty one on the hub first)
ivaldi portal add hub://hub.example.com/raven/atmo
ivaldi upload

# Someone else's machine
ivaldi download hub://hub.example.com/raven/atmo
cd atmo                   # the portal is already set up
```

The first connection shows the hub's key fingerprint and asks whether to trust
it. After that a changed key is refused. The TUI cannot ask, so make the first
connection from a shell.

A hub portal is named by its address, `hub.example.com/raven/atmo`, so it can
sit beside a GitHub portal for `raven/atmo`. `--portal` takes that name, with or
without `hub://`.

## Commands

| Command | Against a hub |
|---|---|
| `scout` | Lists the hub's timelines and how each compares with yours |
| `harvest <name>` | Brings a timeline in. An existing local one only moves forward; if both sides have new seals, the hub's are parked on `__sync_<name>` for you to fuse |
| `sync` | Brings the checked-out timeline up to date, asking first |
| `upload` | Brings in seals you are missing, by fast-forward or fuse, then pushes |
| `travel`, `log`, `diff` | Work on whatever has been harvested or synced, as with any other seal |

A hub never moves a timeline backwards or sideways, so `upload --force` is
refused. If changes collide, `upload` asks you which to keep; with no terminal
it stops and changes nothing on either side.

After a push, `upload` asks the hub where the timeline ended up. If someone else
pushed in between, it catches up and tries again. If the hub kept the push
without moving the timeline, it says so.

## What is transferred

The client asks for the timeline's seal records, which hold no file contents,
and matches them with the seals it has. It then fetches only the missing seals
and the objects they changed. Everything is checked before any seal lands:
objects against their BLAKE3, each seal's whole tree for completeness, and the
tip the hub named against what arrived.

Seal positions differ between repositories, so parents are translated to local
positions as seals land. A seal that is already here is recognised, not
duplicated.

Listing seals costs a few hundred bytes for each seal in the timeline's history
on every scout, sync and upload.

## Hubs running an older Ivaldi

Listing seals (`ListSeals`) is an addition within protocol version 4. A hub
built with an Ivaldi that lacks it still works, with these differences:

- `scout` cannot compare timelines, and shows `local, no remote mapping`.
- `harvest`, `sync` and `upload` transfer the timeline's whole history each
  time, and say so.
- `upload` does not check afterwards where the timeline ended up.

## For hub implementers

`p2p::serve_connection` answers `ListSeals` without any change to the host. It
takes the repository's mutex and holds it only while working on a request, never
while waiting on the network, so other users of the repository are not held up
by a slow transfer. A push lands in one step once all of it has arrived. To move
another timeline in response, do it in the `on_land` callback: it runs under the
same lock, before the sender hears the push was accepted.

The owner from a `hub://` address arrives as `Channel::remote_owner`. It is empty
for clients that did not give one. Ivaldi does not check it, because ownership
is the host's to know: **a hub that ignores it will open `alice`'s repository
for `hub://…/bob/atmo`** if the client's key may reach it. Treat a mismatch
like a repository that does not exist.

## Limits

- Tags are not transferred.
- A hub's repositories cannot be listed from the command line. Use its web
  interface to find them.
- Repositories are created on the hub, not by the first push.

## Code

- `src/sync/hub.rs` — scout, harvest, sync and upload
- `src/p2p.rs` — `PeerUrl`, `Session` (client), `serve_connection` (server)
- `src/sync/timeline_sync.rs` — `integrate`, shared with the Git transports
