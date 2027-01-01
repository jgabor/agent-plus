---
title: Host requirements
description: The hosts that ap runs on, and what each one needs.
weight: 4
params:
  spec: [sources, build, run, ap-attach, share, host-requirements]
---

The host is the machine that you run `ap` on. This page lists what it
needs to build and run agents. [Install ap](../get-started/install.md)
has the KVM and x86_64 CPU checks, and links here for the others.

## Hosts

| Host | Status | Needs |
|---|---|---|
| Linux x86_64 | v0.1.0 | Read and write access to `/dev/kvm` |
| macOS 15 or newer on Apple Silicon | v0.1.0 | Hypervisor.framework, and an `ap` signed with its entitlement |

v0.1.0 isn't out yet. It will support these two hosts. A preview for Linux
x86_64 may come before it. The
[releases page](https://github.com/jgabor/agent-plus/releases) has each
preview that is out.

After v0.1.0, `ap` will run on two more hosts. Linux arm64 will need read
and write access to `/dev/kvm`, and Windows x86_64 will need Windows
Hypervisor Platform turned on. Support for macOS on Intel isn't planned.

On Linux, this prints `ok` when your user can use KVM:

```sh
test -r /dev/kvm && test -w /dev/kvm && echo ok
```

On Linux, a run with a share or persisted state, such as a sign-in that
`AUTH login` keeps, also needs Linux 5.19 or newer with Landlock on. `ap` uses
Landlock to keep the process that serves your files from reaching any others.
Without it, the run fails before the harness starts, and the error says what it
needs. Run `uname -r` to see your kernel's version. Where the kernel shows its
security modules, this prints `landlock` when it is on:

```sh
grep -o landlock /sys/kernel/security/lsm
```

The guest's CPU architecture is always the host's, so an x86_64 host runs
x86_64 agents, and an arm64 host runs arm64 agents. Debian builds the same
packages for both.

## macOS

`ap` runs its VMs with Hypervisor.framework, which is part of macOS. macOS 15
is the first version whose framework has an interrupt controller for arm64
guests, so older ones can't run `ap`'s VMs. This prints your version:

```sh
sw_vers -productVersion
```

macOS lets `ap` start a VM only when its code signature has the
`com.apple.security.hypervisor` entitlement. The signature can be an ad hoc
one, which takes no Apple account. Without the entitlement, a command that
starts a VM fails, and says that `codesign` adds it. This shows the
entitlements of the `ap` on your `PATH`:

```sh
codesign --display --entitlements - "$(command -v ap)"
```

`ap` confines the process that runs a VM with macOS's sandbox, and a process
can enter only one. So a command that starts a VM fails inside another
sandbox, such as one that `sandbox-exec` starts, or one that a coding agent
runs its commands in. Run `ap` outside it.

When a Mac sleeps, its runs pause, and they go on when it wakes. `ap` doesn't
keep a Mac awake. To keep yours from idling to sleep during a long run, start
the run with macOS's own `caffeinate`:

```sh
caffeinate -i ap run my-agent
```

## CPU

graviola, the TLS library in `ap`, needs these CPU features:

- **x86_64:** AES-NI, SSSE3, AVX, AVX2, ADX, BMI2, and PCLMULQDQ. Intel
  Broadwell and AMD Zen, and newer CPUs, have them.
- **arm64:** AES, SHA2, PMULL, and NEON, the ARMv8 crypto extensions.
  Apple M1 and newer have them. A Raspberry Pi 4 doesn't.

On Linux x86_64, this prints a line for each of the seven features that
your CPU has, so it prints seven lines when it has them all:

```sh
grep -o -w -E 'aes|ssse3|avx|avx2|adx|bmi2|pclmulqdq' /proc/cpuinfo | sort -u
```

## git

`ap` runs the `git` on your host for two jobs:

- `ap build` fetches each remote source with it. A remote source is any
  source but a local path, such as a plugin on GitHub. Without `git`, a
  build with a remote source fails, and says that it needs `git`.
- `ap apply` imports an agent's work with it, as a new branch, when the
  share's root holds a `.git` directory. Without `git`, the import fails,
  `ap apply` says so, and the changes stay pending.

Otherwise, `ap build` needs nothing beyond `ap`. It assembles layers, and
never runs a compiler, so an Agentfile with no remote source builds with
`ap` alone.

## A desktop window

`ap run --gui` and `ap attach --gui` show the desktop of an agent whose
`OS` is `desktop` in a window on your host. On Linux, `ap` draws that
window through Wayland alone, so they need a Wayland session. In a session
with no Wayland socket, `ap run --gui` fails with status 125 before the run
starts, and says that it needs one. `ap attach --gui` fails with status
125 there too.
