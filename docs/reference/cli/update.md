---
title: ap update
description: Resolve an agent's versions and sources again, and rebuild it.
weight: 4
params:
  spec: [sources, grants, build, ap-update, agent, os, model, seal]
---

`ap update` builds an agent as [`ap build`](build.md) does, but resolves
its versions and sources again, instead of reusing what `Agentfile.lock`
records.

## Synopsis

```
ap update [options] [dir]
```

## Arguments

| Argument | Meaning |
|---|---|
| `dir` | The directory that holds the Agentfile. The default is the current directory |

An agent's name isn't an argument. To update an agent that you built with
`-t`, pass its directory, and the same `-t`.

## Options

[`ap build`](build.md) says more about each option.

| Option | Meaning |
|---|---|
| `-t <name>` | Name the image `<name>`, instead of after the Agentfile's directory |
| `--replace` | Take over a name that was built from another directory |
| `--strict` | Make every warning an error |
| `--approve=<file>` | Approve exactly the grants listed in `<file>`, and ask nothing |

## What it does

`ap build` reuses the lockfile's resolutions, so an agent stays on the same
harness version, OS image, and source commits from one build to the next.
`ap update` resolves them again:

- A harness channel, such as `AGENT claude:latest` or `AGENT claude:stable`,
  resolves to the version the channel names now. An `AGENT` line that names
  an exact version keeps the digest that the lockfile records for it.
- The OS image updates too. Images are versioned with `ap` releases, so
  security fixes in the OS, including Chromium's, reach an agent when you
  update it to an image that has them.
- Every ref in a source, such as a branch, resolves to its commit now.
- Each [`SEAL`](../agentfile/seal.md) value is sealed again. With no
  recipients file, `ap update` asks for a passphrase, so it needs a terminal.

It then writes the new resolutions into `Agentfile.lock`, and rebuilds the
agent. It also drops the lockfile's `MODEL` line, which records the model a
session used, so the next session records the model again.

## Output

`ap update` rebuilds the agent, so it prints what `ap build` prints.

## Exit status

| Status | When |
|---|---|
| 0 | It resolved the agent again, and rebuilt it |
| other than 0 | It failed, as `ap build` can |
| 1 | It updated the agent, and kept it and its `Agentfile.lock`, but couldn't write its output. It says so on standard error |

## Examples

Move an agent to what its harness channel and its sources' refs name
now:

```sh
ap update
```

Update an agent named `reviewer` from any directory:

```sh
ap update -t reviewer ~/agents/review
```

`ap build` says to run `ap update` when the lockfile records an OS image
older than the oldest one it builds with.

## See also

- [`ap build`](build.md) builds from what the lockfile records.
- [Build in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#build)
