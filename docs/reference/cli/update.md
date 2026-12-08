---
title: ap update
description: Resolve an agent's versions and sources again, and rebuild it.
weight: 3
params:
  spec: [build, ap-update, agent, os, model]
---

`ap update` builds an agent as [`ap build`](build.md) does, but resolves
its versions and sources again, instead of reusing what `Agentfile.lock`
records.

## Synopsis

```
ap update [options] [path]
```

`ap update` takes the arguments and options of [`ap build`](build.md).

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

It then writes the new resolutions into `Agentfile.lock`, and rebuilds the
agent. It also drops the lockfile's `MODEL` line, which records the model a
session used, so the next session records the model again.

## Output

`ap update` prints what `ap build` prints.

## Exit status

| Status | When |
|---|---|
| 0 | It resolved the agent again, and rebuilt it |
| other than 0 | It failed, as `ap build` can |

## Examples

Update the agent whose Agentfile is in the current directory:

```sh
ap update
```

Update an agent in another directory:

```sh
ap update ./agents/review
```

`ap build` says to run `ap update` when the lockfile records an OS image
older than the oldest one it builds with.

## See also

- [`ap build`](build.md) builds from what the lockfile records.
- [Build in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#build)
