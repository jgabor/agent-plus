---
title: Shares and ap apply
description: How an agent works on your files, and how its changes come back.
weight: 3
params:
  spec: [paths, grants, run, ap-rm, ap-diff, ap-apply, ap-discard, ap-reset,
    share, permissions]
---

A share gives an agent a live view of a file or directory on your host while
it runs. It is how an agent works on your project. In the default mode,
copy-on-write, the agent's changes are kept apart from your files, and you
decide what comes back, with [`ap diff`](../reference/cli/_index.md),
[`ap apply`](../reference/cli/_index.md), and
[`ap discard`](../reference/cli/_index.md).

## Sharing a directory

The quickest share is the one you type:

```sh
cd ~/code/my-project
ap run reviewer --share .
```

`--share` shares a directory with one run, at `~/<directory name>` in the
guest, here `~/my-project`, and the harness starts there. The share is
copy-on-write. You typed it, so it needs no approval. A run takes one
`--share`, and it must be a directory.

An Agentfile declares the shares its agent always gets, with
[`SHARE`](../reference/agentfile/_index.md):

```
SHARE ./references
SHARE ./data /data
SHARE /var/log/output.log rw
SHARE ~/notes ro
```

- The image keeps each share as a request, never your files. `ap` finds the
  source each time the agent starts.
