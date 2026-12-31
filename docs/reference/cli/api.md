---
title: ap api
description: Serve the control API for agents on a local socket.
weight: 20
params:
  spec: [variables, grants, run, ap-api, the-socket, messages, sessions,
    turns, questions, what-ap-leaves-out-of-acp, model, mode, share,
    agents-calling-agents, harnesses]
---

`ap api` serves the control API on a local socket. A program of yours,
such as an editor or a script, connects to it to list agents, start them,
send them prompts, and answer their questions.

The control API is the [Agent Client Protocol](https://agentclientprotocol.com)
(ACP), at its stable version 1, with two methods of `ap`'s own. Building,
`ap diff`, `ap apply`, `ap discard`, and `ap secret` aren't part of it, and
stay commands.

## Synopsis

```
ap api
```

## The socket

- `ap api` binds a Unix socket, `ap-api.sock`, in the directory that holds
  the runs' sockets: `ap` in `$XDG_RUNTIME_DIR`, or else `runtime` in the
  store.
- It prints the socket's path on standard output, and runs in the
  foreground until you end it.
- When a signal ends `ap api`, it removes its socket and ends each
  session. Once each session's run has ended, it ends as that signal
  would.
- Only you can read and write the socket. Any process of yours can
  connect, as any can start `ap run`.
- A client speaks ACP on it as on standard input and output: one JSON-RPC
  message per line, in UTF-8.
- One `ap api` runs at a time. A second one fails with status 125, and
  names the first one's process ID. A socket that no running `ap api`
  holds, such as after a crash, is replaced.
- With no session, `ap api` starts no VM.

## Messages

| Message | Sent by | What it does |
|---|---|---|
| `initialize` | the client | Settles the version, and names what `ap` offers |
| `session/new` | the client | Starts a session, which is a new run of an agent |
| `session/prompt` | the client | Sends a prompt, and is answered when the turn ends |
| `session/cancel` | the client | Cancels the session's turn |
| `session/list` | the client | Lists the sessions that this connection started |
| `session/close` | the client | Stops a session's run |
| `_ap/agents` | the client | Lists the agents in your store |
| `_ap/runs` | the client | Lists every active run |
| `session/update` | `ap` | Reports a turn as it happens |
| `session/request_permission` | `ap` | Asks the client a question |

- Send `initialize` first. A request before it is an error.
- `ap` answers `initialize` with protocol version 1, whatever version the
  client asks for. Its capabilities offer `session/list` and
  `session/close`, prompts with embedded context but no images or audio,
  no MCP servers over HTTP or SSE, and no session loading. Its `_meta`
  holds `ap/agents` and
  `ap/runs`, set to true, for `ap`'s own methods. It offers no sign-in
  method.
- Any other request gets ACP's `Method not found` error, and any other
  notification is ignored.
- A message is at most 4 MiB. A longer one from the client, or a prompt
  that would be longer once `ap` passes it on, gets ACP's
  `Invalid request` error. An answer that would be longer is an error that
  says so, a longer question is answered as no, and a longer update is
  dropped.

`ap`'s own methods answer with arrays:

- `_ap/agents` answers with `agents`, an object for each agent in your
  store, sorted by name, with its `name` and its `harness`.
- `_ap/runs` answers with `runs`, an object for each active run, newest
  first, as [`ap ps`](ps.md) lists them, with `run`, the run's name,
  `agent`, `started`, the time it started in RFC 3339 format, and
  `caller`, the run that called it, or `null`.

## Sessions

A session is a run. Its ACP session ID is the run's name, so
[`ap ps`](ps.md), [`ap logs`](logs.md), [`ap exec`](exec.md),
[`ap stop`](stop.md), [`ap attach`](attach.md), [`ap diff`](diff.md),
[`ap apply`](apply.md), and [`ap discard`](discard.md) take it as they
take any run.

A session is neither headless nor interactive. Its harness starts in its
own structured mode, and takes one prompt after another, staying open
between turns. It never sends the agent's `PROMPT`: each turn's prompt is
the one the client sends.

`session/new` takes these in its `_meta`:

| Key | Meaning |
|---|---|
| `ap/agent` | The agent to run. Required |
| `ap/network` | An array of rules, each as `ap run --network` takes one, for this session |
| `ap/share` | `false` to leave `cwd` unshared |

- The session's `cwd` is what `--share <cwd>` is to `ap run`: a
  copy-on-write share that becomes the harness's working directory. It
  needs no approval, because your client sent it for you, as your shell
  would.
- Where the Agentfile already shares `cwd`, its own share and mode stand,
  and the harness starts there.
- With `ap/share` set to `false`, the Agentfile's shares alone decide, as
  with `ap run` and no `--share`.
- A `session/new` that `ap run` would refuse, such as for an agent that
  isn't in your store, or a `cwd` that isn't a directory, is an error, and
  starts nothing. So is one with `additionalDirectories` or a
  `systemPrompt`.
- A session's `$NAME` values and secrets come from the environment of the
  `ap api` that started it.
- A prompt takes text, links to files, and files the client put in it,
  which reach the harness as text. A link to a file inside a share reaches
  the harness as the file's path in the guest.
- A connection can prompt, cancel, and close only the sessions it started.
- A session ends when the connection that started it closes, or when
  `ap api` ends, so a client that dies leaves no VM running. It also ends
  with `session/close`, with `ap stop`, and after a run's 24 hours.
- When the agent isn't signed in, its run ends with the harness's error,
  and `session/prompt` answers with an error that names what fixes it. With
  `AUTH login`, that is `ap run <agent> -p ""`, where you sign in. With
  `AUTH key` or `AUTH token`, it is the host variable that `ap` reads the
  credential from. With no `AUTH` line, it is `AUTH login`, which keeps a
  sign-in between runs. OpenCode with no `MODEL` is the exception, because it
  can use [a free model](../agentfile/model.md#defaults) that needs no
  sign-in.

## Turns

- A turn's updates are ACP's `agent_message_chunk`, `agent_thought_chunk`,
  `plan`, `tool_call`, `tool_call_update`, and `usage_update`, and `ap` sends
  no other kind but `available_commands_update`, which lists the harness's
  commands.
- The answer to `session/prompt` ends the turn, and holds its stop
  reason.
- `session/cancel` ends the turn with the stop reason `cancelled`.
  `session/close` ends it the same way, and a prompt that comes after it
  ends as cancelled too.
- When the run ends during a turn for any other reason, `session/prompt`
  answers with an error that says the run ended. A later request for the
  session is an error.
- A file's path in an update, as a tool call's location or a diff's path,
  is its path on your host when the file is inside a share. A guest path
  outside every share never appears there, because your client would open
  your host's file of that name.

[`ap acp`](acp.md#what-a-turn-reports) says what each harness reports in
a turn.

## Questions

`ap` asks the client three kinds of question, as
`session/request_permission`:

| Question | When | Options |
|---|---|---|
| A grant that needs approval at a run's start, such as a share that now resolves somewhere new | In the session's first turn, before the VM starts | `allow_always` and `reject_once` |
| A request from the harness under `MODE` | When the harness asks | What the harness offers |
| The guest's request to open a URL | When the guest asks | `allow_once` and `reject_once` |

- For a grant or a URL, `ap` names a tool call of its own, whose title
  shows what it asks, escaped as approval prompts are. A grant you approve
  is added to the Agentfile's approval.
- With Antigravity and `MODE read`, `ap` refuses each of the harness's
  requests itself, and none reaches the client.
- When nothing needs approval, the VM starts with `session/new`.
- A no to a grant ends the session's run, and `session/prompt` answers
  with an error that names the grant.
- On yes to a URL, `ap` opens it, and relays its callback, as `ap run`
  does.
- A cancelled turn answers every open question of its session as no, and
  so does an answer whose outcome is `cancelled`.
- A session has at most 16 questions open at once. A question past that is
  answered as no, and doesn't reach the client.
- When an agent of the session calls another agent, the called run's
  questions come to this session, in a tool call whose title names the
  called agent and its run.

## What ap leaves out of ACP

An agent's files and commands stay in its VM:

- `ap` starts none of the MCP servers that a client sends in
  `session/new`, and says so on standard error. An agent's MCP servers come
  from its Agentfile, and run in the guest.
- `ap` never asks the client to read or write a file, to start a terminal,
  or for input, whatever the client offers.
- It offers no session loading, modes, configuration options, or sign-in.
  `session/load`, `session/resume`, `session/set_mode`,
  `session/set_config_option`, and `authenticate` get ACP's
  `Method not found` error.

## Output

`ap api` prints the socket's path on standard output. When a client sends
MCP servers in `session/new`, it says on standard error that it started
none of them.

## Exit status

| Status | When |
|---|---|
| 125 | Another `ap api` is running. The message names its process ID |
| 125 | `ap api` can't serve for any other reason, such as when it can't write the socket's path. The message says why |

## Examples

Start the server, and note the socket's path:

```
$ ap api
/run/user/1000/ap/ap-api.sock
```

A client then sends one JSON object per line. These three messages
initialize, start a session of `reviewer` on a project, and send it a
prompt:

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}
{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/home/me/code/project","mcpServers":[],"_meta":{"ap/agent":"reviewer"}}}
{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"k3x9q2mf","prompt":[{"type":"text","text":"Review the last commit."}]}}
```

The session ID in the third message is the one that `ap` gave in its
answer to the second. While the turn goes on, `ap` sends
`session/update` notifications, and the answer to the prompt holds its
stop reason, such as `end_turn`.

## See also

- [`ap acp`](acp.md) serves one agent on standard input and output, for
  an editor.
- [`ap api` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#ap-api)
