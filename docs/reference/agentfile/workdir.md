---
title: WORKDIR
description: Choose the directory the harness starts in.
weight: 22
params:
  spec: [paths, run, workdir, permissions]
---

```
WORKDIR <path>
```

`WORKDIR` sets the directory the harness starts in.

| Phase | Repeatable |
|---|---|
| run | no |

## Example

```
SHARE ./app
REPO torvalds/linux
WORKDIR ~/app/packages/web
```

The harness starts in a subdirectory of the share. Without `WORKDIR`, it
would start in `/home/agent`, because the Agentfile has two directories.

## Why it matters

A harness reads a project's instructions, settings, and MCP servers from
its working directory, so where it starts decides which project it sees.
Claude Code also keeps its session history by the working directory's
path.

## Where the harness starts

The harness starts in the first of these that applies:

1. the share from `ap run --share`
2. the `WORKDIR`
3. the Agentfile's only directory from `SHARE` or `REPO`
4. `/home/agent`

So you need `WORKDIR` only to start somewhere else.

- `<path>` is a [guest path](paths.md#guest-paths), so `~/` and a
  relative path resolve under `/home/agent`. It can be a subdirectory of
  a share or a repository.
- A relative [`PERMISSIONS`](permissions.md) rule resolves against the
  working directory.
- A headless Codex run can start in a directory that isn't a git
  repository, such as `/home/agent`, because the adapter passes
  `codex exec --skip-git-repo-check`.

## Defaults

Without `WORKDIR`, the harness starts in the Agentfile's only directory
from `SHARE` or `REPO`, or else in `/home/agent`.

## Errors

- a second `WORKDIR` line
- a path that isn't a directory when the run starts, which fails the run.
  The error names the path, and `ap` doesn't make it.

## Grant

`WORKDIR` asks for no grant.
