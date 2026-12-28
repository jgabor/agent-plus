---
title: Secrets and sign-in
description: How the harness signs in, and how an agent uses secrets.
weight: 5
params:
  spec: [variables, grants, run, ap-init, ap-secret, sessions, model, mcp, env,
    secret, seal, auth, persist, agents-calling-agents, harnesses, example]
---

An agent needs credentials for two things. Its harness signs in to its model
provider, which [`AUTH`](../reference/agentfile/_index.md) decides. And the
tools the agent uses, such as `git` or an MCP server, need tokens of their
own, which [`SECRET`](../reference/agentfile/_index.md) and
[`SEAL`](../reference/agentfile/_index.md) give it. A secret is hidden by
default, so the agent can use it without reading it.

## Signing the harness in

```
AUTH login
```

`AUTH` picks one of three ways for the harness to sign in, or none:

| Method | How the harness signs in | What the agent can read |
|---|---|---|
| `login` | Through its own login flow, inside the agent. The sign-in is kept between runs | The harness's credential file |
| `key` | With the harness's API key, which `ap` reads on your host | A placeholder only |
| `token` | With a subscription token, which `ap` reads on your host. Claude Code only | The token |
| no `AUTH` line | Through its own login flow, on each run. Nothing is kept | The harness's credential file, during the run |

The adapter maps `login` to the harness's own sign-in files, and `key` to
its own API key, so those lines keep working when you change
[`AGENT`](../reference/agentfile/_index.md). For OpenCode, `key` maps to the
key of the provider that [`MODEL`](../reference/agentfile/_index.md) names,
so it also needs a `MODEL` of that provider. `token` under any harness but
Claude Code is a build error.

**`AUTH login`** signs in to your subscription, such as Claude Max or
ChatGPT Pro, or to your account, through the harness's own flow. You sign in
once, in an interactive run, and the harness's credential file is kept in
the agent's persisted state, so later runs start signed in. `ap` never reads
or sends that file. [`ap init`](../reference/cli/_index.md) writes
`AUTH login` into the Agentfiles it creates.

In OpenCode, you choose the provider that you sign in to. OpenCode keeps the
sign-in in its database, which holds the conversation history too, so
`AUTH login` keeps both.

