# Run a pipeline locally — `ivaldi run`

A hub can build every seal it receives. `ivaldi run` runs that same pipeline
on your machine, in the same kind of container, so you can try a fix before you
push it.

```bash
# Save the pipeline from the repository's Runs page on the hub as
# .ivaldi/hub-ci, then:
ivaldi run                      # your working tree, unsealed edits included
ivaldi run --seal swift-eagle   # a sealed state instead
ivaldi run --pipeline ~/Downloads/hub-ci
ivaldi run --dry-run            # print the container command, start nothing
```

Output streams as it is produced and the command exits with the pipeline's
own status (124 on timeout, 130 on Ctrl-C).

## The definition

The file is the hub's `hub-ci`: `key = value` per line, `#` comments, with
`image` and `run` required and `timeout` (seconds, default 600), `network`
(`on`; off otherwise), `memory` (default `2g`), `cpus` (default `2`) and
`user` optional. A present but malformed file is an error.

It is read from `.ivaldi/hub-ci` or the file named with `--pipeline`, and
**never from the working tree or a seal**. A hub works the same way for a
reason: whoever can push controls the tree, so a tree that chose its own
command would turn push access into command execution. `.ivaldi/` is never
sealed, so a pushed tree cannot supply the file here either.

## What runs

The container gets the hub's settings: your image, `sh -c <run>`, no network
unless the pipeline says `network = on`, the memory and cpu limits, 512
processes, all capabilities dropped, `no-new-privileges`, and a checkout
mounted at `/src` as the working directory. The container user is your own
uid and gid unless the pipeline sets `user`.

The checkout is a **scratch copy**, removed afterwards (including after
Ctrl-C), so the container cannot change your files. For the working tree it
holds the tracked files plus untracked files that `gather` would take, honouring
`.ivaldiignore`; hidden untracked files and anything the ignore rules or
security patterns exclude are left out.

`ivaldi run` uses Docker, then Podman, whichever answers `info`. If neither is
installed or running it says so and stops: it never runs the pipeline directly
on your machine.
