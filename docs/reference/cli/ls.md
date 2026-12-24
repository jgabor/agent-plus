---
title: ap ls
description: List the agents in your store.
weight: 5
params:
  spec: [ap-ls]
---

`ap ls` lists the agents you have built.

## Synopsis

```
ap ls
```

## Output

`ap ls` lists the agents that you built into your local store.

## Exit status

| Status | When |
|---|---|
| 0 | It listed the agents |
| 1 | It couldn't list the agents, or write the list. It says so on standard error |

## Examples

```sh
ap ls
```

To see the runs instead, use [`ap ps`](ps.md).

## See also

- [`ap inspect`](inspect.md) shows one agent's layers and grants.
- [`ap rm`](rm.md) removes an agent.
- [`ap ls` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#ap-ls)
