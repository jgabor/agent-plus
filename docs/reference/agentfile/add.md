---
title: ADD
description: Copy a file or directory from your host into the image.
weight: 11
params:
  spec: [paths, grants, add]
---

```
ADD <src> [<dest>]
```

`ADD` copies a file or directory from your host into the image, when you
run `ap build`.

| Phase | Repeatable |
|---|---|
| build | yes |

## Example

```
ADD ./fixtures/database.sqlite
ADD ./prompts /opt/prompts
```

The first line copies the file to `~/fixtures/database.sqlite` in the
guest, by the [mirror rule](paths.md#the-mirror-rule). The second copies
the directory to `/opt/prompts`.

## How it copies

- `<src>` is a [host path](paths.md#host-paths), and `<dest>` a guest
  path.
- What `ADD` copies is part of the image. When the agent changes it, the
  change goes to the run's scratch space, and is gone when the run ends,
  unless [`PERSIST home`](persist.md) keeps it.
- In the guest, what `ADD` copies belongs to the user `agent`, and keeps
  its read, write, and execute bits from your host. A directory that `ADD`
  makes above it, outside `/home/agent`, belongs to root.
- `ap` follows a symlink that you name as `<src>`. Inside a directory, it
  copies symlinks as symlinks, and never follows them. It skips devices,
  sockets, and FIFOs, with a warning.
- When `<src>` is a directory, `ap` skips the files that the `.gitignore`
  files inside it ignore. Like git, it never applies them to a `.git`, so
  the copy of a repository keeps its branches and tags. A file you name as
  `<src>` is always copied.

`ADD` can put any file in the image, but never use it for a credential.
Use [`SECRET`](secret.md), which keeps the value out of the agent's
reach.

## Defaults

Without `<dest>`, the [mirror rule](paths.md#the-mirror-rule) decides
where the copy lands.

## Errors

- a relative `<src>` that leaves the build context, such as `../shared`,
  with no `<dest>`
- a destination, given or by default, that equals or contains another
  destination, or lies inside one, from any instruction. So `ADD ./git`
  collides with `REPO`'s `~/git/<name>`.
- a destination, given or by default, that equals, contains, or lies
  inside a reserved path, such as `/etc` or `~/.claude`

[Paths](paths.md#destinations-that-are-errors) lists the reserved paths.

## Grant

A `<src>` outside the [build context](paths.md#host-paths) is a
[grant](../../get-started/concepts.md#grants).