- A relative source resolves against the directory the agent was built from.
  Without a destination, the share lands at the same place under the agent's
  home, as [Building agents](build.md#paths) explains, so `./references`
  becomes `~/references`.
- A source that is missing fails the build, and the run.
- A source outside the build context is a grant, and so is every `rw` share.
  At each run, `ap` resolves the source again, and asks you again if it now
  leads somewhere you haven't approved, for example because `data` became a
  symlink to `~/.ssh`.

## Modes

| Mode | When the agent writes | Your files | Use it for |
|---|---|---|---|
| copy-on-write, the default | The write is kept as the run's pending changes | Unchanged until you run `ap apply` | Work you want to review first |
| `rw` | The write goes through | Changed at once | Output the agent should write directly, such as a log |
| `ro` | The write fails with a read-only error | Unchanged | References the agent only reads |

## How the agent sees your files

- **Live.** A file the agent hasn't written shows your changes as you make
  them. It isn't a copy made when the run started.
- **Bounded.** The agent sees only what is under the share's root. A symlink
  in the share is resolved inside the guest, never on your host, so it can't
  lead to your files outside the share.
- **Owners.** What your user owns appears owned by the agent's user, and
  what your primary group owns appears owned by its group. Any other owner
  appears as `nobody`. A share never changes who owns a file on your host.
- **A shared file.** A share can be a single file. If a program on your host
  replaces that file rather than changing it, as some editors do when they
  save, the agent gets a `Stale file handle` error for it until the next
  run. The agent can't remove or rename the file.
- **Renames.** In a copy-on-write share, renaming a directory that holds
  your files, or making a hard link, fails with an
  `Invalid cross-device link` error, as it does in overlayfs, so tools copy
  instead.
- **Locks.** File locks pass through to your host. A lock that would have to
  wait for another holder fails at once, with an `Operation not supported`
  error.

## Git in a share

When the root of a copy-on-write share holds a `.git` directory, `ap`
captures everything in it except the objects when the run starts. So a
commit you make during the run doesn't move `HEAD` under the agent. The
objects stay live, which keeps the capture small, so pruning objects during
a run can remove ones the agent needs.

Your tracked files stay live, though. A commit, pull, or branch switch on
your side during a run looks like uncommitted changes to the agent, and if
the agent commits them, they land on its branch.

In a linked worktree, `.git` is a file that points outside the share, so git
doesn't work in the guest, and `ap apply` brings back files rather than a
branch. Share the main working tree when the agent needs git.

## What an `rw` share protects

In an `rw` share, the agent changes your files for real. A few files decide
what your host does later, so they stay read-only to the agent:

- `Agentfile` and `Agentfile.lock`, so an agent can't change what your next
  build does
- each `.git` entry, which can't be made, removed, or renamed, or changed
  when it is a file
- in every git directory, bare repositories included, its `config`,
  `config.worktree`, `commondir`, `gitdir`, and `hooks/`, because git runs
  hooks and configured commands on your host
- what would make a directory a git directory, so that nothing the agent
  writes becomes a repository

Names match whatever their case. A change these rules refuse fails with an
`Operation not permitted` error.

Everything else changes for real, including files your tools run later, such
as build scripts and hooks kept in the working tree. Protect them with
`PERMISSIONS`.

## Narrowing access with `PERMISSIONS`

[`PERMISSIONS`](../reference/agentfile/_index.md) decides which files in
shares and in persisted state the agent can read and write:

```
SHARE . rw
PERMISSIONS -write:.husky
PERMISSIONS -write:.github/workflows
PERMISSIONS -read:.env
```

`ap`'s filesystem serves those files, and checks the rules on your host. So
they hold for every process in the guest: the harness, a plugin, or a script
the agent started.

- Everything is allowed until a rule says otherwise. A rule covers its path
  and everything under it, and there are no wildcards.
- The most specific rule wins. For the same path and access, a `-` rule and
  a `+` rule resolve to deny.
- A relative path resolves against the working directory, so `.env` means
  the project the agent works in. When `--share` moves the working
  directory, a relative rule applies in both places, so `--share` can't lift
  it.
- `read` covers reading, running, and listing. `write` covers creating,
  changing, renaming, and removing.
- A symlink can't get around a rule, and neither can renaming a directory
  above a denied path.
- A `+` rule only allows again what a broader `-` rule denied. It can't make
  an `ro` share writable, or open the files an `rw` share protects.

`PERMISSIONS` grants nothing on your host, so it needs no approval. It sees
files, not commands, so it can't say "no `git push`". A rule for a path
outside every share and persisted state is an error.

## Pending changes

In a copy-on-write share, the agent's writes are kept on your host as the
run's pending changes. They are kept for each run, and they outlast it,
until you apply or discard them. A run has pending changes once its agent
changes a file in the share, even if it changes the file back.

The next run starts from your files as they are, not from the changes you
haven't applied.

## Reviewing with `ap diff`

```sh
ap diff reviewer
```

`ap diff` prints what the run changed, as a diff against your files as they
are now, in the form `git diff` prints. It works during a run too.

- A binary file, a mode change, and a symlink each get one line, and so does
  a file that `ap apply` would skip, other than a git-ignored one, with the
  reason.
- When the share's root holds a `.git` directory, the first line says how
  many commits the agent's branch would carry.
- Paths are relative to the share's root. With more than one copy-on-write
  share, each share's changes start with a line that names its root.
- Files that your `.gitignore` files ignore are neither shown nor applied.
  `ap diff` reports how many it skipped.

It uses no pager and no color, and exits 0 whether anything changed or not.

## Applying with `ap apply`

```sh
ap apply reviewer
```

What `ap apply` does depends on the share's root on your host.

**When it holds a `.git` directory,** the agent's work lands as a new
branch, `ap/<agent>/<run>`, such as `ap/reviewer/k3x9q2mf`:

- The branch holds the agent's commits. Files the agent left uncommitted
  land as one more commit, by `Agent+ <ap@localhost>`, whose subject is
  `Uncommitted changes from <agent>/<run>`.
- The branch starts from the commit your `HEAD` was at when the run started.
  If the agent's history no longer descends from that commit, the branch is
  the agent's history as it stands.
- Your working tree, your `HEAD`, your index, your hooks, and your config
  aren't touched.
- Before the objects move in, `ap apply` writes them to a quarantine
  directory, and checks them with your `git fsck --strict`. It never runs
  `git` on anything else the agent wrote.
- If the branch already exists, or your host has no `git`, the import fails,
  and everything stays pending.

Review the branch as you would a stranger's pull request, and merge it if
you want it:

```sh
git log -p HEAD..ap/reviewer/k3x9q2mf
git merge ap/reviewer/k3x9q2mf
```

**Otherwise,** `ap apply` writes the changed and added files into your
files, and removes the files the agent deleted:

- A file that you changed after the agent first wrote it isn't applied.
  `ap apply` reports it, and it stays pending.
- Nothing is applied inside a `.git` directory, in any repository, or inside
  a bare repository.
- A symlink is applied only if its target stays inside the share. A device,
  socket, or FIFO is never applied.

Whenever `ap` reads git state that an agent wrote, it reads it with its own
code, and never runs that repository's hooks or uses its config. `ap apply`
exits 1 when anything stays pending.

## Discarding with `ap discard`

```sh
ap discard reviewer
```

`ap discard` throws the pending changes away. After `ap apply`, it removes
the files that couldn't be applied. With nothing pending, it does nothing.

## Naming the run

`ap diff`, `ap apply`, and `ap discard` take an agent's name or a run's
name. A name means an agent when your store has one by that name, and a run
otherwise. Given an agent, they act on its one run with pending changes.
When several runs have pending changes, they list the runs, newest first,
and exit 1, so you can pass the name of the one you mean:

```sh
ap apply k3x9q2mf
```

`ap apply` and `ap discard` refuse while the run is still going, so let it
end first. They also run one at a time, even for different runs, because two
runs can change the same file. One that starts while another runs waits, and
says so.

Removing an agent, or resetting its state, deletes its pending changes too.
So [`ap rm`](../reference/cli/_index.md) and
[`ap reset`](../reference/cli/_index.md) refuse while an agent has any, and
list the runs, unless you pass `--force`.

## Related

- [`SHARE`](../reference/agentfile/_index.md) and
  [`PERMISSIONS`](../reference/agentfile/_index.md) in the Agentfile
  reference
- [Security](../security/_index.md), for what a share and write access let
  reach your host
- [Running agents](run.md), for where the harness starts
