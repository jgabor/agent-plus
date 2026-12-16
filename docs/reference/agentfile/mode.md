---
title: MODE
description: Set how much the harness does in the VM without asking you.
weight: 10
params:
  spec: [mode, harnesses]
---

```
MODE read | ask | edit | auto | full
```

`MODE` sets how much the harness does inside the VM without asking you
first.

| Phase | Repeatable |
|---|---|
| build | no |

## Example

```
MODE edit
```

The harness reads, and edits files in its workspace. The
[table](#modes) says what each harness asks before.

## Modes

| Mode | The harness | `claude` | `codex` | `antigravity` |
|---|---|---|---|---|
| `read` | Reads and explores, and doesn't edit. In an interactive Claude Code run, approving its plan lets it start editing. In an interactive Antigravity run, approving a command outside its sandbox lets that command edit | `plan` | `read-only` sandbox, approval `never` | `default`, the sandbox, `proceed-in-sandbox`, and a deny rule `write_file(*)`. In a session, only `default` |
| `ask` | Reads, and asks before anything else | `default` | `read-only` sandbox, approval `on-request` | `default` |
| `edit` | Also edits files in its workspace. Claude Code asks before commands other than common file operations. Codex and Antigravity run commands in their sandbox, and ask before they leave it. In a session, Antigravity asks before each command | `acceptEdits` | `workspace-write` sandbox, approval `on-request` | `accept-edits`, the sandbox, `proceed-in-sandbox`, and an allow rule `write_file(<directory>)` for each directory of the workspace. In a session, `accept-edits`, with no sandbox |
| `auto` | Runs without routine prompts. The harness's own reviewer checks actions beyond reads and workspace edits, for Claude Code, or beyond the sandbox, for Codex and Antigravity | `auto` | `workspace-write` sandbox, approval `on-request`, reviewer `auto_review` | `auto`, or `edit`'s settings where the locked version refuses `auto` with the `AUTH` method |
| `full` | Skips permission prompts and the harness's checks, except the few actions the harness never approves on its own. The VM is the boundary | `bypassPermissions` | `--dangerously-bypass-approvals-and-sandbox` | `--dangerously-skip-permissions` |

## How the adapter sets the mode

The adapter sets the mode each time it starts the harness, `--resume`
included, on the harness's command line or in a settings file it writes. In
an Antigravity session, it sets the mode with ACP's `session/set_mode`. So
neither a project's settings nor an earlier session can pick another mode.

- The harness's workspace is its working directory, and every `SHARE` and
  `REPO`. The adapter adds them on the command line, with `--add-dir` or
  a configuration override. For a shared file, it adds the file's
  directory, unless that is the home directory. With `read` and `ask`,
  the Codex adapter adds no directory with `--add-dir`, because Codex's
  `read-only` sandbox reads every file, and an interactive Codex refuses
  `--add-dir` with it.
- `auto` depends on the harness. Claude Code needs a recent model for it,
  an administrator can turn it off, and its classifier's calls count
  toward token use on the API and Enterprise plans. When `auto` isn't
  available, Claude Code starts in its manual mode, and the run behaves
  like `ask`.
- A project's Claude Code settings can still turn a mode off.
  `disableAutoMode` makes `auto` start in manual mode, and
  `permissions.disableBypassPermissionsMode` makes Claude Code refuse
  `full`. With `full`, the adapter also sets the user setting that skips
  Claude Code's first-run warning (`skipDangerousModePermissionPrompt`).

With Codex:

- Every mode but `full` relies on Codex's own sandbox, so the guest's
  kernel has to support it.
- The `workspace-write` sandbox keeps network access off by default. With
  `auto`, the adapter turns it on
  (`sandbox_workspace_write.network_access`), because `NETWORK` already
  decides what the agent can reach. With `edit`, it stays off, so Codex
  asks before commands that need the network.
- With `edit` and `auto`, the adapter empties
  `sandbox_workspace_write.writable_roots`, so a project's settings can't
  add directories the sandbox lets the agent write.
- With `auto`, the adapter keeps `features.guardian_approval` on, and
  `features.guardianv2` off, and blanks what a project can tell the
  reviewer in `[auto_review]`, such as `policy`. So a project can't turn
  the reviewer off, give it instructions, or turn on the classifier that
  approves an action without asking the reviewer, with those keys.
- When the working directory is a share, a rule in its `.codex/rules` that
  allows a command lets Codex run that command outside its sandbox without
  asking, in every mode but `full`. With `auto`, its `.codex/config.toml`
  can also name a model catalog (`model_catalog_json`) that gives the
  reviewer its own policy, policy template, and model, and turns on
  guardian v2's classifier, with its own threshold and instructions.
- A headless run with `auto` uses `codex exec --approve-for-me`, which
  selects the same sandbox, approval policy, and reviewer.

With Antigravity:

- `read`, `edit`, and `auto` rely on Antigravity's own sandbox, so the
  guest's kernel has to support it.
- When the locked version refuses `auto` with the `AUTH` method, `ap build`
  warns, and the adapter uses `edit`'s settings.
- Antigravity doesn't ask before an edit under `/tmp`, or `$TMPDIR` when it
  is set. So with `ask`, and with `read` in a session, it can still change a
  share there.
- In a session with `read`, `ap` refuses each tool call that Antigravity
  asks about, such as an edit, a command, or a read outside its workspace,
  and that ends the turn.
- In a headless run, a tool call that needs approval is denied, and the run
  exits 0 with no answer.
- The tools of `ap`'s own MCP server ask too, with `read`, `ask`, and
  `edit`. With `auto`, they stay under Antigravity's reviewer, and with
  `full`, they run without asking.

## Who the harness asks

When the harness needs an approval, the request goes to whoever started
the run: your terminal for `ap run`, or the client of `ap`'s control API.
For a run that another agent started, it goes to whoever started the
first run in the chain, never to the calling agent. When there is no one
to ask, the request is denied.

## What MODE doesn't cover

`MODE` governs the harness's own tools. Hooks, MCP servers, and other code
that runs outside those tools aren't bound by it. With Claude Code, the
tools that an active command or skill allows (`allowed-tools`) also run
without asking.

So in any mode, the agent can still change what its `rw` shares and
persisted state hold, use a secret with its bound hosts, and reach what
`NETWORK` allows. Narrow those with the modes of [`SHARE`](share.md),
with [`PERMISSIONS`](permissions.md), and with [`NETWORK`](network.md)
rules.

## Defaults

Without `MODE`, the mode is `auto`.

## Errors

- a second `MODE` line

## Grant

`MODE` asks for no grant.
