---
title: AUTH
description: Choose how the harness signs in.
weight: 20
params:
  spec: [grants, run, ap-init, model, secret, auth, persist, network, policy,
    harnesses]
---

```
AUTH login | key | token
```

`AUTH` chooses how the harness signs in. The adapter maps `login` and
`key` to that harness's own sign-in, so those lines still work after you
change `AGENT`. With OpenCode, `key` also needs a [`MODEL`](model.md) line,
which names the provider whose key it is.

| Phase | Repeatable |
|---|---|
| run | no |

## Example

```
AUTH login
```

The first run asks you to sign in through the harness's own flow, and
later runs stay signed in.

## Methods

| Method | How the harness signs in | What the agent can read |
|---|---|---|
| `login` | Through its own login flow, in the agent. The sign-in is kept between runs | The harness's credential file |
| `key` | With the harness's API key, or for OpenCode, its provider's, from your host | Only a placeholder |
| `token` | With a subscription token, from your host. Claude Code only | The token |
| no `AUTH` line | Through its own login flow, on each run. Nothing is kept | The harness's credential file, during the run |

### AUTH login

`AUTH login` signs in to your subscription, such as Claude Max or ChatGPT
Pro, or to your account, through the harness's own flow.

- `ap` never reads, parses, or sends the credentials that the flow makes.
  The one exception is the sign-in page's local callback, which `ap`
  relays into the guest without parsing it.
- The harness's credential file stays in the agent's persisted state (see
  [`PERSIST`](persist.md)).
- With Claude Code, the adapter sets `CLAUDE_CONFIG_DIR`, so
  `.claude.json`, which records that you finished Claude Code's first
  launch, is kept too. It can list MCP servers, so code that ran once can
  add a server that starts on later runs.
- With Antigravity, the adapter keeps its three credential files, under
  `~/.gemini/antigravity-cli` and `~/.config/antigravity`. Only
  `PERSIST home` keeps its settings too.
