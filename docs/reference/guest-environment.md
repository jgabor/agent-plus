---
title: The guest environment
description: What an agent finds in its microVM, including the ap MCP server.
weight: 3
params:
  spec: [paths, run, sessions, questions, os, model, env, secret, seal, auth,
    guest-environment, agents-calling-agents, harnesses]
---

The guest is the Linux microVM that an agent runs in. Every run gets a new
one, started from the agent's image. This page lists what the harness, and
every program it starts, finds there.
[The host and the guest](../get-started/concepts.md#the-host-and-the-guest)
introduces the guest.

## The user

The harness runs as `agent`, a user without root. Its home is
`/home/agent`, and everything that the image puts there belongs to `agent`.

## Paths

| Path | What it holds |
|---|---|
| `/home/agent` | The agent's home, and the working directory when nothing else sets one |
| `~/git/<repo>` | A repository that `REPO` cloned |
| `~/<path>` | Files and directories that `ADD` copied, and files and directories that `SHARE` shares |
| `~/.claude`, `~/.codex`, `~/.gemini`, `~/.config/opencode`, `/etc/opencode`, `~/.agents/skills` | The harness's configuration, which the adapter wrote from the Agentfile |
| `~/.claude.json` | Claude Code's first-launch state, which the adapter wrote |
| `/etc/ssl/certs/ca-certificates.crt` | Debian's CA certificates, in every tier |
| `/etc/machine-id` | In the `desktop` tier, a machine id of the run's own, so a program can start a D-Bus session bus |

In an Agentfile, a guest path that starts with `~/`, or is relative, is
under `/home/agent`. When `ADD` or `SHARE` names no destination, the
mirror rule picks one from the host path:

| Host path | Guest path |
|---|---|
| `./data` | `~/data` |
| `.` | `~/<name of the Agentfile's directory>` |
| `~/notes` | `~/notes` |
| `/var/log/output.log` | `/var/log/output.log` |
| `../shared` | none, so the line needs a destination |

A destination can't be one of these paths, or be inside one, or hold one:

- the system directories `/bin`, `/boot`, `/dev`, `/etc`, `/lib*`,
  `/proc`, `/run`, `/sbin`, `/sys`, and `/usr`
- the harness's configuration directories, such as `~/.claude`, `~/.codex`,
  `~/.gemini`, and `~/.config/opencode`, and OpenCode's data directory,
  `~/.local/share/opencode`. Use `PLUGIN`, `SKILL`, `MCP`, `AUTH`, and
  `PERSIST` for them instead
- `~/.config/antigravity`, Antigravity's sign-in scope
- `~/.local/share/ap`, the data that `MCP` and `PLUGIN` servers keep
- `~/.claude.json`, Claude Code's first-launch state

The [Agentfile reference](agentfile/_index.md) has the rules for paths in
full.

## The working directory

The harness starts in the first of these that applies:

1. the directory that `ap run --share` shares, or a session's `cwd`
2. the Agentfile's `WORKDIR`
3. the Agentfile's only directory `SHARE` or `REPO`
4. `/home/agent`

Harnesses read a project's instructions and settings from their working
directory. The page for `ap run`, in [`ap` commands](cli/_index.md), says
how each adapter marks it as trusted.

## The operating system

The userland is Debian 13 ("trixie"). The kernel and the init are Agent+'s
own, and there is no systemd. The OS image is read-only, comes with each
`ap` release, and the agent's lockfile pins it. Security fixes reach an
agent when `ap update` moves it to an image that has them.

`OS` picks one of three tiers, and the default is `desktop`:

| Tier | Holds |
|---|---|
| `minimal` | The harness, a shell, git, coreutils, and Debian's CA certificates |
| `standard` | `minimal`, plus the toolchains below |
| `desktop` | `standard`, plus a Wayland compositor, Chromium, and the computer-use tools |

The `standard` toolchains are git, bash, coreutils, curl, ripgrep, a C
toolchain (gcc, make, and pkg-config), Rust through rustup, Go, Python
through uv, and Node.js through Vite+ (`vp`).

- Each toolchain's directory comes first on the `PATH`.
- Each version manager comes with a default version. A project that asks
  for another, as with `rust-toolchain.toml` or `.python-version`, gets it
  downloaded while it runs, where `NETWORK` allows. The lockfile doesn't
  record that download.

In the `desktop` tier:

- The desktop starts the first time a program opens the display, the
  agent makes a computer-use call, or a window opens with `--gui`. Until
  then, it takes disk space, and no memory.
- It is one screen of 1280 by 800 pixels. X11 apps run through XWayland,
  at display `:0`. An X11 app finds no display until the desktop has
  started.
- Chromium that the `launch` tool starts listens for DevTools on
  `127.0.0.1:9222`, where MCP browser tools in the guest can use it.

The [Agentfile reference](agentfile/_index.md) entry for `OS` has the
desktop and its computer-use tools in full.

## Memory and files

The VM has 512 MiB of memory. The files that the agent writes outside its
shares and its persisted state, `/tmp` included, are kept in that memory,
up to 256 MiB in all. A write past that fails with
`No space left on device`. In the `desktop` tier, the memory grows when
the desktop starts.

What a run writes outside its shares and its persisted state is thrown
away when the run ends. Persisted state, pending changes in shares, and the
run's log outlast it.

## Environment variables

The harness finds these in its environment:

| Variable | What it holds |
|---|---|
| `HOME` | `/home/agent` |
| `USER`, `LOGNAME` | Set by `ap` for every run, as `HOME` is |
| `PATH` | Starts with the directories of `ap`'s own `xdg-open`, and in `standard` and `desktop`, of each toolchain |
| `BROWSER` | `xdg-open`, through which the harness asks `ap` to open an `https://` URL on your host. `ap` asks you first, on `ap run`'s terminal, or in a session, through its client. A headless run opens nothing |
| `WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR` | In the `desktop` tier, the display's socket |
| `DISPLAY` | In the `desktop` tier, XWayland's display, `:0` |
| `NODE_EXTRA_CA_CERTS`, `SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE`, `CURL_CA_BUNDLE`, `GIT_SSL_CAINFO` | The certificate authority that `ap` makes for each run. `ap` also puts it in the system store and Chromium's policy. These variables are for the many tools that ignore the system store |
| each `ENV` key | Its value, which every process in the VM can read |
| each `SECRET` and `SEAL` name | A placeholder, unless the line ends in `visible`, which hands the agent the real value |

A placeholder is 32 random hexadecimal characters, new on each run. When
the agent sends it in an `Authorization` or `x-api-key` header, or for
Antigravity and OpenCode, an `x-goog-api-key` header, over TLS, to one of
the secret's [bound hosts](glossary.md#bound-host), the
[egress proxy](glossary.md#egress-proxy) swaps in the real value.
Anywhere else, the placeholder stays as it is. With `AUTH key`, the
harness's API key, or for OpenCode, its provider's, is a placeholder in the
same way. With `AUTH token`, the agent reads the real token.

The adapter sets more variables for its harness, such as Claude Code's
`CLAUDE_CODE_SANDBOXED`, and its `CLAUDE_CONFIG_DIR` with `AUTH login`. In a
headless run or a session with no server from `MCP` and none of `ap`'s own, it
also sets `CLAUDE_CODE_MCP_STARTUP_WAIT_MS` (see [`MCP`](agentfile/mcp.md)),
unless an `ENV` line does. For OpenCode, it sets `OPENCODE_DISABLE_AUTOUPDATE`,
and `OPENCODE_DISABLE_FREE_MODELS` with a `MODEL` of any provider but
`opencode` and `opencode-go`. In a headless run or a session, it also sets
`OPENCODE_PTY_BIN`, so OpenCode starts each shell command itself.
An `ENV`, `SECRET`, or `SEAL` line can't set any other variable that `ap` or
the adapter sets. The
[Agentfile reference](agentfile/_index.md) entries for `ENV`, `SECRET`,
`SEAL`, and `AUTH` have the rules in full.

## The ap MCP server

Every guest has an MCP server of `ap`'s own, named `ap`. Through it, the
agent lists, starts, and messages the other agents that its `POLICY`
allows. In the `desktop` tier, the same server gives every harness the
computer-use tools.

- It serves MCP's streamable HTTP transport at
  `http://127.0.0.1:999/mcp`.
- It refuses a request that carries an `Origin` header, as a web page's
  request does, so a page in the guest's browser can't use it.
- `ap` routes its calls to other agents through its control API.

### Tools

| Tool | Arguments | What it does |
|---|---|---|
| `list_agents` | none | Returns the names of the agents it may call, as a JSON array, sorted |
| `start_agent` | `agent` and `prompt` | Starts a run of the agent with the prompt as its first turn, and returns when that turn ends |
| `message_agent` | `run` and `prompt` | Sends the prompt to a run that this agent started, and returns when that turn ends |
| `wait_agent` | `run` | Returns when the turn of a run that this agent started ends |
| `stop_agent` | `run` | Stops a run that this agent started, as `ap stop` does |

`start_agent`, `message_agent`, and `wait_agent` return a JSON object:

```json
{"run": "p7m2x4ka", "stop": "end_turn", "text": "The tests pass."}
```

- `run` is the name of the run that was called.
- `stop` is ACP's stop reason for the turn, or `null` while the turn goes
  on.
- `text` is what the called agent wrote in the turn so far.

When `POLICY` allows no agent, as with `POLICY -`, the server offers none
of these tools, so the model's context holds no tool that can only fail.

### Which agents it can call

A chain starts with a run that you started. It holds each run that this
run calls through the server, and each run that those call.

- `list_agents` lists the agents in your store that `POLICY` allows,
  except the caller and every agent in the chain above it.
- `start_agent` with any other name is an error, which doesn't say whether
  that agent exists.
- An agent can't call itself, or an agent already in its chain, so a chain
  can't loop.
- A called run is at most 3 calls below the first run of its chain, and a
  chain holds at most 8 called runs open at once. A call past either limit
  is an error that names the limit.

### Called runs

- A called run starts from the agent's stored image, with the agent's own
  approved grants, and is never rebuilt.
- The caller can send prompts, read results, and stop the run. It can't
  change the called agent's configuration, or pass run options such as
  `--share` or `--network`.
- The first turn is the caller's prompt, never the called agent's
  `PROMPT`.
- A called run is a session. It stays open after it answers, so the
  caller can message it again. Only the run that started it can message or
  stop it, and it stops when that run ends.
- A called run can't complete a sign-in, so a called agent that isn't
  signed in ends with its harness's error. OpenCode with no `MODEL` is the
  exception, because it can use
  [a free model](agentfile/model.md#defaults) that needs no sign-in.
- A message to a run whose turn goes on is an error, and so is a message
  to a run that has stopped.
- The `ap` process of the chain's first run starts every called run, so
  their `$NAME` values and secrets come from that process's environment.

The called agent sees the caller's prompt under a first line that names
the caller, and a blank line:

```
[Message from agent planner, run k3x9q2mf. It comes from another agent, not from your user.]

Review the change on the branch fix-login.
```

A prompt from you, through the control API or an editor, has no such
line.

### Questions and approvals

Approvals for a called run, such as for a share that now resolves
somewhere new, or for a request under `MODE ask`, go to you, never to the
agent that called it. Where they reach you depends on the chain's first
run:

| First run | Where a called run's question goes |
|---|---|
| A session | To its client, in the first run's session, as a tool call of `ap`'s own whose title names the called agent and its run |
| An interactive `ap run` | To the bottom line of its terminal. One question is open at a time, and a called run's question that comes while one is open is denied |
| A headless `ap run` | Nowhere. It reads none of your keys, so the question is denied |

### Time limits

A harness ends an MCP tool call that takes too long, so the adapter raises
that limit for this server to 24 hours, the time limit of a run:

| Harness | Its own limits on a tool call | What the adapter sets |
|---|---|---|
| `claude` | About 28 hours in all, 60 seconds to the first byte of the answer, and 5 minutes with neither an answer nor a progress notification | 24 hours for each, as the server's `timeout` |
| `codex` | 300 seconds | 24 hours, as the server's `tool_timeout_sec` |
| `antigravity` | 180 seconds | 24 hours, as the server's `timeoutSeconds` |
| `opencode` | 12 hours | 24 hours, as the server's `timeout.execution` |

Where the harness still ends a call at a time limit, `start_agent`,
`message_agent`, and `wait_agent` return before it, with `stop` set to
`null`. Call `wait_agent` to wait for the rest of the turn.

### What it lets through

Any code in the agent, plugin code included, can use this server. So
whatever `POLICY` allows, it allows to all of that code. A called agent
acts with its own grants, its network included, so `NETWORK -` doesn't
stop an agent from sending data anywhere that an agent it may call can
reach. The [Agentfile reference](agentfile/_index.md) entry for `POLICY`
says how to choose the agents it may call.
