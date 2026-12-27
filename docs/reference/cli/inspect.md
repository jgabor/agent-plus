---
title: ap inspect
description: Show an agent's layers and grants, and what its network allows.
weight: 6
params:
  spec: [grants, ap-inspect, network]
---

`ap inspect` shows what an agent is made of, and what you approved for it.
With `--network`, it says whether the agent may reach a destination,
without a run.

## Synopsis

```
ap inspect [--grants | --network=<destination>] <agent>
```

## Arguments

| Argument | Meaning |
|---|---|
| `<agent>` | The agent's name, as [`ap ls`](ls.md) lists it |

## Options

| Option | Meaning |
|---|---|
| `--grants` | Print only the approved grants, in the form that `--approve=<file>` reads |
| `--network=<destination>` | Say whether the agent may reach `<destination>`, and which rule decides |

`--grants` and `--network` together are bad usage.

## Output

Without an option, `ap inspect` shows the agent's layers, and the grants
you approved for it: its shares, the host environment variables it reads,
its secrets, your git credentials, its network policy, and the agents it
may call.

With `--grants`, it prints the approved grants, in the form that
`ap build --approve=<file>` and `ap run --approve=<file>` read. Save it to
a file, and a build in CI approves exactly those grants.

With `--network=<destination>`, it prints one line: `+` or `-`, the
destination as you wrote it, and the rule that decides. It names the rule
as [`ap logs`](logs.md) names one, such as the `NETWORK` line that decides,
the default, or the harness's hosts.

```
$ ap inspect myagent --network=https://gist.github.com/x
- https://gist.github.com/x  NETWORK -gist.github.com
```

## Destinations

Write a destination as a `NETWORK` rule writes one, without its sign: a
URL, a host, a host with a port, or an address, with or without a port.

- `ap inspect` decides from the agent's approved rules and its harness's
  hosts, as a run with no `--network` flag does.
- It starts no VM, resolves no name, and connects nowhere.
- A destination without a port meets only the rules that apply to every
  port. A URL without a port has its scheme's port, such as 443 for
  `https`.
- For a URL on a host that has URL rules, it reads the path as the proxy
  does. So a path that the proxy denies for its form, such as one with
  `%2F`, is denied here too.
- For an address, it gives what the IP rules and your host's loopback
  decide.
- For a name, it gives the decision by name. When that is `+`, it adds a
  note on standard error: a run can still deny the connection, when your
  host's resolver gives the name no address, by an IP rule, your host's
  loopback, cloud metadata, or a local address, for the address the name
  resolves to, or by the name check. For a host with URL rules, asked about
  without a URL, it also names a `-` URL rule, the request path, and, for
  traffic that isn't HTTP, the host's URL rules. For any other host asked
  about without a URL, it also names the host's decryption when that denies
  UDP, such as QUIC, on the port you give, or on any port if you give none.

A destination with a sign, such as `+github.com`, is bad usage, and the
message says that a rule for one run goes in `ap run --network`. So is a
destination that `ap inspect` can't read.

## Exit status

| Status | When |
|---|---|
| 0 | It showed the agent. With `--network`, the agent may reach the destination |
| 1 | It couldn't show the agent, such as when it doesn't exist. With `--network`, the agent may not reach the destination |
| 125 | With `--network`, the agent doesn't exist, has no approved grants, or `ap` can't write the answer. It says so on standard error |

## Examples

Show an agent's layers and grants:

```sh
ap inspect reviewer
```

Save its grants for a build in CI:

```sh
ap inspect reviewer --grants > reviewer.grants
```

Ask about a host and a port before you add a rule:

```sh
ap inspect reviewer --network=github.com:22
```

## See also

- [`ap build`](build.md) asks you to approve grants.
- [`ap logs`](logs.md) shows a run's network decisions.
- [Grants](../../get-started/concepts.md#grants) in Concepts.
- [`ap inspect` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#ap-inspect)
