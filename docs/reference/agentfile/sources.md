---
title: Sources
description: Where REPO, PLUGIN, SKILL, and MCP get what they install.
weight: 3
params:
  spec: [sources, grants, build, host-requirements]
---

`REPO`, `PLUGIN`, `SKILL`, and `MCP` take a source: a git repository, or a
directory on your host.

```
SKILL anthropics/skills/skills/algorithmic-art@main
```

## Forms

| Form | Example | What it names |
|---|---|---|
| Shorthand | `anthropics/skills/skills/algorithmic-art@main` | A repository on GitHub, as `owner/repo`, then a subdirectory and an `@ref`, which are both optional |
| Forge URL | `https://github.com/anthropics/skills/tree/main/skills/algorithmic-art` | The page of a directory in a repository on GitHub, GitLab, or Forgejo. `ap` reads the ref and the subdirectory from the URL |
| Git URL | `https://codeberg.org/forgejo/forgejo` | The root of a repository, at its default branch, with an optional `@ref` |
| Local path | `./my-plugin` | A directory on your host |

## Forge URLs

To name a directory, open its page on the forge, and copy the URL:

```
SKILL https://github.com/anthropics/skills/tree/main/skills/algorithmic-art
SKILL https://gitlab.com/my-group/my-project/-/tree/main/skills/review
SKILL https://codeberg.org/my-name/my-repo/src/branch/main/skills/review
```

| Forge | Layout |
|---|---|
| GitHub | `https://github.com/<owner>/<repo>/tree/<ref>/<subdirectory>` |
| GitLab | `https://<host>/<group>/<project>/-/tree/<ref>/<subdirectory>` |
| Forgejo, such as Codeberg | `https://<host>/<owner>/<repo>/src/branch/<ref>/<subdirectory>`, or `src/tag` or `src/commit` |

- The subdirectory is optional. A query, such as GitLab's
  `?ref_type=heads`, and a fragment are ignored.
- On Forgejo, `src/branch` names a branch even when a tag has the same name,
  and `src/tag` names the tag.
- `ap` tells GitLab and Forgejo by the layout, so the page of one that you
  host works too.
- The ref is one part of the path. When a branch or a tag has a `/` in its
  name, the URL you copied has one too, so write it as `%2F`:
  `/src/branch/release%2Fv1/docs`.
- `ap build` fetches a GitLab page's repository from its URL with `.git` at
  the end, because GitLab redirects the URL without it.
- Any other page on `github.com`, such as a file's, is an error, and so is
  any other page with GitLab's `/-/` in its path.

## Refs

In a shorthand or a Git URL, the ref runs from the first `@` in the path
to the end, so it can hold `/`:

```
REPO torvalds/linux@v6.12
REPO https://codeberg.org/forgejo/forgejo@release/v1
```

`ap build` resolves every ref to a commit, and records the commit in
`Agentfile.lock`. Later builds reuse it, and `ap update` resolves the ref
again.

## Local paths

A local path is a directory on your host, which `ap build` captures as
[`ADD`](add.md) captures a directory. Use one when you develop a plugin or
a skill, and want to try it in a sandbox. It resolves as any
[host path](paths.md#host-paths) does, so one outside the build context
is a grant.

## How ap build fetches

Every form but a local path is a remote source. `ap build` fetches it with
the `git` on your host.

- Without `git`, a build with a remote source fails, and says that it
  needs `git`.
- `git` may use only the `https` and `ssh` transports. It checks nothing
  out, and runs no hook.
- A fetch that would hold an object larger than 512 MiB in memory fails,
  and the error names the source.

## Private sources

`ap build` fetches each source without credentials first. A private
source then needs your own git credentials: your ssh-agent, and the
credential helpers in your system and global git configuration.

- They are used on your host, only during the build, and never reach the
  guest.
- A source that needs them is a
  [grant](../../get-started/concepts.md#grants), because an Agentfile
  could otherwise copy your private code into its agent.
- When the lockfile doesn't record that a source needs them, `ap build`
  finds out only when its fetch without them fails. It asks you for the
  grant then, before it uses them. The lockfile records that the source
  needs them, so a later build asks before it fetches.
- With your credentials, `git` also reads the rest of your system and
  global git configuration, and your `~/.netrc`, as it always does. `ssh`
  signs in only with your ssh-agent, and reads none of your ssh
  configuration.
