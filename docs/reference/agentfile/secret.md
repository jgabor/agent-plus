---
title: SECRET
description: Give the agent a credential that it can use without reading it.
weight: 18
params:
  spec: [grants, ap-secret, secret, network, harnesses]
---

```
SECRET <name> [@<host>...] [visible]
```

`SECRET` gives the agent a credential. By default, the agent can use it,
but never read it.

| Phase | Repeatable |
|---|---|
| run | yes |

## Example

```
SECRET GITHUB_TOKEN
SECRET STRIPE_API_KEY @api.stripe.com
SECRET AWS_SECRET_ACCESS_KEY visible
```

- `GITHUB_TOKEN` works on `github.com` and `api.github.com`, its default
  hosts, and the agent sees only a placeholder.
- `STRIPE_API_KEY` works only on `api.stripe.com`.
- `AWS_SECRET_ACCESS_KEY` is handed to the agent as it is, because a
  proxy can't put an AWS signing key into a request.

## Where the value comes from

At run time, `ap` reads the value from your host's environment variable
`<name>`. When that is unset, it runs the command that
`ap secret set <name> --command` kept for the name:

```
ap secret set GITHUB_TOKEN --command 'pass show github/token'
```

- `ap run` runs the command with `sh -c` on your host, once for each run,
  before any VM starts.
- The command's standard input and standard error stay on your terminal,
  so a password manager can ask you for a password.
- The value is what the command prints, without the newlines at its end,
  as `$(...)` gives it.
- An Agentfile can't name a command. Only `ap secret set`, on your host,
  can.

## Hidden secrets

A secret is hidden unless it says `visible`. In the guest, the variable
`<name>` holds a placeholder: 32 random hexadecimal characters, new on
each run. The proxy puts the real value in place of the placeholder only:

- on TLS connections to the secret's bound hosts
- in the request headers the adapter allows, `Authorization`, `x-api-key`,
  and for Antigravity and OpenCode, `x-goog-api-key`, and never in a query
  string or a body

A connection counts as one to a bound host only when the name behind the
address it connects to, its TLS server name, and each request's `Host` or
`:authority` all name that host. On any other connection, the placeholder
passes through as it is, and the real value is never sent to any other
host.

- A value with a line break replaces the placeholder only in `Basic`
  credentials, where it is encoded, so the proxy never puts a line break
  in a header.
- In an `Authorization: Basic` header, which git sends over HTTPS, the
  proxy decodes the credentials, puts in the value, and encodes them
  again.
- When `GITHUB_TOKEN` or `GH_TOKEN` is bound to `github.com`, `ap` also
  sets up git in the guest to use it, so `git push` over HTTPS works. When
  both are, git uses `GH_TOKEN`, as the GitHub CLI does.

To put a value into a request, the proxy decrypts TLS to the bound hosts.
So the guest trusts a certificate authority made for each run. `ap`
installs it in the guest's system store and in Chromium's policy, and
sets `NODE_EXTRA_CA_CERTS`, `SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE`,
`CURL_CA_BUNDLE`, and `GIT_SSL_CAINFO`, because many tools ignore the
system store.

A hidden secret doesn't stop misuse during a run: the agent can still
call the bound hosts with it. Narrow what it can reach with `NETWORK` URL
rules (see [`NETWORK`](network.md#rules)). Limits on the methods a secret
allows, such as a read-only GitHub token, are planned for after v0.1.0.

## Bound hosts

The `@<host>` list names the hosts a hidden secret works on.

- A bound host matches that exact host, not its subdomains. It matches in
  any case, with or without a final dot.
- An `@<host>` list replaces the adapter's default hosts.
- A bound host is a name that a `NETWORK` host rule takes, with or without
  a final dot. It can't be an IP address, because a TLS server name can't
  hold one.

## visible

`visible` hands the real value to the agent, in the variable `<name>`.
Use it for a credential that a proxy can't put into a request, such as an
AWS request-signing key or an SSH key.

## Defaults

A secret is hidden. These well-known names have default bound hosts, so
`@<host>` is optional for them:

| Name | Default bound hosts |
|---|---|
| `ANTHROPIC_API_KEY` | `api.anthropic.com` |
| `OPENAI_API_KEY`, `CODEX_API_KEY` | `api.openai.com` |
| `GEMINI_API_KEY` | `generativelanguage.googleapis.com` |
| `GITHUB_TOKEN`, `GH_TOKEN` | `github.com`, `api.github.com` |

## Errors

- a name on more than one `SECRET` line, or in both `SECRET` and `SEAL`
- a hidden secret with no `@<host>` and no default hosts
- a bound host with an empty label, such as `@.` or `@a..com`
- a bound host that isn't a name a `NETWORK` host rule takes, such as
  `@10.0.0.1`, `@-a.com`, `@1.2.3`, or a name with a label longer than 63
  characters
- a bound host that `NETWORK` denies
- a bound host that is one of the harness's own hosts. Use
  [`AUTH`](auth.md) for those.
- a `<name>` that the harness reads to sign in, such as
  `ANTHROPIC_API_KEY` with `AGENT claude`, or with `AGENT opencode`, the
  variable of [the provider that `MODEL` names](auth.md#opencodes-providers).
  Use `AUTH` for those too.
- a name that `ap` or the adapter sets, as for an [`ENV`](env.md) key,
  such as `HOME`, `USER`, `CLAUDE_CONFIG_DIR`, or the certificate
  variables above, because the run would replace its value

A name the harness reads only to reach a model through another provider
can be a `SECRET`, as it can be an `ENV` key. Claude Code's
`ANTHROPIC_CUSTOM_HEADERS` can't. With OpenCode, the key of any provider but
the one that `MODEL` names can, bound to that provider's host, as in
`SECRET OPENROUTER_API_KEY @openrouter.ai`.

At run time:

- a missing value fails the run, and the error names the secret
- a command that fails, or prints nothing, fails the run with status 125.
  The error names the secret and how the command ended, and never shows
  what it printed.

## Grant

Every `SECRET` is a [grant](../../get-started/concepts.md#grants): its
name, its bound hosts, and whether it is visible. A build asks again for
a new secret, a new bound host, or a secret that becomes `visible` or
moves from `SECRET` to `SEAL`.
