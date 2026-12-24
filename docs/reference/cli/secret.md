---
title: ap secret
description: Keep the commands that print your secrets' values.
weight: 18
params:
  spec: [ap-secret, secret, seal, auth, harnesses]
---

`ap secret` keeps, for each secret's name, a command that prints its
value, such as one that asks your password manager. A run reads a secret
from your environment first, and runs that command when the variable is
unset.

## Synopsis

```
ap secret set <name> --command <command>
ap secret show <name>
ap secret ls
ap secret rm <name>
```

## Subcommands

| Subcommand | What it does |
|---|---|
| `set <name> --command <command>` | Keep `<command>` for `<name>`, replacing any command it had |
| `show <name>` | Print the command kept for `<name>`, as it was given |
| `ls` | Print the names that have a command, sorted, one per line |
| `rm <name>` | Remove `<name>` and its command |

## How it keeps them

- `ap secret set` keeps the command, and never a value, in
  `~/.config/ap/secrets`, a file that only you can read.
- The command is kept in the clear, so it mustn't hold the secret itself.
  Have it fetch the value from somewhere else.
- `ap secret show` prints the command, and never runs it or prints a
  value. `ap secret ls` never prints a command.
- `ap` never keeps a secret's value on disk in the clear.
- `ap secret set` never takes a value as an argument, so a value stays out
  of your shell history and the process list.
- `ap secret` works the same on every host.

v0.1.0 has no secret store on any host. `ap secret set <name>` without
`--command` reads no value. It says that there is no secret store, names
`--command` and the environment variable that a run reads first, and exits
1.

After v0.1.0, `ap` will have a secret store: the macOS Keychain, and one
on Linux.

## When a run reads a secret

A secret comes from a `SECRET` line, or from `AUTH key` or `AUTH token`.
At run time, `ap run` reads its value from a host environment variable:
the secret's name for `SECRET`, `ANTHROPIC_API_KEY`, `CODEX_API_KEY`, or
`GEMINI_API_KEY` for `AUTH key`, and `CLAUDE_CODE_OAUTH_TOKEN` for
`AUTH token`. With OpenCode, `AUTH key` reads the variable of
[the provider that `MODEL` names](../agentfile/auth.md#opencodes-providers).
When that variable is unset, `ap run` runs the command that `ap secret set`
kept for its name:

- once per run, with `sh -c` on your host, before any VM starts
- with its standard input and standard error on your terminal, so a
  password manager can prompt you
- taking its standard output, without the trailing newlines, as the value

A command that fails, or prints nothing, fails the run with status 125.
The error names the secret and how the command ended, and never shows what
it printed. With neither a variable nor a command, the run fails, and the
error names the secret.

`ap build` reads a `SEAL` value from the same places, to encrypt it into
the image.

## Output

`ap secret show` prints a command, and `ap secret ls` prints names, one per
line.

## Exit status

| Status | When |
|---|---|
| 0 | It did what you asked |
| 1 | `show` or `rm` named a secret that has no command, `set` had no `--command`, or `ap` can't write what you asked for. It says so on standard error |

## Examples

Keep a command that reads a token from `pass`:

```sh
ap secret set GITHUB_TOKEN --command 'pass show github/token'
```

Check what is kept:

```sh
ap secret ls
ap secret show GITHUB_TOKEN
```

A run of an agent with `SECRET GITHUB_TOKEN` then runs that command, unless
`GITHUB_TOKEN` is set in your environment.

## See also

- The [Agentfile reference](../agentfile/_index.md) covers `SECRET` and
  `AUTH`.
- [`ap secret` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#ap-secret)
