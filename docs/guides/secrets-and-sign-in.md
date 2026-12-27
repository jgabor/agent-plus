---
title: Give an agent secrets, and sign its harness in
description: Sign the harness in, and give the agent credentials it can't read.
weight: 4
params:
  spec: [grants, run, ap-inspect, ap-reset, ap-secret, model, mcp, env, secret,
    seal, auth, persist, network, harnesses]
---

An agent needs two kinds of credential: one that signs its harness in to
its model, and the ones its work needs, such as a token for GitHub. This
guide sets up both, and keeps each value out of the Agentfile and the
image.

You need an agent to work with, such as the `coder` agent from
[Run Claude Code, Codex, Antigravity, or OpenCode on a
repository](run-on-a-repository.md).

## Choose how the harness signs in

An Agentfile's `AUTH` line picks one of these:

- `AUTH login` uses the harness's own login flow, in the agent, and keeps
  the sign-in for later runs. The agent can read the credential it makes.
- `AUTH key` uses the harness's API key, which `ap` reads on your host. The
  agent sees only a stand-in for the key.
- `AUTH token` uses a subscription token, which `ap` reads on your host,
  and the agent can read. It works with Claude Code alone.
- With no `AUTH` line, the harness uses its own login flow on every run,
  and keeps nothing.

`ap init` writes `AUTH login`. `login` and `key` work with Claude Code,
Codex, Antigravity, and OpenCode, because the adapter maps each to that
harness's own files and variables. With OpenCode, `key` also needs a `MODEL`
line, because the key is the one of the provider that `MODEL` names.

## Sign in once, with AUTH login

```
AGENT claude
OS standard
AUTH login
PERSIST sessions
NETWORK -
POLICY -
```

Build the agent, and run it with no prompt, so that it is interactive:

```sh
ap build ~/agents/coder
ap run coder
```

Sign in through the harness's own flow, such as `/login` in Claude Code. In
OpenCode, you choose the provider that you sign in to. When the harness asks
to open its sign-in page, `ap` asks you first, on the bottom line of your
terminal, and no is the default. Say yes, and the page opens in your browser.
When you finish there, the page sends you back to the harness in the VM
through a local callback, which `ap` relays once.

