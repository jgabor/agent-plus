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

`ap ls` prints one line for each agent in your local store, in the order of
their names. A line has the agent's name, a space, and the directory that it
was built from:

```
helper /home/you/agents/helper
reviewer "/home/you/my agents/review"
```

In a directory, a backslash shows as `\\`, and `ap ls` escapes what an approval
prompt escapes in a path, such as a control character. If the directory holds a
space or a double quote, the result is then in quotes, as an argument in an
Agentfile is, with each `"` and `\` in it after another `\`.

It skips an agent whose record it can't read, and warns on standard error.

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
