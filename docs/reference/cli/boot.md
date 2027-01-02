---
title: ap boot
description: Boot a bare machine with no agent, to check that VMs work.
weight: 22
params:
  spec: [ap-boot]
---

`ap boot` boots a bare machine, with no agent and no harness. It is a quick
way to see that your host can start `ap`'s VMs, or to run one command in
one.

## Synopsis

```
ap boot [--timeout <n>] [-- <command> [<arg>...]]
```

## Arguments

| Argument | Meaning |
|---|---|
| `<command>` | A command to run in the machine. It follows `--` |
| `<arg>` | Each argument to pass to it |

## Options

| Option | Meaning |
|---|---|
| `--timeout <n>` | Give the machine `<n>` seconds to finish. The default is 30. Time that job control holds `ap boot` suspended for more than two seconds doesn't count toward it |

## Output

Without a command, `ap boot` prints the machine's kernel release, and
powers the machine off. With a command, it shows what the command prints.

When the timeout runs out, `ap boot` stops the machine, and says so on
standard error.

## Exit status

| Status | When |
|---|---|
| 0 | Without a command, the machine booted |
| the command's | With a command, the command ran, and exited |
| 124 | The timeout ran out, and `ap boot` stopped the machine |
| 125 | `ap boot` failed for any other reason, such as when it can't start a VM. It says why on standard error |

## Examples

Check that a machine boots:

```sh
ap boot
```

Run one command in a bare machine:

```sh
ap boot -- uname -a
```

## See also

- [Host requirements](../host-requirements.md) lists what your host needs.
- [`ap boot` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#ap-boot)