**`AUTH key`** signs in with an API key from your host's environment:
`ANTHROPIC_API_KEY` for Claude Code, `CODEX_API_KEY` for Codex, and
`GEMINI_API_KEY` for Antigravity. For OpenCode, the variable is the one of the
provider that `MODEL` names, such as `OPENROUTER_API_KEY` for `openrouter`,
and the [reference](../reference/agentfile/auth.md#opencodes-providers) lists
them. The agent sees only a placeholder, and the proxy puts the real key in
on the key's own hosts, as it does for a hidden secret.

**`AUTH token`** signs Claude Code in with `CLAUDE_CODE_OAUTH_TOKEN` from
your host, such as a token from `claude setup-token`. The agent gets the
token as it is.

### Headless runs and CI

A headless run can't finish a login flow, so one that isn't signed in ends
with the harness's error. Sign in an agent that has a
[`PROMPT`](../reference/agentfile/_index.md) with an interactive run that
clears it:

```sh
ap run reviewer -p ""
```

OpenCode with no `MODEL` is the exception. When no provider is signed in, it
uses a free model of its own provider, at `opencode.ai`, which needs no
sign-in. Under `NETWORK -`, that host needs a rule.

In CI, use `AUTH key`. With Claude Code, `AUTH token` works too.

### What the agent can do with a sign-in

With `AUTH login` or `AUTH token`, any code in the agent, plugin code
included, can read the credential, and send it anywhere the agent can reach.
Under [`NETWORK`](../reference/agentfile/_index.md) `-`, that is the hosts
you allowed, the harness's own hosts, other sites those servers serve, and
anywhere an agent it may call can reach. Under `NETWORK +`, it is anywhere.
`AUTH key` keeps the key out of the agent.

Runs of one agent at the same time share its sign-in, and two runs can race
to refresh it. OpenAI says not to share one Codex sign-in across jobs that
run at once, and a lost race can sign Codex out. For Codex runs in parallel,
use `AUTH key`. Do the same for OpenCode, because with `AUTH login`, only one
run of an OpenCode agent can be active at a time.

## The sign-in page

When the harness wants to open its sign-in page, it asks the guest's
`xdg-open`, which `ap` provides. In an interactive
[`ap run`](../reference/cli/_index.md), `ap` then asks you on the bottom
line of your terminal, and shows the URL. No is the default, and the first
key you type answers. On yes, the page opens in your host's browser.

- Only a URL that starts with `https://` and a host can be opened. Any other
  URL is refused without asking.
- Sign-in pages often send your browser back to a callback on `localhost`.
  When the URL names one, `ap` listens on that port of your host's
  `127.0.0.1`, and passes one connection into the guest, or gives up after
  five minutes. So the page sends you back to the harness inside the VM.
- `ap` passes that connection on without reading it, so the guest sees what
  your browser sends, which can include cookies your browser holds for other
  apps on `localhost`.
- A headless run, or an `ap run` without a terminal, opens nothing.

This works the same for an MCP server's OAuth page. It needs no grant,
because it happens only for a page you confirmed, and only once.

## Credentials for tools: `SECRET`

```
SECRET GITHUB_TOKEN
SECRET STRIPE_API_KEY @api.stripe.com
SECRET AWS_SECRET_ACCESS_KEY visible
```

### Where the value comes from

When a run starts, `ap` reads the value from your host's environment
variable of the same name. When that is unset, it runs the command that
[`ap secret`](../reference/cli/_index.md) `set` keeps for that name:

```sh
ap secret set GITHUB_TOKEN --command 'pass show github/token'
```

- `ap` keeps the command, never the value, in `~/.config/ap/secrets`, a file
  only you can read. The command is kept as you typed it, so it must not
  hold the secret itself.
- A run runs the command with `sh -c` on your host, once, before the VM
  starts. Its input and its errors stay on your terminal, so a password
  manager can ask you for a passphrase. The value is what it prints, without
  the trailing newlines.
- A command that fails, or prints nothing, fails the run with status 125.
  The error names the secret, and never shows what the command printed.
- `ap secret ls` lists the names that have a command, `ap secret show`
  prints a name's command, and `ap secret rm` removes it.
- Only you can set a command, on your host. An Agentfile can't name one.

With no value from either, the run fails, and the error names the secret.
v0.1.0 has no secret store of its own. One is planned, the macOS Keychain
and one on Linux.

### Hidden secrets

By default, a secret is hidden. Inside the guest, its environment variable
holds a placeholder, 32 random hexadecimal characters, new on each run. The
agent and its tools use the placeholder as if it were the token:

```sh
curl -H "Authorization: Bearer $STRIPE_API_KEY" https://api.stripe.com/v1/charges
```

The proxy puts the real value in place of the placeholder only:

- on TLS connections to the secret's bound hosts, and
- in the `Authorization` and `x-api-key` headers, and for Antigravity and
  OpenCode, `x-goog-api-key`, never in a URL's query or a request's body.

Anywhere else, the placeholder passes through as it is, so the real value
never reaches another host. In an `Authorization: Basic` header, which `git`
sends over HTTPS, the proxy decodes the credentials, puts the value in, and
encodes them again. When `GITHUB_TOKEN` or `GH_TOKEN` is bound to
`github.com`, `ap` also sets up `git` in the guest to use it, so `git push`
over HTTPS works.

To put the value in, the proxy decrypts TLS to the bound hosts. The guest
trusts a certificate authority made for each run, and `ap` points common
tools at it, such as Node.js, Python's `requests`, `curl`, and `git`.

### Bound hosts

`@<host>` binds a secret to that exact host, and not its subdomains. A few
well-known names have bound hosts already, so they need no `@<host>`:

| Name | Bound hosts |
|---|---|
| `ANTHROPIC_API_KEY` | `api.anthropic.com` |
| `OPENAI_API_KEY`, `CODEX_API_KEY` | `api.openai.com` |
| `GEMINI_API_KEY` | `generativelanguage.googleapis.com` |
| `GITHUB_TOKEN`, `GH_TOKEN` | `github.com`, `api.github.com` |

An `@<host>` list replaces those. A hidden secret with no bound host is an
error, and so is a bound host that `NETWORK` denies. A secret can't bind one
of the harness's own hosts, or use a name the harness reads to sign in,
because only `AUTH` signs the harness in.

### Visible secrets

`visible` hands the agent the real value. Use it for credentials that the
proxy can't put in a header, such as AWS request signing keys and SSH keys.

### Secrets in MCP servers

An MCP server's configuration can name a secret with `${VAR}`, which
resolves to the placeholder in the guest's environment. A server whose
`.mcp.json` sends this header

```json
{"Authorization": "Bearer ${GITHUB_PERSONAL_ACCESS_TOKEN}"}
```

works with these lines, because the proxy puts the real token in on
connections to `api.githubcopilot.com`:

```
SECRET GITHUB_PERSONAL_ACCESS_TOKEN @api.githubcopilot.com
NETWORK +api.githubcopilot.com
MCP https://github.com/anthropics/claude-plugins-official/tree/main/external_plugins/github
```

[`MCP`](../reference/agentfile/_index.md) in the reference says which forms
each harness reads.

### What a hidden secret doesn't stop

A hidden secret keeps the value out of the agent, not the use of it. During
a run, the agent can still call the bound hosts with it, and do anything the
token allows there. Narrow what it can reach with `NETWORK` URL rules, as
[The network](network.md) explains.

## Handing over an agent with `SEAL`

`SEAL` puts a credential into the image, encrypted, so that you can hand a
working agent to someone:

```
SEAL DEPLOY_TOKEN @deploy.example.com
```

- [`ap build`](../reference/cli/_index.md) reads the value as a run reads a
  secret's, and encrypts it with [age](https://age-encryption.org). It
  encrypts to the SSH public keys in `~/.config/ap/recipients`, one on each
  line. Without that file, it asks for a passphrase.
- The ciphertext gets a layer of its own. A rebuild reuses it while the
  value and the recipients stay the same.
- A run decrypts it on the host, with the matching private key in `~/.ssh`,
  or by asking for the passphrase. A run that can't decrypt it fails.
- Inside the guest, a sealed secret works as a `SECRET` with the same
  arguments, hidden or `visible`.
- `ap build --exe` includes sealed layers, so an exported agent keeps its
  sealed secrets.

A name can be a `SECRET` or a `SEAL`, not both.

## Keep credentials out of `ENV`

[`ENV`](../reference/agentfile/_index.md) sets environment variables that
every process in the VM can read, so it is never the place for a credential.
A value can name a host variable, which `ap` reads when the run starts:

```
ENV AWS_REGION $AWS_REGION
ENV EDITOR ${EDITOR:-vi}
```

- Reading a host variable is a grant.
- An unset variable without a default fails the run, and the error names the
  variable.
- A value can't read the host variable of a hidden `SECRET` or `SEAL`, or
  the variable `AUTH key` reads, because that would hand the agent the value
  they hide.
- `ENV` can't set a name the harness reads to sign in, or one that `ap` or
  the adapter sets, such as `HOME`.

A run that another agent starts, or a session, reads host variables and
secrets from the environment of the `ap` process that started its chain or
its session.

## Approving secrets

Every `SECRET` and `SEAL` is a grant, and so are `AUTH key` and
`AUTH token`. A build asks again when the Agentfile adds a secret or a bound
host, makes a secret `visible`, moves one from `SECRET` to `SEAL`, adds or
switches `AUTH key` and `AUTH token`, or removes `AUTH key`. With OpenCode, it
also asks when `AUTH key` reads another variable.
[Security](../security/_index.md) explains each grant.

## Related

- [`SECRET`](../reference/agentfile/_index.md),
  [`SEAL`](../reference/agentfile/_index.md), and
  [`AUTH`](../reference/agentfile/_index.md) in the Agentfile reference
- [`ap secret`](../reference/cli/_index.md) in the command reference
- [The store](store.md), for where a sign-in is kept