The sign-in is kept in the agent's persisted state, so the next run starts
signed in. `ap reset coder` deletes that state, the sign-in with it. It
refuses while the agent has
[pending changes](review-and-apply.md#keep-in-mind), unless you add
`--force`. OpenCode keeps its sign-in and its conversation history in one
database, so for it, `AUTH login` keeps the history too.

A headless run can't complete a login flow. For an agent whose Agentfile
has a `PROMPT`, sign in with an empty prompt, which opens the harness with
nothing submitted:

```sh
ap run reviewer -p ""
```

With `AUTH login`, any code in the agent, a plugin's code too, can read the
credential, and send it anywhere the agent can reach. Under `NETWORK -`,
that is the hosts you allowed and the harness's own, within the limits that
[Write network rules](network-rules.md#know-what-rules-cant-do) lists.

## Use an API key, with AUTH key

```
AGENT codex
OS standard
AUTH key
PERSIST sessions
NETWORK -
POLICY -
```

`AUTH key` reads the harness's API key on your host: `ANTHROPIC_API_KEY`
for Claude Code, `CODEX_API_KEY` for Codex, and `GEMINI_API_KEY` for
Antigravity. For OpenCode, it reads the key of the provider that `MODEL`
names, such as `ANTHROPIC_API_KEY` with these lines:

```
AGENT opencode
MODEL anthropic/claude-haiku-5-5
AUTH key
```

The [`AUTH`](../reference/agentfile/auth.md#opencodes-providers) entry lists
the providers that `AUTH key` knows. Without a `MODEL`, or with any other
provider, the build fails.

The agent sees only a placeholder. The proxy puts in the real key on the
hosts the adapter lists for it, so the agent can use the key, but never read
it.

Use it where no one can sign in, such as in CI, and for several Codex or
OpenCode runs at once. Codex runs that share an `AUTH login` sign-in can sign
each other out, and with `AUTH login`, only one run of an OpenCode agent can
be active at a time.

`AUTH token` is like it, for a subscription token you made, such as with
`claude setup-token`. `ap` reads `CLAUDE_CODE_OAUTH_TOKEN`, and passes it to
the agent as it is, so the agent can read it.

## Keep values out of your shell

`ap` reads a secret, and the key of `AUTH key` or `AUTH token`, from the
environment variable of its name. When that is unset, it runs a command
that you keep for the name, such as one that asks your password manager:

```sh
ap secret set CODEX_API_KEY --command 'pass show openai/codex'
ap secret ls
ap secret show CODEX_API_KEY
ap secret rm CODEX_API_KEY
```

- `ap run` runs the command with `sh -c`, once per run, before the VM
  starts. Its input and error output stay on your terminal, so a password
  manager can prompt.
- The value is what the command prints, without the trailing newlines. A
  command that fails, or prints nothing, fails the run with status 125, and
  the error names the secret.
- `ap secret set` keeps the command, never a value, in
  `~/.config/ap/secrets`, which only you can read. The command is kept in
  the clear, so it mustn't hold the secret.
- An Agentfile can't name a command. Only `ap secret set` can.

v0.1.0 has no secret store of its own, so a command or an environment
variable is where a value comes from.

## Give the agent a token it can't read

A `SECRET` gives the agent a credential that it can use, but never read:

```
AGENT claude
AUTH login
SECRET GITHUB_TOKEN
NETWORK -
NETWORK +github.com
POLICY -
```

- In the guest, `GITHUB_TOKEN` holds a placeholder of 32 random hex
  characters, new on each run.
- The proxy swaps in the real value only on TLS connections to the
  secret's bound hosts, and only in the `Authorization` and `x-api-key`
  headers, and for Antigravity and OpenCode, `x-goog-api-key`, never in a
  query string or a body. On every other connection, the placeholder passes
  through as it is.
- `GITHUB_TOKEN` is bound to `github.com` and `api.github.com` by default,
  and `ap` sets up git in the guest to use it, so `git push` works over
  HTTPS.
- `NETWORK` has to allow each bound host, or the build fails.
  `+github.com` covers `api.github.com`, its subdomain.

Other names need their hosts, given with `@`. A bound host matches that
exact host, not its subdomains:

```
SECRET STRIPE_API_KEY @api.stripe.com
NETWORK +api.stripe.com
```

A hidden secret doesn't stop misuse during a run. The agent can still call
the secret's hosts with it, so narrow what it reaches there with `NETWORK`
URL rules, as [Write network rules](network-rules.md) shows.

## Pass a secret to an MCP server

`${VAR}` in an MCP server's configuration resolves in the guest, where a
secret's variable holds its placeholder. The GitHub MCP server sends
`Bearer ${GITHUB_PERSONAL_ACCESS_TOKEN}`, so this works:

```
MCP https://github.com/anthropics/claude-plugins-official/tree/main/external_plugins/github
SECRET GITHUB_PERSONAL_ACCESS_TOKEN @api.githubcopilot.com
NETWORK +api.githubcopilot.com
```

The server sends the placeholder, and the proxy puts the real token in on
connections to `api.githubcopilot.com`.

## Hand over a value the proxy can't use

Some credentials can't be put into a header, such as AWS's keys for
signing requests, and SSH keys. `visible` hands the real value to the
agent:

```
SECRET AWS_SECRET_ACCESS_KEY visible
ENV AWS_REGION $AWS_REGION
```

Anything in the agent can then read the value, and send it wherever
`NETWORK` allows.

## Pass settings that aren't secret

`ENV` sets a variable in the guest, either to a literal value or from your
host's environment when the run starts:

```
ENV LOG_LEVEL debug
ENV AWS_REGION $AWS_REGION
ENV EDITOR ${EDITOR:-vi}
```

- Reading a variable from your host is a grant. An unset one with no
  default fails the run, and the error names it.
- Every process in the VM can read an `ENV` value, so never put a
  credential in one. An `ENV` value that reads the variable of a hidden
  `SECRET` is an error.

## Hand a working agent to someone

`SEAL` encrypts a value into the image, for an agent you give to someone
else. At run time it works as a `SECRET` with the same arguments does, so
`NETWORK` has to allow its bound host:

```
SEAL DEPLOY_TOKEN @deploy.example.com
NETWORK +deploy.example.com
```

`ap build` reads the value as a run reads a secret's, and encrypts it with
age to the SSH public keys in `~/.config/ap/recipients`. List there the key
of each person who will run the agent, one per line. Without that file, it
asks for a passphrase. A run decrypts it with the matching private key
in `~/.ssh`, or by asking for the passphrase. `ap build --exe` makes an
executable of the agent to hand over, and keeps the sealed value in it.

## Approve them

Each `SECRET`, `SEAL`, `AUTH key`, and `AUTH token` is a grant, and so is
each variable that `ENV` reads from your host. The first build lists them,
and asks you to approve them. A later build asks again when one widens:
a new secret or bound host, a secret that becomes `visible` or moves from
`SECRET` to `SEAL`, an `AUTH key` or `AUTH token` that is added or changed to
the other, an `AUTH key` that is removed, or with OpenCode, an `AUTH key` that
reads another variable. To see what you approved:

```sh
ap inspect coder
```

On a machine with no terminal, such as in CI, a build or run that needs
approval fails. `--approve=<file>` approves exactly the grants in the file,
in the form that `ap inspect --grants` prints, and fails if the Agentfile
asks for more. Write the file on your machine, where you approved the
agent, and use it in CI:

```sh
ap inspect --grants coder > coder.grants
ap build --approve=coder.grants ~/agents/coder
```

Keep that file where the code under test can't change it.

## Next steps

- The [Security](../security/_index.md) section covers each grant, secrets
  among them, and the [Manuals](../manuals/_index.md) cover secrets and
  `AUTH` in depth.
- The [Agentfile reference](../reference/agentfile/_index.md) has the
  `AUTH`, `SECRET`, `SEAL`, and `ENV` entries, and the
  [`ap` commands](../reference/cli/_index.md) have `ap secret`.
- SPEC.md's
  [`SECRET`](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#secret)
  section says when the proxy swaps a value in.
