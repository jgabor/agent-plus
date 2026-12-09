---
title: SHARE
description: Share a file or directory from your host with the agent.
weight: 21
params:
  spec: [paths, grants, build, run, share]
---

```
SHARE <src> [<dest>] [rw | ro]
```

`SHARE` gives the agent a live view of a file or directory on your host,
while it runs.

| Phase | Repeatable |
|---|---|
| run | yes |

## Example

```
SHARE ./references
SHARE ./data /data
SHARE /var/log/output.log rw
SHARE ~/notes ro
```

- `./references` appears as `~/references`, by the
  [mirror rule](paths.md#the-mirror-rule). The agent's writes stay apart
  from your files until you apply them.
- `./data` appears as `/data`.
- The agent writes to `/var/log/output.log` on your host directly.
- The agent can read `~/notes`, and not write to it.

## Modes

| Mode | When the agent writes | Your files |
|---|---|---|
| copy-on-write, the default | The write is kept on your host as the run's pending changes | Unchanged until `ap apply` |
| `rw` | The write is made | Changed at once |
| `ro` | The write fails with a read-only error | Unchanged |

## How a share resolves

`SHARE` is a run instruction. The image holds the share as a request,
never your files.

- `<src>` is a [host path](paths.md#host-paths). It is kept relative to
  the Agentfile's directory, and resolved again at every run, against the
  directory the agent was built from.
- That directory is pinned. `ap build` records its canonical path, and a
  run with a relative `SHARE` fails when that path no longer resolves to
  itself, such as when a directory in it became a symlink.
- `ap build` records whether `<src>` is a file or a directory, and a run
  fails if that changed, because it can change the working directory.
- When an Agentfile has one directory from `SHARE` or `REPO`, the harness
  starts in it, unless `WORKDIR` or `ap run --share` says otherwise (see
  [`WORKDIR`](workdir.md)).

`ap run --share <directory>` adds a copy-on-write share for one run. It
takes no destination: the path resolves against your current directory,
appears as `~/<directory name>`, and becomes the working directory,
ahead of any `WORKDIR`.

## What the agent sees

- Only what is under the share's root. A symlink in the share is a
  symlink in the guest, resolved there and never on your host, so it
  can't reach your files outside the share.
- Your changes, live, in every file the agent hasn't written.
- In a copy-on-write share, the `.git` directory at the share's root as it
  was when the run started, except its objects, which stay live. So a
  commit you make during the run doesn't move `HEAD` under the agent. A
  nested repository's `.git` stays live.
- Your tracked files, live. So a commit, pull, or branch switch on your
  side during a run looks like uncommitted changes to the agent, and if
  the agent commits them, they land on its branch.
- In a linked worktree, a `.git` file that points outside the share, so
  git doesn't work in the guest. Share the main working tree if the agent
  needs git.
- Your files, owned by the agent's user where you own them, and by the
  agent's group where your primary group owns them. Any other owner
  appears as `nobody`. A share never changes who owns a file on your
  host.

Some changes fail in the guest:

- removing or renaming a file that a `SHARE` names: `Device or resource
  busy`
- opening a file that a `SHARE` names, after a program on your host
  replaced it, as some editors do when they save: `Stale file handle`,
  until the next run
- in a copy-on-write share, renaming a directory that holds your files,
  or making a hard link: `Invalid cross-device link`, so tools copy
  instead
- a lock that would wait for another holder: `Operation not supported`.
  Other locks pass through to your host.

## Writes in an rw share

What the agent changes in an `rw` share, it changes for real, including
files your tools run later, such as build scripts and hooks in the working
tree. [`PERMISSIONS`](permissions.md) can protect specific files. Some
files are read-only to the agent in every `rw` share, because your host
acts on them:

- an entry named `Agentfile` or `Agentfile.lock`, which the agent can't
  create, change, remove, or rename, so it can't change what a later build
  does
- an entry named `.git`, which it can't create, remove, or rename, nor
  change when it is a file, as in a worktree
- in every git directory, `config`, `config.worktree`, `commondir`,
  `gitdir`, and `hooks/`, because git runs hooks and configured commands
  on your host
- the entries that make a directory a bare repository: `HEAD`, and
  `commondir` or both `objects` and `refs`. The agent can't remove them
  from one or move them out of it, or make the last of them anywhere else,
  so nothing it writes becomes a bare repository.
- a file with more than one hard link, which can't be changed in place

Names match case-insensitively. A refused change fails with
`Operation not permitted`. The agent also can't make a device, a FIFO, or
a socket, change a file's owner, or set an extended attribute.

## Bringing changes back

A copy-on-write share's changes are kept for each run, and outlast it
until you apply or discard them. The next run starts from your files as
they are, not from earlier pending changes.

- `ap diff <agent | run>` shows the changes, during a run or after it.
- `ap apply <agent | run>` brings them back. When the share's root holds a
  `.git` directory, the agent's commits, and the files it wrote but didn't
  commit, land as a new branch, `ap/<agent>/<run>`. Your working tree,
  `HEAD`, index, hooks, and config stay as they are. Otherwise, the files
  are applied, except a file that changed on your side after the agent
  first wrote it.
- `ap discard <agent | run>` throws them away.
- `ap apply` and `ap discard` fail while the run is active. `ap rm` and
  `ap reset` refuse while an agent has pending changes, unless you pass
  `--force`.

[Your first agent](../../get-started/first-agent.md#review-the-changes)
walks through this, and the [`ap` commands](../cli/_index.md) will cover
each command in depth.

## Defaults

- The mode is copy-on-write.
- Without `<dest>`, the [mirror rule](paths.md#the-mirror-rule) decides
  the guest path.

## Errors

- a `<src>` that doesn't exist, at build time and at run time
- a `<src>` that changed from a file to a directory, or back, since the
  build, which fails the run
- a relative `SHARE` whose build context no longer resolves to itself,
  which fails the run
- a `.git` at the root of a copy-on-write share that keeps changing while
  `ap` captures it, which fails the run before it starts
- a relative `<src>` that leaves the build context, such as `../shared`,
  with no `<dest>`
- a destination, given or by default, that overlaps another destination,
  or a reserved path (see [Paths](paths.md#destinations-that-are-errors))
- with `ap run --share`, a path that isn't a directory, or whose name is
  missing, as for `/`, or isn't UTF-8, or a destination that overlaps
  another, which fails the run

## Grant

A `<src>` outside the [build context](paths.md#host-paths), and any `rw` share,
is a [grant](../../get-started/concepts.md#grants). A build asks again for
a new path outside the build context, or for `rw` on a path that didn't
have it.

`ap` resolves each share again at every run. When a share now resolves
somewhere you haven't approved, such as when `data` became a symlink to
`~/.ssh`, the run asks you again, and what you approve is added to the
Agentfile's approval.

An image that wasn't built from a local Agentfile, such as one you pulled,
has no build context. Each of its shares is a grant, approved by the path
it resolves to, and a relative `SHARE` resolves against the directory you
start it from. `ap run --share` needs no approval, because you typed it.
