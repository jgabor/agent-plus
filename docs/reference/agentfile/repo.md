---
title: REPO
description: Clone a git repository into the image, at a pinned commit.
weight: 12
params:
  spec: [paths, sources, grants, build, run, repo, share]
---

```
REPO <source> [<dest>] [history]
```

`REPO` clones a git repository into the image, at a commit that the
lockfile pins.

| Phase | Repeatable |
|---|---|
| build | yes |

## Example

```
REPO torvalds/linux
REPO jgabor/agent-plus history
REPO https://codeberg.org/forgejo/forgejo ~/src/forgejo
```

- The first line clones Linux to `~/git/linux`, with only the commit the
  lockfile pins.
- The second clones Agent+ to `~/git/agent-plus`, with its full history.
- The third clones Forgejo from Codeberg to `~/src/forgejo`.

## How it clones

- `<source>` is a [source](sources.md) for a whole repository. `ap build`
  resolves its ref to a commit, and the lockfile records it.
- By default, `REPO` keeps only that commit, a clone of depth 1. Git LFS
  pointers stay unresolved, and submodules aren't fetched. `history` keeps
  the full history.
- The clone's `origin` is the source's repository. When the ref names a
  branch, the clone is on that branch, and tracks it on `origin`.
  Otherwise, its `HEAD` is detached at the commit.
- In the guest, the repository belongs to the user `agent`. A directory
  that `REPO` makes above it, outside `/home/agent`, belongs to root.
- When the repository is the Agentfile's only directory from `SHARE` or
  `REPO`, the harness starts in it, unless `WORKDIR` or `ap run --share`
  says otherwise (see [`WORKDIR`](workdir.md)).

## Keeping the agent's work

The repository is part of the image, so the agent's changes to it are
gone when the run ends. To keep work, have the agent push it, where
`NETWORK` and a [`SECRET`](secret.md) allow, or have it work in a
[`SHARE`](share.md) instead.

With [`PERSIST home`](persist.md), the agent's copy is kept between runs.
It is replaced or kept whole, never file by file.

- When a rebuild moves the `REPO` to a new commit, the next run starts
  from the new commit, unless the agent left work in its copy.
- Work means a moved `HEAD`, new commits, branches, tags, or stashes, or
  files that differ from `HEAD` and that git doesn't ignore. Commits that
  the agent only fetched count too, and so do files in a submodule and a
  linked worktree.
- `ap` reads what git ignores from the repository's `.gitignore` and
  `.git/info/exclude` files, and from a `~/.config/git/ignore` that the
  agent wrote. It reads no git config.
- With work, the agent keeps its copy, at the old commit. To move it to
  the new commit, have the agent pull, or delete all of the agent's
  persisted state with `ap reset <agent>`. Until then, it stays the agent's
  copy through every rebuild. It hides a new repository beneath it. A copy
  that the agent deleted stays deleted, and a run that would start in it
  fails until you add a `WORKDIR` or run `ap reset <agent>`.
- When a rebuild removes the `REPO`, the repository goes too, unless the
  agent left work in it. Files that the agent itself made at a new `REPO`'s
  path stay in the repository's place.
- `ap` reads the agent's repository with its own code. It never runs the
  repository's hooks, or uses its config or attributes. A repository that
  it can't read within its limits counts as one with work.

## Defaults

- Without `<dest>`, the repository lands in `~/git/<name>`, where `<name>`
  is the repository's name without a final `.git`.
- Without `history`, only the pinned commit is kept.

## Errors

- a source with a subdirectory, because `REPO` clones a whole repository
- two repositories with the same name and no `<dest>`. Give one of them a
  destination.
- a repository with an object or a pack index larger than 512 MiB, or
  with pack indexes larger than 512 MiB in all
- a clone that would take more than 4 GiB in its layer. Each file,
  directory, and symlink, those in `.git` too, counts its size in whole
  blocks of 4 KiB, and at least one block.
- a destination, given or by default, that overlaps another destination,
  or a reserved path (see [Paths](paths.md#destinations-that-are-errors))

The errors about size name the source.

## Grant

`REPO` asks for no grant of its own. A private source needs your git
credentials, and a local source outside the
[build context](paths.md#host-paths) needs your approval, as
[Sources](sources.md) says. Both are
[grants](../../get-started/concepts.md#grants).
