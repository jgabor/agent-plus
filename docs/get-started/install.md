---
title: Install ap
description: What your machine needs to run ap, and when you can get it.
weight: 2
params:
  spec: [sources, build, agent, harnesses, host-requirements]
---

Agent+ has no release yet. On Linux x86_64, you can build `ap` from `main`
with `cargo install`, as the
[README](https://github.com/jgabor/agent-plus#install) says. The first
release, v0.1.0, will ship `ap` as one binary for each supported host, and
this page will say how to install it. Until then, the
[roadmap](https://github.com/jgabor/agent-plus/issues/158) shows how far
v0.1.0 is.

`ap` is a single binary, with its own virtual machine monitor. It
downloads the OS image and the harness the first time an agent needs them.
This page lists what else your machine needs.

## Hosts

| Host | When | Needs |
|---|---|---|
| Linux x86_64 | v0.1.0 | read and write access to `/dev/kvm` |
| macOS on Apple Silicon | v0.1.0 | Hypervisor.framework, which is part of macOS |
| Linux arm64 | next | read and write access to `/dev/kvm` |
| Windows x86_64 | next | Windows Hypervisor Platform turned on |
| macOS on Intel | not planned | |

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

## CPU

`ap` needs a reasonably modern CPU, because of the cryptography that its
TLS library uses.

- **x86_64:** AES-NI, SSSE3, AVX, AVX2, ADX, BMI2, and PCLMULQDQ. In
  practice, that is Intel Broadwell or AMD Zen, and newer.
- **arm64:** the ARMv8 crypto extensions, which are AES, SHA2, PMULL, and
  NEON. Apple M1 and newer have them. A Raspberry Pi 4 doesn't.

On Linux x86_64, this prints each of the seven that your CPU has, and all
seven should be there:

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
