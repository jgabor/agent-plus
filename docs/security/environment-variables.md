---
title: Host environment variables
description: Variables from your environment, which an ENV value reads.
weight: 5
params:
  spec: [variables, grants, env, secret, seal, auth, agents-calling-agents]
---

`ENV` sets an environment variable in the VM. Its value can read a
variable from your host's environment, with `$NAME` or `${NAME}`. Reading
a host variable is a grant.

## What asks for it

An `ENV` value that names a host variable:

```
ENV AWS_REGION $AWS_REGION
ENV EDITOR ${EDITOR:-vi}
ENV GREETING "Hello, $USER"
```

Quotes don't stop a variable from expanding, so the third line reads
`USER`. A literal value, such as `ENV LOG_LEVEL debug`, reads nothing from
your host, and isn't a grant. `$` expands only in `ENV` values, and `\$` is
a literal dollar sign.

The [Agentfile reference](../reference/agentfile/_index.md) will have an
entry for `ENV`.

## What it lets through

`ap` reads the variable when a run starts, from the environment of the
`ap` process that starts it, and puts the value in the VM. The value is
never part of the image. If the variable is unset and has no default, the
run fails, and the error names the variable.

Every process in the VM can read every `ENV` value: the harness, plugin
code, and any script the agent runs.

A run that another agent starts reads its variables from the environment
of the `ap` process that started the first run of the chain.

An `ENV` value can't read the host variable that a hidden secret comes
from, because it would hand the agent the value the secret hides. So
these are errors:

- a value that reads the variable of a hidden `SECRET` or `SEAL`
- with `AUTH key`, a value that reads the variable the key comes from,
  such as `ENV LEAK $ANTHROPIC_API_KEY` for Claude Code

## What `ap build` shows

The list names each host variable that an `ENV` value reads. `ap` reads
the values only at run time, so you approve a variable by its name. A
later build asks again for a new host variable.

## Keeping it narrow

- Use a literal value when the agent doesn't need yours.
- Never put a credential in `ENV`, because everything in the VM can read
  it. Use a [secret](secrets.md), which the agent sees as a placeholder.
- Read the `ENV` lines of an Agentfile you didn't write, for the variables
  they read, such as `$AWS_SECRET_ACCESS_KEY`.

## See also

- [Variables in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#variables)
- [`ENV` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#env)
