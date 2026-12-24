---
title: PERMISSIONS
description: Allow or deny reads and writes in shares and persisted state.
weight: 24
params:
  spec: [run, share, permissions]
---

```
PERMISSIONS +read:<path> | -read:<path>
PERMISSIONS +write:<path> | -write:<path>
```

`PERMISSIONS` decides which files in shares and in persisted state the
agent can read and write. `ap` serves those files from your host, and
checks the rules there, so they hold for every process in the guest,
whichever harness runs: the harness, plugin code, and any script the
agent starts.

| Phase | Repeatable |
|---|---|
| run | yes |

## Example

```
SHARE . rw
PERMISSIONS -write:.husky
PERMISSIONS -write:.github/workflows
PERMISSIONS -read:.env
```

The agent can change the project, except what is in `.husky` and
`.github/workflows`, and it can't read `.env`.

## How rules apply

- `read` covers reading or running a file, and listing a directory.
  `write` covers creating, changing, renaming, and removing. A denied
  access fails with a permission error.
- A rule covers its path and everything under it. There are no wildcards.
- The most specific rule wins: a longer path beats a shorter one. Two
  rules for the same path and access with opposite signs resolve to deny.
- A `+` rule only allows again what a broader `-` rule denied. It can't
  make an `ro` share writable, or open the files that
  [`SHARE`](share.md#writes-in-an-rw-share) keeps read-only.
- `PERMISSIONS` sees files, not commands, so it can't express a rule such
  as "no `git push`".

## Paths

- `<path>` is a guest path. A relative path resolves against the working
  directory (see [`WORKDIR`](workdir.md)), so `.env` follows the project
  the agent works in. When `ap run --share` moves the working directory, a
  relative rule applies in both places, so `--share` can't lift it. Use
  `~/` or `/` for any other path.
- Rules apply to a file's real path, so a symlink can't get around them.
- Renaming or hard-linking a denied path fails, and so does renaming a
  directory above it, or making a symlink at it or above it, because the
  file would leave its rule behind. Renaming or hard-linking a file to a
  denied path, or to a path above one, fails too. A path counts as denied
  here whether a `read` rule or a `write` rule denies it.
- A `-` rule also covers what its path leads to through symlinks in
  shares, as they are when the run starts. So if `.github` is a symlink to
  `ci/github`, `-write:.github/workflows` covers `ci/github/workflows`
  too. A `+` rule doesn't follow symlinks, so a symlink the agent made
  can't widen what it allows.
- A `-write` rule also covers what each symlink in a share beneath its path
  leads to. So if `docs/api` is a symlink to `../generated/api`,
  `-write:docs` covers `generated/api` too. To let the agent write there all
  the same, add a `+write` rule for a longer path than the `-write` rule's,
  such as `+write:generated/api`. When the `-write` rule's own path leads
  through a symlink, it has to be longer than what that leads to as well.
- In a share, paths match as your host's filesystem matches them, so on
  macOS, `-read:.env` covers `.ENV` too.

## Persisted state

- A `-read` rule doesn't hide a file that comes from the image until the
  agent changes it. No rule covers the files the adapter manages, which
  come from the image on every run (see [`PERSIST`](persist.md)).
- A rule can stop the harness from writing its own state, such as its
  sessions. The run still starts, and what the harness does then is up to
  the harness.
- In a headless or an interactive run, a `-read` rule for the harness's
  session files keeps `ap` from reading them too, so the run's transcript
  leaves out what is there, and `ap trace` says so.

## Defaults

Without `PERMISSIONS`, everything in the guest is allowed.

## Errors

- a rule for a guest path outside every share and the persisted state.
  The error names the path, at build time and at run time.
- a directory that `ap` can't list when the run starts, where it looks for
  the symlinks that a `-write` rule covers. One that your user can't go
  through either is no error.

## Grant

`PERMISSIONS` asks for no grant, so it needs no approval. It grants
nothing on your host, and only narrows what the agent can do.