- With OpenCode, you choose the provider to sign in to inside OpenCode, and
  `ap` never learns which one it is. The credential file is OpenCode's
  database, `~/.local/share/opencode/opencode.db`, which holds the
  conversation history too. So `AUTH login` keeps that history, and only one
  run of the agent can be active at a time (see
  [`PERSIST`](persist.md#with-opencode)).
- `ap init` writes `AUTH login` into the Agentfiles it creates.

### AUTH key

`AUTH key` signs the harness in with its API key.

- On your host, `ap` reads `ANTHROPIC_API_KEY` for Claude Code,
  `CODEX_API_KEY` for Codex, and `GEMINI_API_KEY` for Antigravity, as it
  reads any [secret's](secret.md#where-the-value-comes-from) value. For
  OpenCode, it reads the variable of the provider that `MODEL` names, from
  the table under [OpenCode's providers](#opencodes-providers).
- The agent sees only a placeholder, and the adapter signs the harness in
  with it. The proxy puts the real key in its place on the hosts the
  adapter lists for that key, with the same checks as for a hidden
  secret.
- On the key's hosts, the proxy allows only requests that carry the key's
  placeholder, so code in the agent can't use a key it brought itself
  there. The placeholder goes in a header alone, or after `Bearer` in
  `Authorization`. The proxy refuses it in `Basic` credentials, and refuses
  a chunked request with trailers. With Antigravity, it also refuses a
  request with a credential in its URL, such as `?key=`, a batch request,
  because each part of its body can hold a credential of its own, a request
  with a form body, because the form can hold a key, and an upload with a
  credential in an `X-Goog-Upload-Header-` header or with a multipart body.
  A resumable upload works.
- With Claude Code, the run's `~/.claude.json` approves the placeholder,
  so an interactive run doesn't ask whether to use the key.

### OpenCode's providers

With OpenCode, `AUTH key` needs a `MODEL` line, as here:

```
AGENT opencode
MODEL anthropic/claude-haiku-5-5
AUTH key
```

`ap` knows these providers:

| Provider in `MODEL` | Variable | Bound host | Sign-in hosts |
|---|---|---|---|
| `anthropic` | `ANTHROPIC_API_KEY` | `api.anthropic.com` | none |
| `openai` | `OPENAI_API_KEY` | `api.openai.com` | `auth.openai.com` and `chatgpt.com` |
| `openrouter` | `OPENROUTER_API_KEY` | `openrouter.ai` | none |
| `opencode` | `OPENCODE_API_KEY` | `opencode.ai` | none |
| `opencode-go` | `OPENCODE_API_KEY` | `opencode.ai` | none |

- The proxy puts the key in only on its bound host. The bound host and the
  sign-in hosts are the ones that stay allowed under
  [`NETWORK -`](network.md#harness-hosts), with any `AUTH` line or none.
- For any other provider, write a `SECRET` line for its key, bound to its
  host, and a `NETWORK` rule for that host, in place of `AUTH key`.
- `AUTH key` works for a Gemini model of the `opencode` and `opencode-go`
  providers too. OpenCode sends the key for a model in Google's format only
  in `x-goog-api-key`, where the proxy puts it in.

### AUTH token

`AUTH token` signs Claude Code in with a subscription token you made, such
as one from `claude setup-token`. On your host, `ap` reads
`CLAUDE_CODE_OAUTH_TOKEN` as it reads any secret's value, and passes it to
the agent as it is, so the agent can read it.

## Headless runs

A headless run can't complete a login flow. So a headless run that isn't
signed in, a run that another agent started included, ends with the
harness's error and status. OpenCode with no `MODEL` is the exception,
because it can use [a free model](model.md#defaults) that needs no sign-in.

- To sign in an agent that has a `PROMPT`, run `ap run <agent> -p ""`,
  which opens the interactive interface.
- In CI, use `AUTH key`. With Claude Code, `AUTH token` works too.

## What the agent can do with a credential

With `AUTH login` or `AUTH token`, any code in the agent, plugin code
included, can read the credential, and send it anywhere the agent can
reach:

- under `NETWORK -`, the hosts you allowed and the harness's own, other
  sites those servers also serve (see the limits in
  [`NETWORK`](network.md#limits)), and anywhere an agent it may call can
  reach (see [`POLICY`](policy.md))
- under `NETWORK +`, anywhere

The adapter never turns off a sign-in method that the harness offers.
Whether `AUTH login` and `AUTH token` fit Anthropic's terms is an open
question. Google's [terms for
Antigravity](https://antigravity.google/terms), read on 2026-12-12, permit
running the unmodified harness through its supported interfaces, such as ACP
and its headless mode. They forbid using its sign-in in other software,
changing or bypassing the harness, using it as a raw model proxy, and
sharing a sign-in with other people.

## Defaults

Without `AUTH`, the harness signs in through its own flow on each run,
and nothing is kept after the run.

## Errors

- a second `AUTH` line
- `AUTH token` with any harness but Claude Code, which fails the build
- with OpenCode, `AUTH key` with no `MODEL`, or with a provider that isn't in
  the [table](#opencodes-providers), which fails the build
- with `AUTH key` or `AUTH token`, a missing value at run time, which
  fails the run
- an `ENV` value that reads the host variable `AUTH key` reads (see
  [`ENV`](env.md#errors))

## Grant

`AUTH key` and `AUTH token` are
[grants](../../get-started/concepts.md#grants). A build asks again when
you add one of them, or change one to the other. It also asks again when you
remove `AUTH key`, or change it to `AUTH login`, because the agent can then
send data to the key's hosts with a key of its own. `AUTH login` asks for no
grant.

A build also asks again, and names the variable, when a change of `AGENT` makes
`AUTH key` read another variable, because the agent can then send data to the
first key's hosts with a key of its own. With OpenCode, so does a change of
`MODEL`, and the grant for `AUTH key` names the provider beside the harness.
