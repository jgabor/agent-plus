---
title: Secrets
description: Credentials an agent can use, and by default can't read.
weight: 6
params:
  spec: [grants, ap-build, ap-secret, ap-push, env, secret, seal, auth,
    network, harnesses]
---

A secret is a credential that the agent can use, and by default can't
read. Every `SECRET` and `SEAL` is a grant, and so are `AUTH key` and
`AUTH token`, which sign the harness in with a credential from your host.

## What asks for it

| Instruction | What it does |
|---|---|
| `SECRET <name> [@<host>...] [visible]` | Reads a credential from your host at every run |
| `SEAL <name> [@<host>...] [visible]` | Encrypts a credential into the image at build time, for handing a working agent to someone |
| `AUTH key` | Signs the harness in with its API key, or for OpenCode, its provider's, from your host |
| `AUTH token` | Signs Claude Code in with a subscription token from your host |

```
SECRET GITHUB_TOKEN
SECRET STRIPE_API_KEY @api.stripe.com
SEAL DEPLOY_TOKEN @deploy.example.com
```

`AUTH login` isn't a grant. The harness signs in through its own flow,
inside the VM, and `ap` never reads the credentials that the flow makes.
Any code in the VM can read them, as [the boundary](boundary.md#where-it-stops)
says.

The [Agentfile reference](../reference/agentfile/_index.md) will have an
entry for each instruction.

At run time, `ap` reads a secret's value from your host's environment
variable of the same name. If that is unset, it runs the command that
`ap secret set <name> --command` kept, such as `pass show github/token`,
once per run, before any VM starts. An Agentfile can't name a command.
Only you can, on your host.

## What it lets through

### A hidden secret

A secret is hidden unless it says `visible`. In the VM, its environment
variable holds a placeholder, 32 random hexadecimal characters that are
new on each run. `ap`'s egress proxy puts the real value in place of the
placeholder only:

- on TLS connections to the secret's bound hosts
- in the `Authorization` and `x-api-key` request headers, and for
  Antigravity and OpenCode, `x-goog-api-key`, never in a query string or a
  body

A connection counts as one to a bound host only when the name behind the
address it connects to, its TLS server name, and the `Host` of each
request all name that host. On any other connection, the placeholder
passes through as it is, so the real value never goes to another host.

A bound host comes from the secret's `@<host>` list, and matches that
exact host, not its subdomains. A few names have bound hosts by default:

| Name | Default bound hosts |
|---|---|
| `ANTHROPIC_API_KEY` | `api.anthropic.com` |
| `OPENAI_API_KEY`, `CODEX_API_KEY` | `api.openai.com` |
| `GEMINI_API_KEY` | `generativelanguage.googleapis.com` |
| `GITHUB_TOKEN`, `GH_TOKEN` | `github.com`, `api.github.com` |

An `@<host>` list replaces these defaults. With `GITHUB_TOKEN` or
`GH_TOKEN` bound to `github.com`, `ap` sets git up in the VM to use it, so
`git push` works over HTTPS.

The agent can't read a hidden secret, but it can use it. During a run, any
code in the VM can call the secret's bound hosts with it.

### A visible secret

`visible` hands the real value to the agent, for a credential that a proxy
can't put into a request, such as an AWS request-signing key or an SSH
key. Every process in the VM can read it.

### A sealed secret

`ap build` reads a `SEAL`'s value from the same places that a run reads a
`SECRET`'s, and encrypts it with [age](https://age-encryption.org) into a
layer of the image. The recipients are the SSH public keys in
`~/.config/ap/recipients`. Without that file, `ap build` asks for a
passphrase. A run decrypts the value on your host, with the matching
private key in `~/.ssh` or the passphrase, and then uses it as it would a
`SECRET` with the same arguments.

An executable that `ap build --exe` exports includes the sealed layer, so
the person you hand it to gets the secret, encrypted. A run can decrypt it
only with a recipient's private key or the passphrase. Once `ap push`
exists, it will leave sealed layers out, so a sealed secret can't reach a
registry.

### `AUTH key` and `AUTH token`

With `AUTH key`, `ap` reads the harness's API key, `ANTHROPIC_API_KEY` for
Claude Code, `CODEX_API_KEY` for Codex, or `GEMINI_API_KEY` for Antigravity,
as it reads a secret. For OpenCode, it reads the key of
[the provider that `MODEL` names](../reference/agentfile/auth.md#opencodes-providers).
The agent sees only a placeholder, and the proxy puts the key in on the hosts
the adapter lists for it. On those hosts, the proxy allows only requests that
carry the key's placeholder.

With `AUTH token`, `ap` reads `CLAUDE_CODE_OAUTH_TOKEN` and passes it
through as it is. The agent can read the token, and any code in the VM can
send it anywhere the agent can reach.

## What `ap build` shows

The list names each secret: whether it is a `SECRET` or a `SEAL`, its
bound hosts, and whether it is `visible`. It names `AUTH key` or
`AUTH token` too, and with OpenCode, the provider whose key `AUTH key` reads.

A later build asks again for:

- a new secret, or a new bound host for one
- a secret that becomes `visible`, or moves from `SECRET` to `SEAL`
- adding `AUTH key` or `AUTH token`, or changing one to the other
- removing `AUTH key`, or changing it to `AUTH login`, because the agent can
  then send data to the key's hosts with a key of its own
- with `AUTH key`, a change of `MODEL`, or of `AGENT` to or from OpenCode,
  that makes it read another variable

These are build errors, which no approval gets past:

- a hidden secret with no bound host, from its `@<host>` list or a default
- a bound host that `NETWORK` denies, or one of the harness's own hosts
- a `SECRET` or `SEAL` with a name that the harness reads to sign in,
  which only `AUTH` may set
- an `ENV` value that reads a hidden secret's host variable

## Keeping it narrow

- Keep secrets hidden, and use `visible` only for a credential that no
  proxy can put into a request.
- Bind each secret to the exact hosts that need it, such as
  `@api.stripe.com`.
- A hidden secret doesn't stop misuse during a run. Narrow what the agent
  can reach on its bound hosts with `NETWORK` URL rules, as in
  [Network policy](network.md#keeping-it-narrow).
- Prefer `AUTH key` to `AUTH token`, so the agent sees only a placeholder.
  In CI, use `AUTH key`.
- Use `SEAL` only to hand a working agent to someone. Otherwise, a
  `SECRET` keeps the value out of the image.
- Keep a value out of your shell's environment with
  `ap secret set <name> --command`. It keeps the command, never the value.

## See also

- [`SECRET` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#secret)
- [`SEAL` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#seal)
- [`AUTH` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#auth)
- [`ap secret` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#ap-secret)
