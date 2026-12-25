---
title: ap apply
description: Bring a run's pending changes back to your files.
weight: 16
params:
  spec: [ap-apply, share]
---

`ap apply` brings back what a run changed in its copy-on-write shares.
Into a git repository, it brings the agent's work back as a new branch.
Anywhere else, it writes the changes into your files.

## Synopsis

```
ap apply <agent | run>
```

## Arguments

| Argument | Meaning |
|---|---|
| `<agent>` | An agent's name. `ap apply` acts on its one run with pending changes |
| `<run>` | A run's name, as [`ap ps`](ps.md) lists it |

A name means an agent in your store if there is one, and a run otherwise.
Given an agent with several runs that have pending changes, `ap apply`
lists those runs, newest first, and exits 1, without a prompt.

`ap apply` fails while the run is active, so let the run end first.

## Into a git repository

When the share's root on your host holds a `.git` directory, as the main
working tree of a repository does, `ap apply` imports the agent's work as
a new branch, `ap/<agent>/<run>`.

- The branch holds the agent's commits. Files the agent wrote but didn't
  commit land as one last commit on top, whose subject is
  `Uncommitted changes from <agent>/<run>`, whose author and committer are
  `Agent+ <ap@localhost>`, and whose time is when `ap apply` ran, in UTC.
- The branch starts from the commit your `HEAD` was at when the run
  started. If the agent's history no longer descends from that commit, or
  your repository had no commits, the branch is the agent's history as it
  stands.
- When the agent's `HEAD` names no commit, or is still at the commit
  yours was at when the run started, and the agent left nothing
  uncommitted, there is no branch.
- A file the agent never changed or removed is in the last commit as the
  agent's `HEAD` holds it. So a change you made to it during the run isn't
  part of the branch.
- Your working tree, `HEAD`, index, hooks, and config stay as they were.
  Review the branch, and merge it if you want it.

Before anything moves into your repository, `ap apply` writes the agent's
objects to a quarantine directory, and runs your host's
`git fsck --strict` on them. It never runs `git` on anything else the agent
wrote. It reads the agent's repository with its own code, and never runs
that repository's hooks or uses its config.

The import fails, `ap apply` says why, and everything stays pending, when:

- the branch already exists
- your host has no `git`
- the repository's object format isn't SHA-1
- the agent's history is too large to read, or has a tree entry that
  `git fsck --strict` refuses

## Into your files

Otherwise, `ap apply` writes the files the agent changed or added into
yours, and removes the ones it deleted. That includes a linked worktree,
whose `.git` is a file, and a share with a repository above or below it.

- A file that you changed after the agent first wrote it isn't applied.
  `ap apply` reports it, and it stays pending. So does a file you changed
  or added beneath a directory that the agent removed or replaced, and a
  file the agent wrote in place of your directory, when you changed or
  added a file in that directory after the agent emptied it.
- Symlinks are never followed. A symlink is applied only when its target
  stays inside the share. Special files, such as devices, are never
  applied.
- `ap apply` makes a directory only to hold what it applies, and gives each
  file and directory the permission bits the agent gave it.

## What it never applies

Some files stay out in both cases:

- Nothing at or beneath a path named `.git`, whatever its case, in any
  repository, nested ones included.
- Nothing at or beneath a directory that looks like a bare repository to
  git, whether you or the agent made it.
- Git-ignored files. Your `.gitignore` files in the share decide which
  files are ignored, and the agent's don't. `ap apply` says how many it
  skipped, and why.
- A file larger than 512 MiB. `ap apply` says why, and reads none of it.
- A file the agent wrote in place of your directory, when that directory
  holds a git-ignored file or a repository. The directory stays, with what
  it holds, and `ap apply` says why it skipped the file.

## Afterwards

After `ap apply`, the changes still pending are the files it couldn't
apply, because they changed on your side too, or because a write failed.
[`ap discard`](discard.md) removes them. Files it left out on purpose,
such as git-ignored ones, don't stay pending. When the branch import
fails, everything stays pending.

`ap apply`, `ap discard`, `ap rm`, `ap reset`, and `ap build --replace` run
one at a time, even for different runs, because two runs can change the same
file. One that starts while another runs waits for it, and says so on
standard error.

## Output

`ap apply` reports the files it couldn't apply, and the files it skipped,
with the reason. For git-ignored files, it says only how many it skipped.
When it refuses a branch import, it says why.

## Exit status

| Status | When |
|---|---|
| 0 | It applied the changes, and nothing stays pending |
| 1 | Something stays pending, or you gave an agent and several of its runs have pending changes |
| other than 0 | It failed, such as while the run is active |

## Examples

Bring an agent's work back as a branch, then review and merge it:

```sh
ap diff reviewer
ap apply reviewer
git log -p HEAD..ap/reviewer/k3x9q2mf
git merge ap/reviewer/k3x9q2mf
```

Apply one run, when an agent has several with pending changes:

```sh
ap apply k3x9q2mf
```

## See also

- [`ap diff`](diff.md) shows the changes first.
- [`ap discard`](discard.md) throws them away.
- [Your first agent](../../get-started/first-agent.md#bring-them-back)
  applies a run's changes.
- [`SHARE` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#share)
  specifies `ap apply`, with every case.
