# Agent+

Agent+ runs coding agents in isolated, disposable machines. You describe an
agent in an `Agentfile`: which harness it runs, what it knows, which plugins,
skills, and MCP servers it gets, and what it may reach. Then `ap run` starts
it in a Linux microVM with its own filesystem, network policy, and optional
desktop. Your real harness configuration is never touched.

> [!IMPORTANT]
> **Status: in development.** v0.1.0 isn't out yet, and a
> [preview](#install) may come before it. The
> [roadmap](https://github.com/jgabor/agent-plus/issues/158) shows what works
> today, and what comes next. This README describes the intended product. The
> Agentfile reference is [SPEC.md](SPEC.md).

`ap` is a single binary, written in Rust. It includes:

- a VMM (virtual machine monitor): KVM on Linux, Hypervisor.framework on macOS
- the Agentfile builder and a content-addressed layer store
- a virtual filesystem with copy-on-write shares
- an egress proxy that enforces network rules and injects secrets
- a desktop with our own Wayland compositor, Chromium, and computer-use
  tools, shown in a native window
- adapters for Claude Code, Codex, Antigravity, and OpenCode
- a control API, with an ACP bridge for editors and an in-guest MCP server
  for agents calling agents

## Getting started

This section is a quick tour. The [documentation](docs/_index.md) covers
each step in more depth.

### Install

v0.1.0 isn't out yet. A preview for Linux x86_64 may come before it. The
[releases page](https://github.com/jgabor/agent-plus/releases) has each preview
that is out, with its own `install.sh`. Read
[what a preview lacks](docs/get-started/install.md#what-a-preview-lacks) first.

You can also build `ap` from `main` with [Rust](https://rustup.rs) on Linux
x86_64 or macOS on Apple Silicon.

On Linux x86_64, first add the standard library of the target that `ap` is
built for:

```sh
rustup target add x86_64-unknown-linux-musl
```

Then build and install it:

```sh
cargo install --git https://github.com/jgabor/agent-plus --locked \
  --target x86_64-unknown-linux-musl ap
```

Keep `--target`. `ap` also runs inside each machine, as its first program, so
it has to be static. What Cargo builds without the flag isn't.

On macOS on Apple Silicon, build from `main` in a clone of this repository
(whose `rust-toolchain.toml` and `.cargo/config.toml` supply the targets and
`rust-lld`). First build the static arm64 Linux `ap` that runs inside the
guest, then install the Mac `ap` with `AP_GUEST` pointing to it, and give the
installed binary an ad hoc signature with the Hypervisor entitlement:

```sh
cargo install --path crates/ap --locked \
  --target aarch64-unknown-linux-musl --root target/guest-ap
AP_GUEST="$PWD/target/guest-ap/bin/ap" \
  cargo install --path crates/ap --locked
codesign --force --sign - --entitlements crates/ap/ap.entitlements \
  "${CARGO_HOME:-$HOME/.cargo}/bin/ap"
```

From v0.1.0, `ap` will ship as one binary for each supported host:

| Host | Status |
|---|---|
| Linux x86_64 | v0.1.0 (needs access to `/dev/kvm`) |
| macOS on Apple Silicon | v0.1.0 |
| Linux arm64 | next |
| Windows x86_64 | next |
| macOS on Intel | not planned |

`ap` downloads the OS image and the harness the first time an agent needs
them. It needs `git` on your host for two things: `ap build` uses it to
fetch a remote source, such as a plugin from GitHub, and `ap apply` uses it
to import a branch. An agent with no remote source builds without it.

`ap` needs a reasonably modern CPU: Intel Broadwell or AMD Zen and newer on
x86_64, or the ARMv8 crypto extensions on arm64 (Apple M1 and newer; a
Raspberry Pi 4 does not qualify).

### Quick start

Create an agent that tries a plugin:

```sh
ap init try-context7
```

This writes `try-context7/Agentfile`, with the network and calls to other
agents closed. Add the plugin you want to try, and the host it talks to:

```
AGENT claude:latest
AUTH login
NETWORK -
NETWORK +mcp.context7.com
POLICY -

PLUGIN https://github.com/anthropics/claude-plugins-official/tree/main/external_plugins/context7
```

If you leave out `NETWORK +mcp.context7.com`, `ap build` suggests it,
because that's where the plugin's MCP server lives.

Run it:

```sh
ap run ./try-context7
```

The first build lists what the agent may do on your host and asks you to
approve it. Here, that's the agents it may call, which is none, and the
network policy: closed, except for `mcp.context7.com` and the hosts Claude
Code needs for its model and sign-in.
Then `ap` boots a microVM and opens Claude Code in your terminal. Sign in
once with `/login`; `AUTH login` remembers it for the next run. When you
exit, the machine is gone. Your own `~/.claude` was never involved.

Point the agent at a project:

```sh
cd ~/code/my-project
ap run try-context7 --share .
```

The share is copy-on-write, and it becomes the agent's working directory.
The agent can edit freely, and your files stay untouched. Review and bring
back what it did:

```sh
ap diff try-context7
ap apply try-context7
```

When the share is a repository's root, `ap apply` lands the agent's work on
a new branch, `ap/try-context7/<run>`. Review it as you would a stranger's
pull request.

Give it a prompt instead of a conversation:

```sh
ap run try-context7 --share . -p "Find unused dependencies and explain them."
```

A run with a prompt is headless. It streams the agent's output and exits
with its status.

Watch it work:

```sh
ap run --gui try-context7
```

The default OS comes with a desktop and Chromium. `--gui` opens the agent's
desktop in a native window.

### Core commands

#### Agents

- `ap init [dir]`: create an Agentfile with sensible defaults, network and
  agent calls closed
- `ap build [dir]`: build an agent into the local store
- `ap update [dir]`: re-resolve versions and refs, rewrite
  `Agentfile.lock`, forget the model a session recorded, and rebuild
- `ap fmt [dir]`: format an Agentfile
- `ap lint [dir]`: flag what wastes an agent's context or contradicts
  itself, without building it. With `--cost`, print what each part adds to
  the context
- `ap check [dir]`: check an agent's format, lint, and contract in one
  pass, without building it or changing a file
- `ap ls`: list built agents
- `ap inspect <agent>`: show an agent's layers and its approved grants:
  shares, host env vars, secrets, git credentials, network policy, and the
  agents it may call. With `--network=<destination>`, say whether the agent
  may reach it, and which rule decides
- `ap rm <agent>`: remove an agent and its persisted state

#### Runs

- `ap run <agent> [-p <prompt>]`: start a run, interactive without a prompt
  and headless with one
- `ap ps`: list running agents, with their forwarded ports
- `ap attach <run>`: attach to a running agent's terminal
- `ap logs <run>`: show a run's output and network decisions
- `ap trace <run>`: show what the agent did in a run, turn by turn, with
  its tokens and cost
- `ap exec <run> <command>`: run a command inside a running agent
- `ap stop <run>`: stop a run

#### Changes

- `ap diff <agent | run>`: show unapplied changes in copy-on-write shares
- `ap apply <agent | run>`: bring changes back (a branch when the share is a
  repository's root, files otherwise)
- `ap discard <agent | run>`: throw unapplied changes away

#### State and secrets

- `ap reset <agent | digest>`: delete an agent's persisted state, including the
  sign-in from `AUTH login`
- `ap secret set|show|ls|rm`: keep the command that prints a secret, such as
  `pass show`, for a run to read it with

#### Integration

- `ap acp <agent>`: expose an agent over the Agent Client Protocol, for
  editors such as Zed
- `ap api`: serve the control API on a local socket
- `ap mcp <run>`: let an app on your host, such as Claude Desktop or Cursor,
  drive a running agent's desktop

#### Distribution

- `ap build --exe`: export a standalone executable
- `ap push` and `ap pull`: share agents through a registry (after v0.1.0)

#### Diagnostics

- `ap boot [--timeout N] [-- COMMAND...]`: boot a bare machine with no agent,
  then print its kernel release and power off, or run the command and exit
  with its status

#### About

- `ap --version`: print the version

## Why Agent+?

Trying a new plugin, skill, or MCP server today means installing it into the
same harness config you use for real work. You run code you haven't read
with your credentials, your files, and your network, and undoing it is
manual. Trying the same thing in a second harness means learning a second
plugin format.

Agent+ applies the Dockerfile idea to agents. One file declares the agent.
One binary builds it and runs it in a microVM. Nothing leaks into your real
setup, and the agent gets your files, environment, and secrets only through
grants you approve.

### The problem

Agent setups drift. Every harness keeps its own config directory,
instruction file, plugin format, and MCP configuration, and every experiment
leaves something behind. Reproducing the agent that worked yesterday means
reconstructing a config directory by hand.

Agents also run with your permissions. Approval prompts on every action
defeat the point of delegating, while skipping prompts on your own machine
is a real risk, especially with code you just downloaded. Computer use
raises the stakes: in today's desktop apps, it drives your real desktop. A
sandbox makes all of this easy only if the boundary is real, and only if it
costs nothing to use.

### One Agentfile, any harness

An Agentfile describes intent, not one harness's file layout. `SYSTEM`
becomes `CLAUDE.md` for Claude Code, and `AGENTS.md` for Codex, Antigravity,
and OpenCode. A plugin written for one harness is translated for the others.
`AUTH login` maps to whatever file the harness keeps its sign-in in. To try
the same setup in a different harness, change one line. With OpenCode,
`AUTH key` and the default closed network also need a `MODEL` that names
the provider.

Every harness gets the same machine: the same Debian-based OS, the same
toolchains (Rust, Go, Python, and Node through `vp`), Chromium, and the same
filesystem layout. Differences between agents come from the harness, not
from the environment.

### A desktop built for agents

Computer use today is a loop: take a screenshot, guess, click, sleep, and
take another screenshot. An agent's desktop runs our own Wayland compositor,
which knows when the screen has settled and what every window is. Every
harness gets the same tools for it:

- **Settled results.** An action returns once the screen has stopped
  changing, so an agent doesn't guess with sleeps.
- **Windows as objects.** Agents list, launch, focus, move, and close
  windows by ID, and capture one window instead of the whole screen.
- **A semantic UI tree.** Where an app exposes accessibility data, an agent
  acts on a named button instead of coordinates.
- **Batched actions.** A sequence of clicks and keys is one call with one
  result, instead of a model round trip for each step.

### Safe where it counts

- **A real boundary.** Every agent runs in its own Linux microVM, with its
  own kernel. Nothing is shared with your host kernel.
- **You approve what an Agentfile asks of your host.** Files outside its
  directory, write access, host environment variables, secrets, your git
  credentials, the network policy, and the agents it may call are grants.
  `ap` lists them on the first build and asks again whenever they widen.
  Shares are checked again on every run, so a share can't be swapped for a
  link to somewhere else. An Agentfile from a cloned repository can't
  quietly read your `~/.ssh`.
- **Secrets the agent can't read.** By default, the agent sees a
  placeholder. The egress proxy swaps in the real value only in approved
  headers, on requests to that secret's hosts.
- **The harness's own review stays on.** Agents run in `MODE auto` by
  default, so the reviewer of Claude Code, Codex, or Antigravity (where it
  offers `auto`) checks anything beyond routine work in the workspace.
  `MODE full` turns it off when the VM is all you want. OpenCode has no
  reviewer, so its `MODE auto` is close to `full`, and the VM is the
  boundary.
- **Your files stay yours.** Shares are copy-on-write. `ap diff` shows what
  changed, and `ap apply` brings it back, as a git branch when the share is
  a repository's root. Nothing under `.git/` is ever applied, because hooks
  and config can run commands on your host. `PERMISSIONS` keeps specific
  files out of reach for every process in the agent.
- **Closed until you open it.** An agent with no `NETWORK` line reaches only
  its harness's hosts, and one with no `POLICY` line calls no other agent.
  `NETWORK +` opens the network, including your local network, services on
  your host's network addresses, and cloud metadata endpoints. `POLICY +`
  lets the agent call every agent in your store, and a called agent acts
  with its own grants. Both are grants, so `ap build` lists them and asks
  first.
- **Network rules that mean what they say.** The most specific rule wins,
  and matching respects label and path boundaries, so `+kagi.com` never
  allows `kagi.com.evil.net`. The reference lists the limits.
- **Computer use stays inside.** The agent clicks and types on its own
  desktop, inside the VM, never on yours.
- **Your account, the vendor's binary.** Proprietary harnesses are
  downloaded from their vendors on your machine and are never
  redistributed. You sign in through the harness's own login flow, or with
  your own key.

`AUTH login` keeps the harness's own credential file between runs, like a
dev container that keeps credentials in a volume. Anything in the agent can
read it. With OpenCode, that file is OpenCode's database, which holds the
conversation history too. With Claude Code, it also keeps `.claude.json`,
which can list MCP servers, so code that ran once can add a server that
starts on later runs.

### Fast and small

`ap` is built so that an agent costs only what its processes use:

- **Independent layers.** `AGENT` gets a layer of its own, and so does each
  `ADD`, `REPO`, `SKILL`, `PLUGIN`, and `MCP <source>`. A harness or OS layer
  is keyed by its name and the digests of what `ap` downloads for it, and any
  other layer by the line and its resolved inputs. Lines such as `PROMPT` and
  `MODEL` have no layer of their own. A small, final layer holds the harness's
  configuration. A change rebuilds only the layers made from what changed.
- **One store.** Layers are content-addressed and shared across agents, so
  the OS and the harness download once.
- **Lazy everything.** The guest reads only the blocks it touches, memory is
  committed only when the guest uses it, and the desktop starts only when
  something needs it.
- **No codec for the local window.** The native window draws the guest's
  framebuffer directly. Desktop session recordings (`--record=<path>`) and
  the remote viewer's motion use our own pure-Rust AV1 encoder, paired with
  lossless tiles for still content in the remote viewer.

> [!NOTE]
> These budgets are targets, not measurements. Every change will be
> measured against them, and a regression blocks a release.

| Budget | Target |
|---|---|
| Boot to guest init | under 150 ms |
| `ap run` to a ready harness, with layers cached | under 1 s |
| Idle overhead of `ap`, the VMM, and the guest kernel | under 64 MiB |
| `ap build` with nothing changed | under 100 ms |
| Desktop cost until first use | under 2 MiB |

### Pure Rust

`ap` is pure Rust:

- There is no C anywhere in its dependency tree, and building it compiles
  no C.
- Our own crates have no build scripts. Dependencies may keep pure-Rust
  build scripts, but only after an audit.
- Building needs the Rust toolchain plus the platform linker that rustc
  calls: the system C toolchain on Linux, or the Xcode Command Line Tools
  on macOS.

That covers all of `ap`, including the VMM, the network stack, TLS
([graviola](https://github.com/ctz/graviola)), the filesystem, and the
display codec. It doesn't cover the `git` on your host, which `ap build`
runs to fetch a remote source, and `ap apply` runs to import a branch. It
can't cover what runs inside the guest: the Linux kernel, the Debian
userland, Chromium, the harnesses, and the xkbcommon library our compositor
needs come from their own projects, pinned by digest.

### Prior art

Agent+ builds on ideas that already work:

- **[Docker Sandboxes](https://docs.docker.com/ai/sandboxes/)** runs
  harnesses in microVMs, with placeholder credentials and deny-by-default
  networking. It runs local MCP servers on the host rather than in the VM,
  its kit format has no plugin capability, and it offers no single-file
  export or desktop.
- **[smolvm](https://github.com/smol-machines/smolvm)** packs a machine into
  a self-contained executable that boots in under 200 ms. It does not know
  what an agent is.
- **[docker-agent](https://docs.docker.com/ai/docker-agent/)** distributes
  agents as OCI artifacts and serves them over ACP. It runs harnesses on the
  host, without isolation.
- **[Claude Cowork](https://support.claude.com/en/articles/14479288-claude-cowork-architecture-overview)**
  runs the code Claude writes in a local Linux VM with filtered egress. Its
  agent loop and computer use stay on your host, and it runs only Claude.

What Agent+ adds is the combination: harness-aware plugins, skills, and MCP
servers; one daemonless binary; the same desktop for every harness, with
computer use kept inside the VM; and a control API that drives every
harness the same way.

## Roadmap

The [roadmap issue](https://github.com/jgabor/agent-plus/issues/158) shows how
far v0.1.0 is, and it updates every night.

- **v0.1.0:** Linux and macOS on Apple Silicon. Claude Code, Codex,
  Antigravity, and OpenCode. The store, grant approval, copy-on-write
  shares, network rules, secrets, `AUTH`, `PERSIST`, `PERMISSIONS`,
  `POLICY`, the desktop (our Wayland compositor, Chromium, and computer-use
  tools) with a native window and AV1 video recordings (`--record=<path>`),
  the control API with its ACP bridge, the built-in MCP server for agents
  calling agents, and run transcripts with their tokens and cost. `ap lint`
  and `ap check` find wasted context and mistakes before a build. `ap mcp`
  lets apps on your host drive an agent's desktop.
- **Next:** Windows, Claude Desktop as a harness, running inside the
  agent's VM, the remote viewer, registries (`ap push` and `ap pull`), and
  approval on first run for pulled images.
- **Later** (*proposed*): VM snapshots for resuming mid-task, composition
  (reusing a base agent), a `RUN` escape hatch if demand for custom
  toolchains fragments, and ChatGPT Desktop as a harness, after Claude
  Desktop.

## License

Apache-2.0. The full text is in [LICENSE](LICENSE).

Agent+ is not affiliated with Anthropic, OpenAI, Google, or OpenCode.
Claude, Claude Code, Codex, ChatGPT, Antigravity, Gemini, OpenCode, and
other names are trademarks of their owners.
