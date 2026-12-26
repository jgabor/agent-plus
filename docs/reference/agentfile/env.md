---
title: ENV
description: Set an environment variable that the agent can read.
weight: 17
params:
  spec: [text-values, variables, grants, run, os, env, secret, harnesses]
---

```
ENV <key> <value>
```

`ENV` sets an environment variable inside the guest.

| Phase | Repeatable |
|---|---|
| run | yes |

## Example

```
ENV LOG_LEVEL debug
ENV AWS_REGION $AWS_REGION
ENV EDITOR ${EDITOR:-vi}
```

- `LOG_LEVEL` is always `debug`.
- `AWS_REGION` takes the value of `AWS_REGION` on your host, each time the
  agent runs.
- `EDITOR` takes your host's `EDITOR`, or `vi` when that is unset or
  empty.

## Values

- The value follows the [single-line text](format.md#single-line-text)
  rule: one quoted string loses its quotes, and anything else is taken as
  you wrote it.
- A value is literal, or reads [variables](format.md#variables) from your
  host at run time. A value from your host is never baked into the image.
- Every `ENV` value is visible to the agent, and to every process in the
  VM. Never put a credential in `ENV`. Use [`SECRET`](secret.md).

## Defaults

`ENV` has no default. Every run gets `HOME`, `USER`, and `LOGNAME` from
`ap`, whatever the Agentfile says, and `HOME` is `/home/agent`.

## Errors

These keys are errors:

- a key that another `ENV` line sets
- a key that a `SECRET` or a `SEAL` names
- `HOME`, `USER`, or `LOGNAME`, which `ap` sets
- in the [`desktop` tier](os.md), which is the default, `WAYLAND_DISPLAY`,
  `XDG_RUNTIME_DIR`, or `DISPLAY`, which `ap` sets there
- a key the adapter sets, such as `CLAUDE_CONFIG_DIR`, or the certificate
  variables that [`SECRET`](secret.md#hidden-secrets) lists
- a name the harness reads to sign in, such as `ANTHROPIC_API_KEY` with
  `AGENT claude`, because only [`AUTH`](auth.md) signs the harness in.
  Claude Code's `ANTHROPIC_CUSTOM_HEADERS` is one too, because an
  `Authorization` or `x-api-key` header in it signs Claude Code in. For
  OpenCode, the name is the variable of the provider that `MODEL` names, from
  [`AUTH`'s table](auth.md#opencodes-providers).

A name the harness reads only to reach a model through another provider,
such as Claude Code's `ANTHROPIC_FOUNDRY_API_KEY`,
`AWS_BEARER_TOKEN_BEDROCK`, or `CLAUDE_CODE_USE_VERTEX`, isn't a sign-in
name, so `ENV` can set it. With OpenCode, the key of any provider but the one
that `MODEL` names is such a name. A key is a credential, so give it to the
agent with [`SECRET`](secret.md).

These values are errors, because each would hand the agent a value that
`ap` hides from it:

- a value that reads the host variable of a hidden `SECRET`, as
  `ENV TOKEN $GITHUB_TOKEN` does with `SECRET GITHUB_TOKEN`
- a value that reads the host variable of a hidden `SEAL`, as
  `ENV TOKEN $DEPLOY_TOKEN` does with
  `SEAL DEPLOY_TOKEN @deploy.example.com`. On the host that built the
  agent, that variable usually holds the sealed value.
- with `AUTH key`, a value that reads the host variable the key comes
  from, as `ENV LEAK $ANTHROPIC_API_KEY` does with `AGENT claude`

A value may read the host variable of a `visible` secret or seal.

At run time, a variable that is unset and has no default fails the run,
and the error names the variable.

## Grant

A value that reads a host variable is a
[grant](../../get-started/concepts.md#grants), and a build asks again
when a value reads a new one. A literal value asks for none.
