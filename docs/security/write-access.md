---
title: Write access
description: Shares whose files the agent changes directly, with rw.
weight: 4
params:
  spec: [grants, share, permissions]
---

A share is copy-on-write by default. The agent's writes are kept apart, as
the run's pending changes, and your files change only when you run
`ap apply`. A share with `rw` lets the agent change your files directly.
That is a grant, wherever the share's source is.

## What asks for it

`SHARE` with `rw` as its last word:

```
SHARE ./out rw
SHARE /var/log/output.log rw
```

`ap run --share <directory>` is always copy-on-write, so it never asks for
write access.

The [Agentfile reference](../reference/agentfile/_index.md) will have an
entry for `SHARE`.

## What it lets through

In an `rw` share, a write changes your file at once. Nothing is pending,
so `ap diff`, `ap apply`, and `ap discard` don't cover it, and there is
nothing to review before it lands.

Some entries stay read-only to the agent, because your host acts on them:

- An entry named `Agentfile` or `Agentfile.lock` can't be created,
  changed, removed, or renamed, so the agent can't change what a later
  build does.
- An entry named `.git` can't be created, removed, or renamed, and can't
  be changed when it is a file, as in a linked worktree.
- In every git directory, `config`, `config.worktree`, `commondir`,
  `gitdir`, and `hooks/` are read-only, because git runs hooks and
  configured commands on your host. Nothing the agent writes can become a
  git directory or a bare repository either.
- A file with more than one hard link can't be changed in place, because
  another of its names may be one of these.

These names match whatever their case. A change that these rules refuse
fails with an `Operation not permitted` error.

The agent also can't make a device, a FIFO, or a socket, change a file's
owner, or set an extended attribute.

Anything else the agent changes in an `rw` share, it changes for real.
That includes files that your tools run later, such as build scripts, and
hooks kept in the working tree, such as `.husky`.

## What `ap build` shows

The list names each share that has `rw`. A later build asks again when a
share gains `rw` that it didn't have. A change from `rw` to copy-on-write or
`ro` only narrows the grant, so it doesn't ask.

## Keeping it narrow

- Leave shares copy-on-write, and review the agent's changes with
  `ap diff` before you `ap apply` them.
- Use `rw` for a directory that only holds output, such as `./out`, not
  for a project that holds scripts your tools run.
- Use `ro` when the agent only reads.
- Protect the files your tools run, with `PERMISSIONS`:

  ```
  SHARE . rw
  PERMISSIONS -write:.husky
  PERMISSIONS -write:.github/workflows
  ```

## See also

- [`SHARE` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#share)
- [`PERMISSIONS` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#permissions)
- [Host paths](host-paths.md), for a share outside the Agentfile's
  directory.
