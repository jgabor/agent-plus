---
title: Review and apply an agent's changes
description: See what an agent changed, and bring back what you want.
weight: 2
params:
  spec: [ap-rm, ap-ps, ap-stop, ap-diff, ap-apply, ap-discard, ap-reset, share,
    permissions]
---

An agent that works in a copy-on-write share never changes your files. What
it writes is kept apart, as its run's pending changes, until you apply them
or throw them away. This guide takes one run's changes from review to your
repository.

You need:

- an agent, such as the `coder` agent from
  [Run Claude Code or Codex on a repository](run-on-a-repository.md)
- `git` on your host, to bring changes back as a branch

## Before the run

Files the agent hasn't written show your changes live, and that includes
the files git tracks. So a commit, pull, or branch switch that you make
during a run looks to the agent like uncommitted changes, and if it commits
them, they land on its branch. Let the run end before you change the
repository yourself.

Share the repository's main working tree. In a linked worktree, `.git` is a
file that points outside the share, so git doesn't work in the guest, and
`ap apply` brings back files instead of a branch.

## Run the agent

```sh
cd ~/code/my-project
ap run coder --share . -p "Add a --verbose flag to the CLI, with a test."
```

`--share .` is copy-on-write, as every share is unless it says `rw` or
`ro`. When the run ends, its changes stay pending.

## See what changed

```sh
ap diff coder
```

`ap diff` prints the changes as a unified diff, in the form `git diff`
prints, against your files as they are now. It works while the run goes on,
too.

- When the share's root holds a `.git` directory, the first line says how
  many commits the agent's branch would carry.
- A binary file, a mode change, and a symlink each get one line. So does a
  file that `ap apply` would skip, and the line says why.
- Git-ignored files aren't shown. `ap diff` says how many it skipped.
- When a run has more than one copy-on-write share, each share's changes
  start with a line that names its root.

`ap diff` uses no pager and no color, so pipe it to one:

```sh
ap diff coder | less
```

## Pick a run

Given an agent's name, `ap diff`, `ap apply`, and `ap discard` act on the
agent's one run with pending changes. When several runs have them, each
command lists those runs, newest first, and exits 1. Then pass the name of
the run you mean:

```sh
ap diff k3x9q2mf
```

`ap ps -a` lists the runs whose logs are kept, finished ones too. A run has
pending changes once its agent changes a file in a copy-on-write share,
even if it changes the file back.

## Apply them

`ap apply` and `ap discard` refuse while the run goes on, so exit the agent,
or stop the run with `ap stop`. Then:

```sh
ap apply coder
```

What it does depends on the share's root on your host.

### In a git repository

When the share's root holds a `.git` directory, `ap apply` brings the
agent's work back as a new branch, `ap/<agent>/<run>`:

- The branch starts from the commit your `HEAD` was at when the run
  started, and holds the agent's commits.
- Files the agent wrote but didn't commit land as one last commit, whose
  subject is `Uncommitted changes from coder/k3x9q2mf`, and whose author is
  `Agent+ <ap@localhost>`.
- Before the objects move in, your own `git fsck --strict` checks them.
- Your working tree, `HEAD`, index, hooks, and config stay as they were.

When the agent made no commit and left nothing uncommitted, there is no
branch. If the branch already exists, `ap apply` refuses, and everything
stays pending.

Review the branch as you would a stranger's pull request, then merge it,
or delete it:

```sh
git log --stat HEAD..ap/coder/k3x9q2mf
git diff HEAD...ap/coder/k3x9q2mf
git merge ap/coder/k3x9q2mf
```

### In any other directory

When the share's root holds no `.git` directory, `ap apply` writes the
agent's changes into your files, and removes the files it deleted. This
holds even when a repository lies above or below the share.

A file that you changed after the agent first wrote it isn't applied.
`ap apply` reports it, the file stays pending, and `ap apply` exits 1. Look
at it with `ap diff`, make the change yourself if you want it, and then
throw it away with `ap discard`.

### What it never applies

`ap apply` never applies a file inside a `.git` directory or a bare
repository, at any depth, because git runs hooks and config from there on
your host. It never applies a special file, or a symlink whose target
leaves the share, and it skips git-ignored files and files larger than
512 MiB. It says what it skipped, and why.

## Throw them away

```sh
ap discard coder
```

`ap discard` deletes the run's pending changes. Your files stay as they are.

## Keep in mind

- Pending changes outlast the run, so you can review them later. A new run
  starts from your files as they are, not from changes you haven't applied.
- `ap apply` and `ap discard` run one at a time, even for different runs,
  because two runs can change the same file. One that starts while another
  runs waits, and says so.
- `ap rm` and `ap reset` delete pending changes too, so they refuse while
  the agent has any, unless you pass `--force`.

## Let it write directly, or not at all

A `SHARE` line in an Agentfile can end in a mode:

| Mode | When the agent writes | Your files |
|---|---|---|
| copy-on-write, the default | The change waits for `ap apply` | Unchanged until you apply |
| `rw` | The change is made | Changed at once |
| `ro` | The write fails | Unchanged |

An `rw` share skips the review, so keep it for work you would accept
unseen. Here is an Agentfile at the root of a project, which shares the
project read-write, and protects a few paths:

```
AGENT claude
AUTH login
SHARE . rw
PERMISSIONS -write:.husky
PERMISSIONS -write:.github/workflows
PERMISSIONS -read:.env
NETWORK -
POLICY -
```

- `SHARE . rw` shares the Agentfile's directory, and write access is a
  grant, so the first build asks you to approve it.
- In an `rw` share, the files your host acts on stay read-only to the
  agent: `Agentfile`, `Agentfile.lock`, and each repository's `.git`
  config and hooks. Anything else the agent changes, it changes for real,
  including build scripts and hooks kept in the working tree.
- `PERMISSIONS` protects more paths, for every process in the guest. A
  relative path resolves against the working directory, so these rules
  follow the project.

## Next steps

- The [Manuals](../manuals/_index.md) cover shares and `ap apply` in depth.
- The [`ap` commands](../reference/cli/_index.md) have a page for each of
  `ap diff`, `ap apply`, and `ap discard`, and the
  [Agentfile reference](../reference/agentfile/_index.md) an entry for
  `SHARE` and `PERMISSIONS`.
- SPEC.md's
  [`SHARE`](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#share)
  section lists every rule `ap apply` follows.
