---
title: Host paths
description: Your files outside the Agentfile's directory, which an agent gets.
weight: 3
params:
  spec: [text-values, paths, sources, grants, build, add, share, permissions]
---

The directory that holds an Agentfile is its build context. An Agentfile
can name files in it without a grant. A path outside it, on your host, is a
grant.

## What asks for it

Four things in an Agentfile name host paths:

| Instruction | What it does with the path | Example |
|---|---|---|
| `SYSTEM` or `PROMPT`, with a bare path | Reads the file at build time, into the image | `SYSTEM ~/prompts/reviewer.md` |
| `ADD` | Copies the file or directory at build time, into the image | `ADD ~/fixtures/db.sqlite` |
| A local source, in `REPO`, `PLUGIN`, `SKILL`, or `MCP` | Copies the directory at build time, into the image | `PLUGIN ../my-plugin` |
| `SHARE` | Shares the file or directory with every run, live | `SHARE ~/notes ro` |

A relative path resolves against the build context, `~/` is your home
directory on the host, and an absolute path is used as it is. `ap` checks
whether a path is inside the build context only after it resolves `.` and
`..` and follows symlinks. So a symlink in the build context that leads
outside it counts as outside.

The [Agentfile reference](../reference/agentfile/_index.md) will have an
entry for each instruction.

## What it lets through

A path that the build reads becomes part of the image. The agent gets the
file's content as it was when you built, and never sees your file itself.
When `ADD` copies a directory, it copies symlinks in it as symlinks,
without following them, skips devices, sockets, and FIFOs, and skips the
files that the directory's `.gitignore` files ignore.

A share gives the agent a live view of your file or directory while it
runs. The agent sees only what is under the share's root. A symlink in the
share resolves inside the VM, never on your host, so it can't lead the
agent to your other files. By default, the agent's writes are kept apart,
and your files change only when you run `ap apply`. With `ro`, writes
fail. With `rw`, they change your files at once, which is a grant of its
own, [write access](write-access.md).

## What `ap build` shows

The list names each host path outside the build context. A path is
approved by where it leads on your host, after `ap` follows symlinks.

A later build asks again for:

- a path outside the build context that you haven't approved
- an approved path whose canonical location changed, for example because
  a directory in the path became a symlink

## At every run

A share's source resolves again when a run starts, so `ap` checks shares
at every run too:

- If a share's source now leads somewhere you haven't approved, the run
  asks you before the VM starts.
- The build context is pinned. `ap build` records its canonical path, and
  a run with a relative `SHARE` fails if that path no longer leads to
  itself. Otherwise, an agent that could write to the directory above the
  build context could put a link to `~` in its place, and `SHARE .` would
  share your home without asking.
- After each check, `ap` opens the path it checked, refusing symlinks on
  the way, and reads or shares it only through what it opened. If a
  symlink is swapped in after the check, the build or run fails instead of
  following it.

## Keeping it narrow

- Keep what the agent needs in the build context, so the Agentfile asks
  for no host path.
- Share the directory the agent works in, not one above it, and use `ro`
  when the agent only reads.
- For one run, `ap run --share <directory>` shares a directory without a
  line in the Agentfile.
- Keep files inside a share out of reach with `PERMISSIONS`, such as
  `PERMISSIONS -read:.env`.
- Never use `ADD` for credentials. Use a [secret](secrets.md).
- In an Agentfile you didn't write, look for paths that start with `~/`,
  `/`, or `../`.

## See also

- [Text values in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#text-values),
  for a bare path in `SYSTEM` or `PROMPT`.
- [Paths in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#paths)
- [Sources in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#sources),
  for a local source.
- [`ADD` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#add)
- [`SHARE` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#share)
- [Shares](../get-started/concepts.md#shares) in Concepts.
