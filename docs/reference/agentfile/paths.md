---
title: Paths
description: How host and guest paths resolve, and where files land by default.
weight: 2
params:
  spec: [paths, grants, guest-environment]
---

An Agentfile names two kinds of paths. A **host path** names a file or
directory on your machine. A **guest path** names a place in the agent's
VM, where something lands.

```
ADD ./prompts /opt/prompts
```

Here `./prompts` is a host path, and `/opt/prompts` is a guest path.

## Host paths

Host paths appear in [text values](format.md#a-path) that are paths, and
in `ADD`, `SHARE`, and [local sources](sources.md).

- A relative path resolves against the directory that holds the
  Agentfile. That directory is the **build context**.
- `~/` is your home directory on the host.
- An absolute path is used as it is.

A host path outside the build context is a
[grant](../../get-started/concepts.md#grants), so `ap` asks you before it
reads or shares it. A later build asks again when such a path is new, or
when an approved path now resolves somewhere else.

### Symlinks

Before it checks a host path, `ap` makes it canonical: it resolves `.` and
`..`, and follows symlinks, including a symlink you name yourself. A
symlink inside the build context that points outside it counts as
outside. Inside a directory that `ADD` copies, symlinks are copied and
never followed (see [`ADD`](add.md)).

After the check, `ap` opens the canonical path, refusing any symlink on
the way, and reads or shares the file only through what it opened. If a
symlink was swapped in after the check, the build or the run fails, and
doesn't follow it.

### An Agentfile that is a symlink

When the Agentfile is a symlink, the build context is the directory of the
file it links to, and the agent is named after that directory.

- The build reads and writes the lockfile in that directory.
- Where errors and the approval prompt name the Agentfile, they show the
  path of the file it links to.
- The link is an error unless the `Agentfile` in that directory leads to
  the same file.

## Guest paths

Guest paths are destinations. `~/` and a relative guest path resolve
under `/home/agent`, the agent's home directory. `ap` normalizes a guest
path before it checks it.

### The mirror rule

When `ADD` or `SHARE` has no destination, the mirror rule picks the guest
path:

| Host path | Guest path |
|---|---|
| `./data` | `~/data` |
| `./fixtures/db.sqlite` | `~/fixtures/db.sqlite` |
| `.` | `~/<name of the Agentfile's directory>` |
| `~/notes` | `~/notes` |
| `/var/log/output.log` | `/var/log/output.log` |
| `../shared` | an error, so give a destination |

### Destinations that are errors

- Two destinations where one equals or contains the other, whichever
  instructions they come from. For example, `ADD ./git` collides with
  `~/git/<name>`, where `REPO` puts a repository.
- A destination that equals, contains, or is inside a reserved path:
  - the system directories `/bin`, `/boot`, `/dev`, `/etc`, `/lib*`,
    `/proc`, `/run`, `/sbin`, `/sys`, and `/usr`
  - the harness's configuration directories, such as `~/.claude`,
    `~/.codex`, `~/.gemini`, and `~/.config/opencode`. Use `PLUGIN`, `SKILL`,
    `MCP`, `AUTH`, and `PERSIST` to put things there.
  - `~/.local/share/opencode`, where OpenCode keeps its database
  - `~/.config/antigravity`, where Antigravity keeps its sign-in scope
  - `~/.local/share/ap`, where the servers of `MCP` and `PLUGIN` keep their
    data
  - `~/.claude.json`, where Claude Code keeps its first-launch state
