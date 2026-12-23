---
title: ap boot
description: Boot a bare machine with no agent, to check that VMs work.
weight: 21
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
| `--timeout <n>` | Set the machine's timeout. Time that job control holds `ap boot` suspended for more than two seconds doesn't count toward it |

## Output

Without a command, `ap boot` prints the machine's kernel release, and
powers the machine off. With a command, it shows what the command prints.

## Exit status

| Status | When |
|---|---|
| 0 | Without a command, the machine booted |
| the command's | With a command, the command ran, and exited |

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
