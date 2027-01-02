---
title: Install ap
description: How to get ap, and what your machine needs to run it.
weight: 2
params:
  spec: [sources, build, agent, harnesses, host-requirements]
---

v0.1.0 isn't out yet. It will ship `ap` as one binary for each supported
host, and the [roadmap](https://github.com/jgabor/agent-plus/issues/158) shows
how far it is. Until then, you can get `ap` in two ways:

- **From a preview.** One may come before v0.1.0, for Linux x86_64. The
  [releases page](https://github.com/jgabor/agent-plus/releases) has each
  preview that is out, with its own `install.sh`. Download that file, and run
  `sh install.sh`. It puts that preview's `ap` in `~/.local/bin`, and says so
  when that directory isn't on your `PATH`.
- **From `main`.** On Linux x86_64 and macOS on Apple Silicon, build it with
  `cargo install`, as the
  [README](https://github.com/jgabor/agent-plus#install) says.

`ap` is a single binary, with its own virtual machine monitor. It
downloads the OS image and the harness the first time an agent needs them.
This page walks through what else your machine needs.

## What a preview lacks

These pages describe v0.1.0. A preview can't do these parts of it yet:

- **Run an agent on a Mac.** `ap run` fails on macOS before the agent starts.
  So a preview is for Linux x86_64, even though its `install.sh` also installs
  `ap` on a Mac.
- **Export every agent.** `ap build --exe` refuses an agent that uses Claude
  Code or Antigravity, or that has a `SEAL`. It says what is not built yet.
- **Run an agent with a `SEAL`.** A run can't open a `SEAL` value, so `ap`
  refuses the agent, and says what is not built yet.

## Hosts

[Host requirements](../reference/host-requirements.md#hosts) lists the
hosts that `ap` runs on, and what each one needs.

An agent's machine has the same CPU architecture as your host, so an
x86_64 host runs x86_64 agents.

On Linux, check that your user can use KVM:

```sh
test -r /dev/kvm && test -w /dev/kvm && echo ok
```

If it prints nothing, your distribution's documentation says how to get
access. Often, it is by adding your user to the `kvm` group.

On Linux, a run with a share or persisted state also needs Linux 5.19 or
newer with Landlock on.
[Host requirements](../reference/host-requirements.md) says how to check.

On Linux, `ap run --gui`, which shows an agent's desktop in a window, also
needs a Wayland session.

A Mac needs macOS 15 or newer on Apple Silicon, and an `ap` whose code
signature has the `com.apple.security.hypervisor` entitlement.
[Host requirements](../reference/host-requirements.md#macos) says how to
check both.

## CPU

`ap` needs a reasonably modern CPU, because of the cryptography that its
TLS library uses. [Host requirements](../reference/host-requirements.md#cpu)
lists the features it needs, and the CPUs that have them.

On Linux x86_64, this prints a line for each of those features that your
CPU has, and it should print seven:

```sh
grep -o -w -E 'aes|ssse3|avx|avx2|adx|bmi2|pclmulqdq' /proc/cpuinfo | sort -u
```

## git

`ap` runs the `git` on your host for two jobs:

- `ap build` fetches a remote source with it, such as a plugin or a
  repository from GitHub. A build that needs one fails without `git`, and
  says so. An agent with no remote source builds without it.
- `ap apply` uses it to import an agent's work into your repository, as a
  branch.

## What ap downloads

`ap build` downloads what an agent needs into your local store: the OS
image, the kernel, and the harness. Each is downloaded once, however many
agents use it.

Claude Code and Antigravity are proprietary, so `ap` never ships them.
`ap build` downloads the one an agent needs from its vendor, on your
machine, and checks it against the agent's lockfile.

## Next steps

[Your first agent](first-agent.md) builds and runs an agent.
