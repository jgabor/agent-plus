---
title: ap build
description: Build an agent's image from its Agentfile.
weight: 3
params:
  spec: [overview, sources, grants, build, ap-build, agent, seal]
---

`ap build` reads an Agentfile, and writes the agent's image into your local
store.

## Synopsis

```
ap build [options] [path]
```

## Arguments

| Argument | Meaning |
|---|---|
| `path` | The directory that holds the Agentfile. The default is the current directory |

## Options

| Option | Meaning |
|---|---|
| `-t <name>` | Name the image `<name>`, instead of after the Agentfile's directory |
| `--replace` | Take over a name that was built from another directory, such as after you moved the Agentfile |
| `--strict` | Make every warning an error |
| `--approve=<file>` | Approve exactly the grants listed in `<file>`, and ask nothing |
| `--exe` | Export the agent as a standalone executable |
| `--include-proprietary` | With `--exe`, embed proprietary harness layers too |

## Names

An image is named after the directory that holds its Agentfile, unless you
pass `-t`. A name is 1 to 63 lowercase letters, digits, and `-`, and starts
and ends with a letter or a digit, so it also works in a git branch name. A
directory whose name doesn't fit needs `-t`.

The store remembers which directory each name was built from. Building
another directory under a name that is taken is an error. If you moved the
directory, `--replace` takes over the name, and keeps the agent's persisted
state. History and pending changes for paths under the old directory move
to the new one.

## What it does

- It reports every error it can find in the Agentfile itself. An error that
  depends on your host at run time, such as an unset variable, fails the
  run instead.
- It makes one layer for each build instruction, keyed by the instruction,
  its arguments, and what they resolved to, such as a commit or a file's
  hash. Only a layer whose key changed is built again. A last, small layer
  holds the harness's configuration, which the adapter renders.
- It keeps each layer once in the store, by the digest of its content, and
  every agent shares it. So the OS image and a harness download only once.
  A download that ends early starts over, at most 3 more times.
- It fetches remote sources with the `git` on your host, over `https` or
  `ssh` only. A private source uses your git credentials, on your host and
  only during the build. That is a grant, which it asks you for the first
  time a fetch without them fails.
- It writes `Agentfile.lock` beside the Agentfile, with the exact harness
  version, the OS image, the commit of every source, and the digest of
  every file it downloads. Later builds reuse what the lockfile records,
  until you run [`ap update`](update.md). It refuses a lockfile that records
  an OS image older than the oldest one it builds with, and says to run
  `ap update`.
- The adapter writes `SYSTEM`, `PLUGIN`, `SKILL`, and `MCP` into the
  harness's own files. What it can't translate is a warning, and `--strict`
  makes it an error.
- It checks that every share's source exists, and records whether it is a
  file or a directory. A missing source is an error.
- It never runs a compiler. An Agentfile with no remote source needs
  nothing but `ap` to build.

## Grants

The first build of an Agentfile lists its grants, and asks you to approve
them. A later build asks again when a grant widens, whoever changed the
Agentfile, and shows what changed. A build that only narrows grants, or
touches none, doesn't ask. The approval belongs to the Agentfile's path, so
another directory never inherits it.

Without a terminal, a build that needs approval fails. In CI, pass
`--approve=<file>`. The file lists grants in the form that
[`ap inspect --grants`](inspect.md) prints, and the build fails if the
Agentfile asks for more. Keep the file where the code under test can't
change it.

## Executables

`--exe` exports the agent as a standalone executable. It leaves
proprietary harness layers, such as Claude Code, out, and the executable
downloads them the first time it runs. It keeps sealed layers, so an
executable you hand over keeps its `SEAL` secrets.

`--include-proprietary` embeds the proprietary layers, for your own use
offline, with a notice that the file must not be shared.

## Output

`ap build` lists the grants it asks you to approve, and what changed in
them. It prints the Agentfile's errors, and its warnings, such as what the
adapter couldn't translate.

It also lists the hosts that plugins and MCP servers declare, such as a
remote MCP server's URL. The list goes to standard output, after a line
for each layer, with a line for each host in alphabetical order:

```
host mcp.context7.com, which NETWORK denies. Allow it with NETWORK +mcp.context7.com
host mcp.example.com
```

- A host that the network policy would deny gets a rule for that exact
  host on its line. Where no rule for the host alone would allow it, such
  as under `NETWORK -mcp.context7.com`, its line says so.
- A host on the guest's own loopback, such as `localhost`, gets no rule,
  because a connection to it never leaves the guest.
- A host that a variable stands for, as in `https://${MCP_HOST}/mcp`,
  isn't listed, because only a run knows it. Neither is the host of a
  server that the harness doesn't register, such as an `sse` server on
  Codex.

`ap build` never adds a rule itself.

## Exit status

| Status | When |
|---|---|
| 0 | It built the image |
| other than 0 | It failed, such as on an error in the Agentfile, a warning under `--strict`, a missing share source, or a grant that you didn't approve |

## Examples

Build the Agentfile in the current directory:

```sh
ap build
```

Build another directory, under a name of your own:

```sh
ap build -t reviewer ./agents/review
```

Approve grants in CI. First, on your machine, save the grants you
approved:

```sh
ap inspect reviewer --grants > reviewer.grants
```

Then the CI job builds with exactly those:

```sh
ap build --approve=reviewer.grants -t reviewer ./agents/review
```

## See also

- [`ap update`](update.md) resolves versions and refs again.
- [`ap inspect`](inspect.md) shows an agent's layers and grants.
- [Concepts](../../get-started/concepts.md#images-and-layers) explains
  images, layers, and grants.
- [Build in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#build)
