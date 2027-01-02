# Agentfile reference

<!-- waived: intro -->
> **Status: draft.** Nothing described here is implemented.

Agent+ builds agents from the instructions in an
Agentfile. <!-- waived: term -->An Agentfile is a text file that declares which
coding-agent harness to run, what the agent knows, what it can reach, and what
it may keep. `ap build` turns an Agentfile into an image in the local store.
`ap run` starts that image in an isolated Linux microVM.

<!-- waived: intro -->
This page describes the instructions you can use in an Agentfile.

## Overview

The Agentfile supports the following instructions:

| Phase | At most once | Can repeat |
|---|---|---|
| Build | [`AGENT`](#agent), [`OS`](#os), [`PROMPT`](#prompt), [`MODEL`](#model), [`EFFORT`](#effort), [`MODE`](#mode), [`COMPRESSION`](#compression) | [`SYSTEM`](#system), [`ADD`](#add), [`REPO`](#repo), [`PLUGIN`](#plugin), [`SKILL`](#skill), [`MCP`](#mcp), [`SEAL`](#seal) |
| Run | [`AUTH`](#auth), [`WORKDIR`](#workdir) | [`ENV`](#env), [`SECRET`](#secret), [`SHARE`](#share), [`PERSIST`](#persist), [`PERMISSIONS`](#permissions), [`PORT`](#port), [`NETWORK`](#network), [`POLICY`](#policy) |

Every instruction has a phase:

- **Build** instructions are resolved when you run `ap build`. Their content
  is captured into the image.
- **Run** instructions are stored in the image as declarations and bound
  each time the agent starts. A run instruction never bakes content from
  your disk or environment into the image.

`ap build` reports every error it can find in the Agentfile itself. An error
that depends on what another line says waits while that line can't be read.
Errors that depend on your host at run time, such as a missing secret or an
unset variable, fail the run.

## Format

An Agentfile is a UTF-8 text file. The default name is `Agentfile`. Line
endings are normalized to LF when the file is read. A byte order mark at the
start of the file is ignored.

```
# Comment
INSTRUCTION arguments
```

- Instructions are case-insensitive. <!-- waived: advice -->By convention they
  are uppercase.
- Each instruction occupies one line, unless its text is in a fenced block
  (see [Text values](#text-values)). <!-- waived: advice -->Use a fenced block
  for long text, or repeat the instruction.
- Outside fenced blocks, a `#` starts a comment only as the first
  non-whitespace character of a line, because prompts, URLs, and paths
  contain `#`.
- Blank lines are ignored outside fenced blocks.
- Unknown instructions, and a non-repeatable instruction that appears twice,
  are errors.
- Apart from `AGENT`, which comes first, instruction order matters only for
  text: repeated `SYSTEM` values concatenate in file order.

### Arguments

Arguments are separated by whitespace. Double quotes group characters into
one argument. Inside quotes, `\"` is a quote and `\\` is a
backslash. <!-- waived: pointer -->The values of `SYSTEM`, `PROMPT`, and `ENV`
follow their own rule (see [Text values](#text-values)).

```
SHARE "./My Notes"
```

An unquoted argument that starts with `--` is an error, which keeps flags
available to later versions.

<!-- waived: intro -->
A few instructions end in an optional word that sets a mode.

```
SHARE ./out rw
REPO jgabor/agent-plus history
SECRET AWS_SECRET_ACCESS_KEY visible
```

The word is matched exactly and must be the last
argument. <!-- waived: advice -->To use one of these words as a destination,
write it as a path, such as `./rw`.

### Text values

<!-- waived: intro -->
`SYSTEM` and `PROMPT` take text in one of three forms.

**Single-line text.** If the rest of the line is exactly one quoted string,
the value is that string's content. Otherwise, the value is the rest of the
line, verbatim, quotes included. Whitespace at either end of the rest of the
line isn't part of the value.

```
SYSTEM You are a careful reviewer.
SYSTEM "Be concise."
SYSTEM Say "hello" first.
```

<!-- waived: example -->
The values are `You are a careful reviewer.`, `Be concise.`, and
`Say "hello" first.` In the third line, the rest of the line is not one
quoted string, so the quotes are kept.

**Bare path.** A value that is one [argument](#arguments) and starts with an
unquoted `./`, `../`, `/`, or `~/` is the path of a host file whose content is
the text. A missing file is an error, never silently treated as text. A path to
anything but a regular file, such as a directory or a device, is an error
too. `ap build` and `ap update` refuse a `PROMPT` file over 4 MiB, and `SYSTEM`
files over 4 MiB in all, where one that two lines name counts
twice. <!-- waived: advice -->Quote the whole value to use it as text.

```
SYSTEM ./prompts/system.md
PROMPT "/review"
```

<!-- waived: example -->
Here `/review` is a slash command, so it is quoted.

<!-- waived: example -->
A path with spaces stays one argument if you quote only the part that has
them. `ap` removes those quotes.

```
SYSTEM ./"My Prompts"/system.md
```

**Fenced block.** For multi-line text, use a CommonMark-style code fence.

````
SYSTEM
```
You are a careful reviewer.

# Rules
Prefer small diffs.
```
````

Fence rules:

- The opening fence is either the line directly after the instruction, or
  the instruction's entire argument (`SYSTEM ``` `). After a bare `SYSTEM`
  or `PROMPT`, the very next line must be the opening fence, starting in the
  first column. `ap fmt` rewrites the end-of-line form to the next-line form.
- An opening fence is three or more backticks, optionally followed by an
  info string. The info string is ignored, so ` ```markdown ` works.
- The block ends at the first line that starts in the first column and
  holds only backticks, at least as many as the opening fence, optionally
  followed by whitespace. <!-- waived: advice -->To put a code block inside
  the text, open with four backticks.

  `````
  SYSTEM
  ````
  Answer in this format:

  ```json
  {"verdict": "approve"}
  ```
  ````
  `````

- The value is the lines between the fences, verbatim, joined with newlines
  and ending with a newline.
- An empty block and an unclosed fence are errors.

### Paths

The host paths in text paths, `ADD`, `SHARE`, and local sources resolve like
this:

- A relative path resolves against the directory that contains the
  Agentfile. <!-- waived: term -->That directory is the build context. If the
  Agentfile is a symlink, the build context is the directory of the file it
  links to, and the agent is named after that directory. The build reads and
  writes the lockfile there, and where its errors and approval prompt name the
  Agentfile, they show the path of the file it links to. A link is an error
  unless the `Agentfile` in that directory leads to the same file.
- `~/` is your home directory on the host.
- Before any check, host paths are canonicalized: `.` and `..` are resolved
  and symlinks are followed, including a symlink you name directly. A
  symlink inside the build context that points outside it counts as
  outside. <!-- waived: pointer -->Symlinks found inside a directory that `ADD`
  copies are handled differently (see [ADD](#add)).
- After the check, `ap` opens the canonical path it checked, refusing
  symlinks along the way, and reads or shares it only through that open
  handle. If a symlink was swapped in after the check, the build or run
  fails instead of following it.

`~/` and relative guest paths resolve under `/home/agent`, the agent's home
directory. Guest paths are normalized before any check.

When `ADD` or `SHARE` has no destination, the guest path follows one
**mirror rule**.

| Host path | Guest path |
|---|---|
| `./fixtures/db.sqlite` | `~/fixtures/db.sqlite` |
| `.` | `~/<name of the Agentfile's directory>` |
| `~/notes` | `~/notes` |
| `/var/log/output.log` | `/var/log/output.log` |
| `../shared` | error: give an explicit destination |

Destination rules:

- Two destinations where one equals or contains the other are an error,
  whichever instructions they come from. <!-- waived: example -->For example,
  `ADD ./git` collides with `REPO`'s `~/git/<name>`.
- A destination that equals, contains, or is inside one of these reserved
  guest paths is an error.
  - System directories: `/bin`, `/boot`, `/dev`, `/etc`, `/lib*`, `/proc`,
    `/run`, `/sbin`, `/sys`, `/usr`
  - Harness configuration directories, such as `~/.claude` and
    `~/.codex`. <!-- waived: pointer -->Use `PLUGIN`, `SKILL`, `MCP`, `AUTH`,
    and `PERSIST` instead. <!-- waived: pointer -->
    [OpenCode](#guest-environment-under-opencode) and
    [Antigravity](#guest-environment-under-antigravity) reserve more.
  - The directory of the data that `MCP` and `PLUGIN` servers keep:
    `~/.local/share/ap`

### Variables

`$NAME` and `${NAME}` expand only in `ENV` values. They expand at run time,
from the host environment of the `ap` process that starts the run (see
[Agents calling agents](#agents-calling-agents)).

- `${NAME:-default}` uses `default` when `NAME` is unset or empty.
- An unset variable without a default makes the run fail, and the error
  names the variable.
- Quotes don't stop expansion. <!-- waived: example -->In
  `ENV GREETING "Hello, $USER"`, `$USER` expands.
- `\$` is a literal dollar sign.

Everywhere else, `$` is literal.

### Sources

`REPO`, `PLUGIN`, `SKILL`, and `MCP` take a source:

| Form | Example | Meaning |
|---|---|---|
| Shorthand | `anthropics/skills/skills/algorithmic-art@main` | A GitHub repository (`owner/repo`), with an optional subdirectory and an optional `@ref` |
| Forge URL | `https://github.com/anthropics/skills/tree/main/skills/algorithmic-art` | The page of a directory in a repository on GitHub, GitLab, or Forgejo, which Codeberg runs; the ref and subdirectory are read from the URL |
| Git URL | `https://codeberg.org/forgejo/forgejo` | A repository root at its default branch, with an optional `@ref` |
| Local path | `./my-plugin` | A directory on the host, captured at build time |

A ref in a shorthand or Git URL runs from the first `@` in the path to the
end, so it may contain `/`, as in `torvalds/linux@v6.12` or
`https://codeberg.org/forgejo/forgejo@release/v1`.

A forge URL has its forge's layout:

| Forge | Layout |
|---|---|
| GitHub | `https://github.com/<owner>/<repo>/tree/<ref>/<subdirectory>` |
| GitLab | `https://<host>/<group>/<project>/-/tree/<ref>/<subdirectory>`, where a group can be in other groups |
| Forgejo | `https://<host>/<owner>/<repo>/src/branch/<ref>/<subdirectory>`, where `branch`, `tag`, or `commit` says what the ref is |

- The subdirectory is optional.
- On any host but `github.com` and `www.github.com`, the layout says which
  forge a page is on. So a page on a GitLab or a Forgejo that you host, even
  under a path of its host, is read as one on `gitlab.com` or `codeberg.org`
  is.
- The first layout in the path is the page's, and an `@` in the path before
  it makes the URL a Git URL.
- The ref is one part of the path, so a `/` in it is written `%2F`, as in
  `/-/tree/release%2Fv1/docs`.
- The query and the fragment of a page, or of a repository's root on
  `github.com`, are ignored, such as GitLab's `?ref_type=heads`.
- `ap build` fetches a GitLab page's repository from its URL with `.git` at
  the end, because GitLab redirects the URL without it.
- Any other page on `github.com`, such as a file's, is an error. So is any
  other page with `/-/` in its path, which is GitLab's even when another
  layout comes after it.

Every ref resolves to a commit at build time and is recorded in the
lockfile. <!-- waived: advice -->A local path is useful when you develop a
plugin or skill and want to try it in a sandbox.

`ap build` captures a local path as [`ADD`](#add) captures a directory. In a
`REPO`, a local path is a git repository, and `ap build` clones a commit of
it instead (see [REPO](#repo)).

`ap build` fetches a remote source, which is any form but a local path,
with the `git` on your host. It allows `git` only the `https` and `ssh`
transports, and `git` checks nothing out and runs no hook.
As `git` fetches, it holds no object larger than 512 MiB in memory. A fetch
that would hold one fails with an error that names the source. `git`
resolves the objects it fetches one at a time, whatever your `git`
configuration says. Beside the one it resolves and its base, it keeps no
more than 96 MiB of them in memory.

`ap` keeps only the last 64 KiB of the messages that `git` writes, which can
hold text that the source sends, and an error shows no more of them than
that. When `git` lists more than 16 MiB of refs for a source, the build fails
with an error that says so.

`git` holds no more than 3 GiB of data in memory for a source, and neither
does any program that it starts. A source that needs more, such as one that
lists 100 million refs, fails with an error that says so.

A subdirectory that a remote source's commit doesn't have is an error that
names it. `ap build` does not fetch a remote source's submodules, so what it
installs has none of their files.

Past any of the limits below on a remote source, or on a local one for a `REPO`,
`ap build` fails with an error that names the source.

| Limit | Rule |
|---|---|
| 512 MiB per object or pack index | `ap build` reads none of the source's objects or pack indexes larger than 512 MiB |
| 512 MiB for pack indexes in all | Fails before `ap build` reads a pack index when the source's are larger than 512 MiB in all |
| 4 GiB in the layer | Fails when what the instruction installs would take more than 4 GiB in its layer, where each file, directory, and symlink, a clone's `.git` too, takes its size in whole blocks of 4 KiB, and at least one |
| 1 GiB of tree read, or 4 GiB for a `SKILL` | Fails when finding what to install would read more than 1 GiB, or 4 GiB for a `SKILL`, of the tree below the source's subdirectory, and of each plugin with a hook that it renders for Codex, where each entry it reads takes its path's length in whole blocks of 4 KiB, and at least one. `REPO` has no such limit |

`ap build` fetches each source without credentials first. A private source
then uses your own git credentials: your ssh-agent and the credential
helpers in your system and global git configuration. They are used on your
host, only during the build, and they never reach the guest. A source that
needs them is a [grant](#grants), because an Agentfile could otherwise copy
your private code into its agent. When the lockfile doesn't record that a
source needs them, `ap build` finds out only when its fetch without them
fails, and asks you for that grant then, before it uses them. The lockfile
records it, so a later build asks before it fetches. With your credentials,
`git` also reads the rest of your system and global configuration and your
`~/.netrc`, as it always does. With them, `git` follows no redirect, so they
reach only the host of the source you approved them for. With them, a source
whose server redirects fails with an error that says so. With them, `git`
downloads nothing from another host that the source names, whatever your
configuration says, so a source that leaves out objects for that host to
send fails. With them, a fetch fails with an error when the path of your
cache directory contains a `:`. With them, a credential helper finds git's
own programs on its `PATH`, and not where `git --exec-path` says. With them,
`ssh` signs in only with your ssh-agent, and reads none of your ssh
configuration. Without your credentials, `git` finds no Kerberos ticket, so a
fetch through a proxy that asks for one fails. On macOS, without them it also
finds no NTLM login that your Mac has stored. A fetch without them fails when
`ap` runs in a macOS sandbox that lets it reach those logins. Without them,
`git` finds no NTLM login in a file that `NTLM_USER_FILE` names, and with MIT
Kerberos 1.18 or later it loads no GSSAPI plugin, which could send one that
your host has stored.

## Grants

<!-- waived: term -->
Grants are what an Agentfile asks of your host. `ap` asks you to approve
them before it uses them.

| Grant | Comes from |
|---|---|
| Host paths outside the build context | Text paths, `ADD`, local sources, `SHARE` |
| Write access to host files | `SHARE` with `rw` |
| Host environment variables | `$NAME` in `ENV` values |
| Secrets, their bound hosts, and their visibility | `SECRET`, `SEAL`, `AUTH key`, `AUTH token` |
| Your git credentials, for sources that need them | `REPO`, `PLUGIN`, `SKILL`, `MCP` |
| Network policy | `NETWORK`, including the default |
| Other agents it may call | `POLICY`, including the default |

<!-- waived: pointer -->
[Harnesses](#harnesses) says what each harness does differently.

How approval works:

- On the first `ap build` of an Agentfile, `ap` lists its grants and asks
  you to approve them. The approval is stored with the Agentfile's
  canonical path, not with the agent's name, so another directory never
  inherits it.
- A later build that **widens** a grant asks again and shows what changed.
  It doesn't matter who edited the Agentfile, so a wider grant that arrives
  through `git pull` or `ap apply` is caught at your next
  build. A grant widens when the Agentfile asks for anything in the table, other
  than network policy, that the approval doesn't hold, such as a new path, write
  access to an approved one, or a secret that becomes
  `visible`. <!-- waived: intro -->These changes widen a grant too.
  - an approved path whose canonical location changed
  - moving a secret from `SECRET` to `SEAL`
  - changing `AUTH key` to `AUTH token`, or `AUTH token` to `AUTH key`
  - removing `AUTH key`, or changing it to `AUTH login`, because the agent can
    then send data to the key's hosts with a key it brought itself
  - changing `AGENT` so that `AUTH key` reads another variable, because the
    agent can then send data to the first key's hosts with a key it brought
    itself
  - any network change other than adding a `-` rule or removing a `+` rule
    outside the next two cases, including a change in the harness hosts that
    stay allowed under `NETWORK -`
  - removing a host's last URL rule, when the host stays allowed
  - removing a `+` rule with a narrower `-` rule under it, when a connection
    that the `+` rule covered stays allowed, and the proxy no longer decrypts
    it for a rule

  A build that only narrows grants does not ask, and neither does a change
  that touches no grant, such as a new `PLUGIN`.
- With `AUTH key`, the grants name the harness under `NETWORK +` too, because
  the harness decides which key `ap` reads.
- A later build that asks for `AUTH key` names the variable that it reads.
- Share sources resolve at run time, so they are checked again at every
  run. If a share now resolves somewhere you haven't approved, for example
  because `data` became a symlink to `~/.ssh`, the run asks again. What
  you approve then is added to the Agentfile's approval, so the next run
  doesn't ask.
- The build context is pinned. `ap build` records its canonical path, and
  a run with a relative `SHARE` fails if that path no longer canonicalizes
  to itself, for example because a directory in it became a
  symlink. <!-- waived: why -->Otherwise, an agent that can write to the
  directory above it could replace the build context with a link to `~`, and
  `SHARE .` would share your home without asking.
- Without a terminal, a build or run that needs approval fails, unless the run
  is a session, which asks its client (see [Questions](#questions)).
  `--approve=<file>`, on `ap build` and `ap run`, approves exactly the
  grants listed in `<file>`, in the format that `ap inspect --grants`
  prints, and fails if the Agentfile asks for more. <!-- waived: advice -->In
  CI, keep that file where the code under test can't change it.
- Approval prompts escape control characters and bidirectional overrides in
  paths, names, and hosts, so a grant shows as it is. Approval prompts also
  escape each character that you can't see: whitespace other than a space, the
  blank braille pattern, and what Unicode calls a format character or default
  ignorable, such as a zero width space. `ap` does the same with any name, path,
  host, or reason that it shows and that a source, an agent, or a guest chose,
  with any other text that a source names in a build's warnings and errors, with
  the reason that it gives a client for a session it refuses to start, and with
  what the processes behind a run's VM, network, and shares write to standard
  error. In `ap logs` and `ap trace`, a prompt and the agent's text escape only
  bidirectional overrides, and control characters and whitespace other than a
  space or a newline, so emoji show whole.
- Options you type on the command line (for example, `ap run --share .`)
  are already your decision and need no approval.
- Images that weren't built from a local Agentfile (pulled or exported)
  have no build context. They ask for approval on their first run, and the
  approval is stored with the image's digest. Every `SHARE` in such an image
  is a grant, approved by the path it resolves to, and a relative `SHARE`
  resolves against the directory you start them from. Persisted state lives
  in the local store under the image's digest, never under a local agent's
  name, so such an image never sees a local agent's sign-in. `ap reset` also
  takes a digest, so you can delete an old version's state.
- Such an image asks only for what its runs use, so its grants leave out
  what only its build read, such as an `ADD` source and your git
  credentials.
- An image's digest covers its layers, the instructions its Agentfile
  declared, whether each `SHARE` was a file or a directory, and the guest
  path of each `ADD`, `SHARE`, and `REPO`. The agent's name, and
  the directory it was built from, change nothing in the digest, unless a
  guest path has that directory's name (see [Paths](#paths)).
- Where `ap` names such an image or the agent of its run, as the question about
  its grants and `ap ps` do, it shows the digest.

## Build

`ap build [path]` reads the Agentfile in `path` (default: the current
directory) and writes an image into the local store.

- **Name.** The image is named after the Agentfile's directory.
  `ap build -t <name>` overrides it. A name is 1 to 63 lowercase letters,
  digits, and `-`, starting and ending with a letter or digit, so it is safe
  in git branch names (see [SHARE](#share)). A directory name that doesn't
  fit needs `-t`. The store remembers which directory each name was built
  from, and building a different directory under an existing name is an
  error. If you moved the directory, `ap build --replace` takes over the
  name and keeps the agent's persisted state, and history and pending
  changes for paths under the old directory move to the new one. If the
  agent already has history for the new path, or a run is active there,
  that history stays, and the old path keeps its own. If the new directory
  is under the old one, history and pending changes for paths already under
  the new one stay. Another agent's history and pending changes stay. When `ap`
  can't read the record of the agent that has the name, `ap build` is an error,
  and `ap build --replace` replaces the record. It then keeps the agent's
  persisted state, and moves no history or pending changes, because it can't
  tell which directory the agent was built from. It says so in a warning on
  standard error.
- **Layers.** The agent's lowest layers are those of its tier's OS image.
  `AGENT` produces one layer, and so does each `ADD`, `REPO`, `SKILL`,
  `PLUGIN`, and `MCP <source>`. `SYSTEM`, `PROMPT`, `MODEL`, `EFFORT`,
  `MODE`, and `COMPRESSION` produce no layer of their own. A harness or OS
  layer is keyed by its name and the digests of what `ap` downloads for it,
  and any other layer by the instruction, its arguments, and its resolved
  inputs: commit SHAs and file hashes. A final, small layer holds the harness
  configuration rendered from `SYSTEM`, `PROMPT`, and `MCP`, and from other
  instructions where the harness needs them, such as `MODE` for Claude Code
  and `PLUGIN` for Codex. Layers are independent, so a change rebuilds only
  the layers made from what changed, such as the configuration layer for a
  new `SYSTEM`, or that layer and the plugin's own for a new `PLUGIN` under
  Codex.
- **Store.** Layers are stored by the digest of their uncompressed content and
  shared across every agent in the store. A kernel, OS, or harness layer is
  downloaded once, however many agents use it. When the connection ends before a
  download is complete, or a server answers with status 618, which GitHub sends
  for a download link that has expired, `ap` starts the download over from its
  first URL and its first byte, at most 3 more times. If the last try fails too,
  the error is that try's, and says so when the link expired. When a connected
  server sends nothing for too long, the download fails, and the error says how
  long that was and names the URL `ap` asked for first. `ap rm` and rebuilds
  free a layer only when no agent or active run still needs it, and no
  repository an agent kept still depends on it (see [REPO](#repo)). `ap` checks
  a layer against its digest before the first run that needs it, and later runs
  don't check it again. `ap rm`, and a rebuild that changes the agent, also
  remove each agent's layer, or copy of one, that a killed `ap` left unfinished
  in the store. They also remove a kernel that a killed `ap` left unfinished
  there, and keep one that another `ap` is still downloading. When no other
  build is storing layers, they also free every other layer that nothing needs,
  such as one that a failed or killed build stored. While a run of an image with
  no local Agentfile starts, they free no layer, and a later `ap rm`, or a later
  rebuild that changes the agent, frees what they left. While the store has an
  agent's record that `ap` can't read, `ap rm` and a rebuild that changes the
  agent free no layer, because that agent may need it. They warn on standard
  error, and name each such agent. `ap build` also removes what a killed `ap
  build` left unfinished in the download cache, and keeps what another build is
  still fetching. The build goes on when it can't remove something there, and
  prints nothing about it. Only you can read a store that `ap` makes, because
  its directory has mode `0700`. `ap` makes each missing directory above it with
  that mode too, and a directory that is already there keeps its mode. `ap`
  makes the download cache's directory in the same way, so only you can read a
  cache that `ap` makes.
- **Lockfile.** `ap build` writes `Agentfile.lock` next to the Agentfile. It
  records the resolved harness version and digest, the OS image digest, the
  commit for every source, and the digest of every file `ap`
  downloads. <!-- waived: pointer -->[Compatibility](#compatibility) says how
  `ap` reads and writes its first line, `LOCK 1`, and what it refuses. A `LOCK`
  line is valid only as the first record and at most once, with a positive
  base-10 integer version without leading zeros. For each file that the harness
  is installed from, and for each layer of the OS image, the lockfile records a
  digest for x86_64 and one for arm64, whichever your host
  is. <!-- waived: summary -->So a lockfile that has both pins a build on Linux
  and on a Mac. `ap build` downloads the harness and the OS image for its own
  architecture only. The other architecture's digests are part of no layer's
  key. A lockfile that has a digest for only one architecture gets the other's
  at the next build, for the version it records, and keeps the one it has. When
  a build has no digest for its own architecture and can't get one, as when the
  harness's publisher has no file for it, the build fails, and says which file
  and which architecture. When that file is a layer of the OS image, and `ap`
  pins a version with a digest for that architecture, the error says to run
  `ap update`. When a build can't get the other architecture's digest, it goes
  on without it, and prints nothing about it. When the publisher has no file for
  the other architecture, the lockfile records `-` in place of its digest, and
  later builds on this architecture don't ask for it again. Apart from the
  harness's own program, a file that a release publishes for neither
  architecture, such as bubblewrap in an older Codex release, needs no digest. A
  lockfile that records no OS image for the agent's tier, because it is from
  before `ap` recorded one or because `OS` changed, gets the one that `ap` pins
  for that tier. A build refuses a lockfile that records an OS image older than
  the oldest one `ap` builds with, and says to run `ap update`. `ap build` and
  `ap update` refuse an `Agentfile.lock` that is, or links to, something other
  than a regular file. They also refuse an Agentfile or an `Agentfile.lock` over
  4 MiB. Unless it is killed, a build or an update that fails keeps the OS image
  that the lockfile recorded. When something else, such as a `git pull`, changes
  the lockfile after a build or an update wrote it, the build or update leaves
  that change in place if it fails. A build or an update
  that has something to record fails, and leaves the lockfile as it is, when the
  harness, the OS image, or the sources in it changed since the command read it,
  unless they are now what the command would write. Builds reuse locked
  resolutions; `ap update` resolves them again and rebuilds the agent. An
  `AGENT` that names an exact version keeps the digest the lockfile records for
  it. The `MODEL` line that a session adds (see [MODEL](#model)), such as
  `MODEL opus claude-opus-5-5`, holds the name that the Agentfile's `MODEL`
  gives, or `-` for an Agentfile with none, and then the model that the agent's
  harness reported. A lockfile holds one `MODEL` line at most, and a build
  records no model. The line is part of the key only of a layer that captures
  the lockfile, such as one from `ADD .`, so a build after a session adds it
  builds that layer again, and no other. A build keeps the line while its name
  is the one that the Agentfile's `MODEL` gives, or `-` for none, and while the
  lockfile's harness is the one that `AGENT` names, at any version. Otherwise,
  the build drops the line. A build that writes the lockfile keeps or drops a
  line that a session added meanwhile by the same rule. `ap update` drops it
  too, so the next session records the model again. A layer that captures the
  lockfile, such as one from `ADD .`, holds it as the build leaves it, so the
  next build with nothing changed builds no layer
  again. <!-- waived: advice -->Commit the lockfile for reproducible
  builds. <!-- waived: summary -->Apart from the model that a session records,
  the lockfile covers what `ap` installs at build time, not what the agent
  downloads while it runs.
- **No compiler.** `ap build` never invokes a compiler. An Agentfile with no
  remote source needs nothing beyond the `ap` binary to build (see [Host
  requirements](#host-requirements)).
- **Translation.** The harness adapter renders `SYSTEM`, `PLUGIN`, `SKILL`,
  and `MCP` into the harness's own files. Anything it cannot translate is a
  build warning. `ap build --strict` turns warnings into errors.
- **Paths in messages.** A build's warnings and errors escape what approval
  prompts escape in the paths of the Agentfile, its lockfile, and its
  directory, and quote such a path only where they list grants.
- **Lint.** `ap build` prints no finding of [ap lint](#ap-lint)'s rules.
- **Network hints.** `ap build` lists the hosts that plugins and MCP servers
  declare, such as a remote MCP server's URL. It prints the list on standard
  output, after a line for each layer, as a line for each host in alphabetical
  order, such as `host mcp.example.com`. For each one that the network policy
  would deny, the line suggests a host rule for that exact host, such as `host
  mcp.context7.com, which NETWORK denies. Allow it with NETWORK
  +mcp.context7.com`. `ap build` never adds rules itself. Where no rule for the
  host alone would allow it, such as under `NETWORK -mcp.context7.com`, its line
  says so. A host on the guest's own loopback, `localhost` or a loopback or
  unspecified address, gets no rule, because a connection to it never leaves the
  guest. A host that a variable stands for, as in
  `https://${MCP_HOST}/mcp`, isn't listed, because only a run knows it.
  Neither is the host of a server that the harness doesn't register, such
  as an `sse` server on Codex.

## Run

`ap run <agent> [-p <prompt>]` starts an agent in a new Linux microVM.

<!-- waived: pointer -->
[Harnesses](#harnesses) says what each harness does differently.

- **Name or path.** An argument that starts with `./`, `../`, `/`, or `~/`
  is a path to a directory with an Agentfile; `ap` rebuilds it if anything
  changed, then runs it. With a path, `ap run` takes `-t <name>`, like
  `ap build`. The rebuild prints nothing on standard output. Anything else
  is an agent name.
- **Run name.** Every run has a name of 8 characters from
  `0123456789abcdefghijklmnopqrstuvwxyz`, such as `k3x9q2mf`. `ap` picks the
  name at random, and picks again if the store already has a run with that
  name. A command that takes a run accepts a name of any length, so names
  can get longer later.
- **End.** A run that `ap run` started ends when that `ap run` exits, for
  any reason, including a closed terminal or a killed `ap run` process, and
  its VM stops with it.
- **Suspended.** While job control suspends `ap run`, the whole run is
  paused: the harness and its VM, its shares, and its network. While a run is
  suspended as it starts, `ap build`, `ap rm`, and `ap reset` of another
  agent don't wait for it.
- **Signals.** `SIGTERM`, `SIGINT`, `SIGQUIT`, or `SIGHUP` ends an interactive
  `ap run`, or an `ap attach` or `ap exec` that has put your terminal in raw
  mode, even while the terminal takes no output, and the terminal's modes are
  put back.
- **Time limit.** A run ends once it has run for 24 hours. Its `ap run` then
  exits with status 124. A suspension of more than two seconds doesn't count
  toward them.
- **Sleep.** When a Mac sleeps, its runs pause, and go on from where they were
  when it wakes. The time that a Mac sleeps doesn't count toward a run's 24
  hours. Within 5 seconds of when a Mac wakes, the guest's clock agrees with
  your host's again, to within a second. Time that `ap run` is suspended doesn't
  count toward the 5 seconds. `ap` doesn't keep a Mac awake.
- **Flags.** `ap run` takes `-p`/`--prompt`, `-i`, `-t`, `--share`,
  `--network`, `--resume`, `--gui`, `--record=<path>`, and
  `--approve=<file>`. Of these, only `-p`, `--share`, and `--network` change
  what the Agentfile says, and only for that run.
- **Headless or interactive.** A run is headless when it has a non-empty
  prompt, either `PROMPT` or `-p`/`--prompt` on the command line. A headless
  `ap run` streams the harness's output and exits with the harness's status. A
  run without a prompt opens the harness's interactive interface in your
  terminal. `ap run -i` forces interactive and submits the prompt as the first
  message.
- **Size.** The prompt from `-p`, the harness's arguments and environment, and
  the files that `ap` writes as a run starts take at most 60 KiB together. A
  run that needs more fails with status 125 before it starts, and the error
  gives the limit, and the size of a prompt from `-p`.
- **Exit status.** If `ap` fails before the harness starts, for example on
  a missing secret or a refused approval, it exits with status 125.
- **Agentfile edition.** A built agent records the Agentfile edition it was
  built with, defaulting to edition 1 for records built before editions were
  recorded. `ap run` interprets stored declarations under that edition and
  refuses an unsupported edition with status 125 before resolving secrets or
  starting a VM, naming the agent and `ap`'s version and telling you to
  rebuild or use a compatible `ap`.
- **Working directory.** The harness starts in the first of these that
  applies.
  1. the share from `ap run --share`
  2. the [`WORKDIR`](#workdir)
  3. the Agentfile's only directory `SHARE` or `REPO`
  4. `/home/agent`

  <!-- waived: vendor -->
  Harnesses read project instructions and settings from their working
  directory.
- **Ephemeral.** Every run starts from the image with an empty writable
  overlay, and the overlay is discarded when the run ends. Four things
  outlast it: the state that `AUTH login` and `PERSIST` keep (see
  [PERSIST](#persist)), unapplied copy-on-write changes in shares (see
  [SHARE](#share)), the run's log (see [`ap logs`](#ap-logs)), and its
  transcript (see [`ap trace`](#ap-trace)).
- **Confined.** While a guest runs, the process on your host that runs its VM
  can't start a process or a program, open a file, connect to the network, or
  listen on it.
- **User.** The agent runs as the non-root user `agent`, with
  `HOME=/home/agent`. Everything the image puts in `/home/agent` belongs to
  `agent`.
- **Memory.** Every run's VM boots with 512 MiB of memory. Files the agent
  writes outside its shares and its persisted state, `/tmp` included, are
  kept in that memory, and together they can take up to 256 MiB of it. A
  write past that fails with a `No space left on device` error. The guest
  mounts `/dev/shm` for POSIX shared memory and named semaphores, sharing
  that 256 MiB limit. In the `desktop` tier, the VM's memory grows when the
  desktop starts, and not before.
- **Clock.** When a run starts, the guest's clock agrees with your host's,
  to within a second.
- **Updates.** The harness version changes only through the Agentfile and the
  lockfile.
- **Sign-in.** When the guest asks to open a URL, `ap run` asks you first. The
  harness asks through `xdg-open`, which `ap` puts first on its `PATH` and names
  in `BROWSER`. `ap run` asks only for a URL that starts with `https://` and a
  host, names no user before the host, and has no character that RFC 3986
  doesn't allow, such as a space, a control character, or a backslash. It
  refuses any other URL without asking. The question shows the URL escaped as
  approval prompts are (see [Grants](#grants)), on one line at the bottom of
  your terminal, and no is the default. The question is white on black, in exact
  colors that output from the guest can't change, and in your terminal's primary
  font, whatever font the guest selected. It shows at once, even when the guest
  has begun a synchronized update or hasn't finished a string sequence, such as
  an OSC. What the guest then sends of a sequence that the question ended shows
  as text. `ap` doesn't select the guest's font again after the question. The
  question makes its lines single-width and single-height, even when the guest
  made them double, and they stay so after it. The question turns off any left
  and right margins that the guest set, and they stay off after it. The first
  key you type answers it, and reaches nothing else. While it is open, the
  harness's output waits, so that nothing draws over the question. Past 1 MiB of
  it, the question closes as a no. What your terminal sends on its own, such as
  the reply to a guest's query or a report of the focus or the mouse, doesn't
  answer the question, and is dropped while it is open. What you type in the
  form of one, such as F3 with a modifier on some terminals, counts as one. When
  the harness makes your terminal send keys as sequences of the kitty keyboard
  protocol or modifyOtherKeys, `y` and `Y` still say yes, and `y` with Ctrl or
  Alt still says no. Neither the release or repeat of a key that such a sequence
  reports, nor a modifier or a lock key pressed alone, answers the question. One
  question is open at a time, and a request that arrives while one is open is
  dropped. A program in the guest that starts to ask to open a URL, and hasn't
  finished asking 5 seconds later, is refused, so it blocks other requests to
  open one for 5 seconds at most. On yes, `ap` starts your host's opener,
  `xdg-open` on Linux, with the URL as its one argument and no shell. On macOS,
  the opener is `open`. `ap run` opens nothing when it has no terminal, or when
  the run is headless, because then it reads none of your
  keys. <!-- waived: vendor -->Sign-in pages often redirect to a local callback
  (`http://localhost:<port>` or `http://127.0.0.1:<port>`). When the URL names
  such a callback as its `redirect_uri`, as the harness's own sign-in page and
  an MCP server's OAuth page do, `ap` binds that callback port on the host's
  `127.0.0.1` and forwards one connection into the guest, or gives up after five
  minutes. It relays that connection without parsing it, so the guest sees
  whatever the browser sends, which can include cookies your browser holds for
  other apps on `localhost`. The guest chooses the port, through the URL. When
  another program on your host holds that port, `ap` forwards nothing, and opens
  the page all the same. This needs no grant, because it happens only for a page
  you confirmed, and only once.
- **Terminal output.** Bytes from the guest are filtered before they reach
  your terminal. Escape sequences that write or read your clipboard (OSC
  52), or that make your terminal reply with text the guest chose, such as
  a window title report, are removed. Commands for kitty (DCS sequences
  whose final byte is `@`) are removed too, because kitty's remote control
  can run programs on your machine. The sequences that set or reset the Linux
  console's palette (OSC P with up to seven hexadecimal digits after it, and
  OSC R) are removed, with any control characters inside them, because they
  could hide the question about a URL, and what follows them still passes. An
  OSC with nothing but control characters before its BEL is removed too,
  because that console reads on past the BEL. Queries that only report your
  terminal's own state, such as cursor position and colors, pass through,
  because full-screen interfaces wait for the answers. A UTF-8 character that
  another byte cuts short becomes U+FFFD, the replacement character, which is
  what your terminal would show for it. Any other byte that can't be part of a
  character where it stands becomes U+FFFD too, unless it is an 8-bit control
  (0x80 to 0x9F), because kitty 0.32 and older drop such a byte and join what
  is on each side of it. A UTF-8 character from U+0080 to U+009F that passes
  is written in its 7-bit form, such as `ESC [` for U+009B, because Tera Term
  reads U+009B as ESC and U+0085 as ENQ, which could hide a sequence that this
  filter would remove. An ESC before a character past ASCII is removed, with
  any control characters between them, because kitty 0.32 and older can skip
  those characters and join the ESC to what follows them. Any `ESC %` sequence
  except `ESC % G`, which selects UTF-8, is removed, with any control characters
  inside it, because some of these sequences switch your terminal to an encoding
  in which part of a character starts a sequence. Any OSC 701 is removed too,
  except the query `701;?` that BEL or `ESC \` ends, because the locale it sets
  can switch your terminal to such an encoding. Any OSC 50 is removed too,
  except the query `50;?` that BEL or `ESC \` ends, because the font it sets on
  xterm could make the question about a URL unreadable. Any OSC 710 is removed
  too, except the query `710;?` that BEL or `ESC \` ends, because the font it
  sets on rxvt-unicode could make that question unreadable. Any OSC 7770 or
  7777 is removed too, except the queries `7770;?` and `7777;?` that BEL or
  `ESC \` ends, because the font size it sets on mintty could make that question
  unreadable. Any OSC 60 is removed too, except the query that BEL or `ESC \`
  ends right after the `60`, because the font and size it sets on Contour could
  make that question unreadable. An OSC that starts with a character past ASCII
  is removed too, because Contour can read that character as the OSC's number,
  such as 60. Any OSC 720 or 721 is removed too, because the scrolling it does
  on rxvt-unicode could move that question out of view. Any OSC from 5379 to
  5383 is removed too, because mlterm takes its own commands from them, such as
  one that scrolls that question out of view. DECDMAC is removed too, because
  the macro it defines can hold any sequence in hexadecimal, such as one of
  those commands, for your terminal to read later. Any DCS whose final byte
  is `|` is removed too, because as DECUDK it gives a function key, such as F6,
  text that would be typed at your shell if you press that key after the run.
  Any `DCS $ p` is removed too, whatever its parameters, because the profile
  that it selects on Contour could make that question unreadable, or give the
  guest more permissions. Any `CSI ? h` that sets
  mode 38, alone or with other modes, is removed too, because the Tektronix mode
  it starts on xterm and mintty could make that question unreadable. A
  `CSI ? h` with more than 16 modes is removed too, because a terminal can read
  the last ones together as mode 38. RS (0x1E) is removed, because the Tektronix
  window that a guest can open on Tera Term can ignore everything after it, that
  question included.
  SYN (0x16) is removed, because after one in a title, rxvt-unicode reads a
  single byte, so part of a character there could end the title and start a
  sequence that this filter would remove.
  `CSI ? 1010 h` and `CSI ? 1010 l`, which set whether output takes your
  terminal back to the bottom, pass, because neither scrolls it, so that
  question can be out of view after you scroll up. ENQ (0x05),
  `CSI 1337 n`, `DCS 1000 p`, and `DCS 2000 p` are removed, because some
  terminals, such as PuTTY and iTerm2, reply to them with text that looks
  typed, which could answer that question. `ESC SP G` and DECSCL are removed,
  because the 8-bit controls that they make your terminal send could hide a
  reply from `ap`, which could then answer that question. Any OSC 21 is removed
  too, because kitty 0.48.2 and older can answer it with text that the guest
  chose, such as a command for your shell. A title report (`CSI 20 t` or
  `CSI 21 t`) is removed too if two or more bytes from 0x20 to 0x2F come before
  its `t`, because Contour reads it as one without them. Any OSC 20 is removed
  too, because mlterm and rxvt-unicode take a background picture from it, and
  would open the file or pipe that it names on your machine. Any CSI that ends
  in `i` is removed too, because it can save your screen to a new file on mlterm
  and xterm, and can make rxvt-unicode send that question to a print command
  instead of showing it. `ESC }` is removed, and the text after it passes,
  because Terminology takes that text as a command, such as one that opens a
  file that the guest names on your machine, or saves a new setting.
  An image for kitty (an APC that
  starts with `G`) is removed if its `t` key has any value but `d`, because
  your terminal would open the file or shared memory that the image names on
  your machine, and could delete it. An image is removed too if a key isn't one
  letter with a value of letters, digits, or minus signs, if it holds a
  character past ASCII, or if anything but `ESC \` ends it, because terminals
  differ on how to read those. An image reaches your terminal only once it is
  whole, so that no other output can change it, and one longer than 1 MiB is
  removed. Any other APC is removed, and so is any SOS or PM, because Ghostty
  can find an image in one. An image for iTerm2 (`OSC 1337 ; File=`) is removed
  if `name=` comes before its data, because mlterm would write the image over
  its own configuration file of that name on your machine, and then delete that
  file. Such an image is removed too if the `:` before its data isn't within the
  first 256 bytes of the sequence, because a name could still follow. A DCS,
  such as a Sixel image, reaches your terminal only once it is whole too, and
  one longer than 16 MiB is removed. A DCS that
  holds a character past ASCII is removed, because WezTerm and Ghostty can read
  one byte of that character as the start of a sequence. A DCS is removed too if
  anything but `ESC \` ends it, because terminals differ on what else does. An
  ESC with any bytes from 0x20 to 0x2F after it, such as `ESC (`, reaches your
  terminal only with the byte that ends the sequence, and is removed if a
  character past ASCII comes first, because WezTerm and Ghostty read that
  character a byte at a time too.
- **Blocked hosts.** When a run ends, `ap` prints the hosts that `NETWORK`
  blocked and the rule that would allow each one, on standard error. On a
  terminal, it first ends any sequence that the guest left open, such as a
  title, and resets the text's color and style. It also resets the scroll
  region, turns on autowrap, and clears the screen after the cursor, and the
  list is white on black, in exact colors that the guest can't change. It turns
  left and right margins off too. It never asks during the run, and it never
  adds a rule itself. It lists each host once, and at most 100 hosts, and then
  says that it left others out. It leaves out what a host's URL rules refuse
  because it isn't HTTP, UDP included. It leaves out a connection to a name that
  gets no address. It leaves out a connection to an address in the resolver's
  pool that no name has. Where no rule for a host alone would allow what it
  blocked, such as a request that a `-` URL rule denies, it says so. Where a
  host or URL rule, or a harness host, would allow a connection to cloud
  metadata or a local address that the default `-` denies, it gives the same
  reason as `ap logs`, cloud metadata or a local address.
- **Desktop.** With `OS desktop`, `ap run --gui <agent>` opens the agent's
  desktop in a native window. On Linux, the window needs a Wayland session, and
  `ap` draws it through Wayland alone. On a session with no Wayland socket,
  `--gui` fails with status 125 before the run starts, and says that it needs
  one. With any tier but `desktop`, `--gui` and `--record=<path>` fail with
  status 125 before the run starts, and name the agent's tier. If the window
  can't open, `ap` says why, and the run goes on without it. The window's title
  is the agent's name and the run's name, as in `try-context7 k3x9q2mf`, and
  nothing the guest chose. The window scales the screen to its own size. Your
  pointer and keys in the window reach the desktop, which uses your keyboard
  layout. While the guest takes no input, what you do in the window waits for
  it, and once too much waits, `ap` leaves out places that your pointer passed,
  and then new presses and scrolling, but never a release or your pointer's last
  place. If your layout's keymap is larger than 256 KiB, `ap` says so, and the
  desktop uses its default layout. On Linux, the desktop's Num Lock and Caps
  Lock become as they are in your session when the window gets your keyboard,
  and when you click in it or either changes while it has your keyboard. On a
  Mac, a key types in the desktop what it types in the keyboard layout that you
  selected, or in the one that your input method uses, alone or with Shift, the
  right Option key, or both. There, the right Option key is AltGr, the left one
  is Alt, Command is Super, Clear is Num Lock, and Help is Insert. A key has the
  position in the desktop that it has on your keyboard. While you hold Command,
  the desktop hears each key but a modifier released at once, because macOS
  doesn't say when you release it. A dead key stays dead if XKB has a dead key
  for the accent that it adds to letters, and any other types what it types
  before a space. If it adds more than one accent, it is the one that most
  letters get, or the first in Unicode of those that as many get. A key that
  types more than one character at once types nothing. If macOS doesn't say what
  the keys of your layout type, `ap` says so, and the desktop uses its default
  layout. `ap` draws no title bar of its own, so where your desktop draws none,
  the window has none. Closing the window leaves the run running, and the run's
  end closes the window. Nothing is copied between your clipboard and the
  guest's.
- **Recording.** With `OS desktop`, `ap run --record=<path> <agent>` records the
  agent's desktop to `<path>` as AV1 video in a WebM container. `ap` reads the
  guest's framebuffer and encodes the video on your host, outside the guest.
  `<path>` resolves against your current directory, with no `~` expansion. An
  empty `<path>`, or a second `--record=<path>`, is bad usage. If `<path>`
  already exists, including as a symlink, or can't be created, `--record=<path>`
  fails with status 125 before the run starts. Recording starts when the desktop
  starts, and not before, so `--record=<path>` alone doesn't start the desktop.
  If the desktop never starts during the run, no file is left at `<path>`. If
  the compositor ends and starts again during the run, recording continues in
  the same file, and its clock runs through the gap. A recording shows what
  changes on the screen at its time from the start of the recording. When the
  screen settles (see [OS](#os)), a recording writes at most one higher-quality
  frame for what changed, and writes no more until the screen changes again. A
  recording's first frame is a keyframe, and so is the next frame, at that
  higher quality, once 10 seconds have passed since its last keyframe, apart
  from the one that it ends with. Unless something cuts a recording short, such
  as a signal or a full disk, its video lasts until it stops, even when the
  screen settled long before, and a player can seek in it without decoding it
  from the start. `--record=<path>` works on headless and interactive runs, with
  or without `--gui`, and needs no Wayland session on your host. A recording
  holds at most 256 MiB, and `ap` writes no frame that would take it past that,
  keeping what it recorded while the run goes on. If a recording stops before
  the run ends, because it holds 256 MiB or can't be written, `ap` says why, and
  the run goes on. Once recording has started, ending the run, including with
  `ap stop` or a signal, leaves a valid WebM video at `<path>` up to the last
  completed frame.

## Commands

<!-- waived: intro -->
This section lists every `ap` command. <!-- waived: intro -->Where another
section specifies a command, its entry points there.

Where a command takes `[dir]`, it defaults to the current directory.

Unless this file gives another status, a command that succeeds exits with
status 0. One that fails says why on standard error, and exits with status 125
if it is `ap run`, `ap attach`, `ap exec`, `ap acp`, `ap api`, `ap mcp`,
`ap boot`, or `ap inspect --network`, and with status 1 if it is any other.

On bad usage, such as an argument that a command doesn't take, `ap` prints its
usage, or what is wrong, on standard error, and exits with status 2.

A command fails when the agent or the run that it acts on doesn't exist.
`ap acp` and `ap mcp` do so before they read a message. `ap attach`, `ap exec`,
and `ap mcp` do the same for a run that has finished. `ap logs` does the same
for a log that was deleted, and `ap trace` for a transcript that was deleted.

If `ap ls`, `ap inspect`, `ap logs`, `ap ps`, `ap secret`, or `ap --version`
can't write its standard output, or `ap logs` its standard error, it says so on
standard error and exits with status 1, or 125 for `ap inspect --network`. If
what reads that output goes away, as `head` does once it has its lines, the
command says nothing about it and exits as if it had written it all.

`ap build`, `ap update`, and `ap lint --cost` do the same for their standard
output, and exit with status 1 if they can't write it. `ap build` and
`ap update` keep the agent that they built, and its `Agentfile.lock`, all the
same.

If what reads the standard output or standard error of `ap attach` or `ap exec`
goes away, the command exits with status 141 when the run, or the command that
`ap exec` runs, next writes there.

`ap acp` and `ap mcp` read and write one JSON-RPC message per line, in UTF-8, as
their protocol's transport on standard input and output says, and write nothing
else to standard output. They write their own messages, such as a warning, to
standard error.

### ap init

`ap init [dir]` writes an Agentfile into `dir`. Its lines include
[`AUTH login`](#auth), [`NETWORK -`](#network), and [`POLICY -`](#policy).
The first line is `AGENT claude:latest`.

`ap init` makes `dir`, and each missing directory above it. If `dir` already
holds an `Agentfile`, even one that is a symlink, `ap init` fails and leaves it
as it is.

### ap build

<!-- waived: pointer -->
[Build](#build) specifies `ap build`. `ap build --exe` exports an agent as a
standalone executable.

- **Path.** `ap build --exe` builds the agent as `ap build` does, and then
  writes the executable to your current directory, under the agent's name.
  `--exe=<path>` writes it to `<path>` instead, which resolves against your
  current directory, with no `~` expansion. An empty `<path>`, or a second
  `--exe`, is bad usage. An executable that an earlier `ap build --exe` wrote
  there is replaced. If anything else is there, including a directory or a
  symlink, the build fails and changes nothing. A build that fails or is
  killed leaves what was there, and a killed one can leave an unfinished
  file beside it, whose name starts with a dot. When only the export fails,
  the agent stays built.
- **Digest.** On success, `ap build --exe` prints `image <digest>` on
  standard output, with the image's digest as 64 lowercase hexadecimal
  digits.
- **Host.** The executable is for the kind of host that wrote it, with the
  same operating system and CPU architecture. It needs no `ap` and no local
  store on the machine that runs it. It downloads no layer but a proprietary
  one that it leaves out (see [AGENT](#agent)), and a run fails if that
  layer doesn't match its digest in the image.
- **Options.** The executable runs its image as `ap run` runs an agent. It
  takes the options that `ap run` takes with an agent's name, and any other
  argument is bad usage. When an executable that was cut short still
  starts, or its run reads a part that was changed, the run fails with exit
  status 125, and says that the export is damaged.
- **What it keeps.** The executable keeps its approval, its persisted state,
  its runs' logs, transcripts, and pending changes, and an uncompressed copy
  of each layer in the local store, and makes the store if there is none.
  The local store is `$XDG_DATA_HOME/ap`, or `~/.local/share/ap` when that
  variable isn't an absolute path. Once its run ends, the executable leaves
  no file outside the local store, apart from what the run wrote to a share
  or a recording.
- **Deleting it.** On a machine with no `ap`, `chmod -R u+rwX` and then
  `rm -rf` on the local store, while no exported agent runs, delete what
  every exported agent kept there.
- **On a Mac.** The executable's signature is ad hoc. macOS refuses to start
  a copy with a quarantine mark, such as one that a browser downloaded, and
  the copy starts once `xattr -d com.apple.quarantine <file>` clears the
  mark.

### ap update

<!-- waived: pointer -->
[Build](#build) specifies `ap update`.

`ap update [dir]` updates the agent whose Agentfile is in `dir`, and rewrites
`Agentfile.lock` there. `ap update` takes `-t <name>`, `--strict`, `--replace`,
and `--approve=<file>`, as `ap build` does.

### ap fmt

`ap fmt [dir]` rewrites the Agentfile in `dir` in place. `ap fmt --check`
writes nothing, and exits 1 if the file would change.

Formatting makes these changes:

- Instruction names become uppercase.
- One space separates an instruction from its arguments.
- Trailing whitespace is removed outside fenced blocks.
- Line endings become LF, and the file ends with exactly one newline.
- Outside fenced blocks, a run of blank lines becomes one, and blank lines at
  the start of the file are removed.
- A byte order mark at the start of the file is removed.
- The end-of-line fence form becomes the next-line form, as
  [Text values](#text-values) says.

`ap fmt` never changes an argument, a quote, a text value, the content of a
fenced block, a comment's text, or the order of lines. A file with errors
isn't changed: `ap fmt` prints the errors and exits 1. `ap fmt` reads no file
but the Agentfile, so it reports no error that depends on another file.
Formatting a formatted file changes nothing. Errors from `ap fmt` escape
control characters and bidirectional overrides in text that the Agentfile
names, as approval prompts do. `ap fmt`, `ap lint`, and `ap check` escape the
same characters in the Agentfile's path, and in the directory that you name.

### ap lint

`ap lint [--strict] [--cost] [dir]` reads the Agentfile in `dir`, its
instructions, and its extensions, without building the agent, and flags what
wastes the agent's context or contradicts itself.

```
$ ap lint
Agentfile:3: warning: duplicate-text: lines 40 to 52 of ./system.md repeat lines 8 to 20
Agentfile:3: warning: system-size: SYSTEM has 412 lines, over 200
Agentfile:9: warning: rule-conflict: line 31 of skill style contradicts line 14 of ./system.md
Agentfile:9: warning: trigger-overlap: skills pdf and pdf-forms share 14 of 17 words
Agentfile:10: warning: skill-size: skill report has 731 lines, over 500
$ echo $?
0
```

How it prints what it finds:

- A finding is an error or a warning, on one line of standard error. A
  warning reads `<file>:<line>: warning: <message>`, and an error about a
  line reads `<file>:<line>: <message>`, as `ap build` prints them.
- `<file>` is the Agentfile, as `ap fmt` shows its path. `<line>` is the
  line of the instruction that brought in what the finding is about.
- A rule's message names what its finding is about: the `SYSTEM` text, a
  skill, or lines of a file, such as a `SYSTEM` file.
- A message names a plugin's skill as the harness shows it, such as
  `tools:deploy`.
- A finding about two things has the line of the later one, and its message
  names the other.
- Every finding of a rule is a warning, and its message starts with the
  rule's name and a colon.
- A message holds names, line numbers, and counts, and never quotes a
  file's text. It escapes control characters and bidirectional overrides in
  a name that a source chose, as approval prompts do.
- Findings come in the order of their lines, then of their messages, so two
  runs print the same bytes.
- Without `--cost`, `ap lint` prints only its findings.
- `ap lint` exits 0 when it found no error, and 1 when it found one, so
  warnings alone leave it at 0.
- `ap lint --strict` prints the same lines, and exits 1 when it printed any.
- `ap lint` prints an error only when the error stops it from reading what a
  rule needs. It prints an error in the Agentfile as `ap fmt` prints it, and
  one in an extension's file, such as a `SKILL.md` that breaks its format,
  as `ap build` words it.
- A missing Agentfile, or one that `ap fmt` can't read because of an error
  in it, gets what `ap fmt` prints for it, and `ap lint` exits 1 without
  running a rule.
- `ap lint` prints none of `ap build`'s warnings, and no rule flags what
  `ap build` reports, such as a name used twice, or a component that the
  harness doesn't take.

What it reads:

- `ap lint` reads the Agentfile and `Agentfile.lock`, each `SYSTEM` and
  `PROMPT` value and the file that a bare path names, and each `SKILL`,
  `PLUGIN`, and `MCP` source, as `ap build` reads them.
- It reads a remote source at the commit that `Agentfile.lock` records, from
  the download cache, where `ap build` keeps what it fetched.
- It reads a host path outside the build context only when the Agentfile's
  stored approval covers it, and a source that needs your git credentials
  only when that approval covers them.
- A rule that depends on the harness's version uses the version that
  `Agentfile.lock` records, or with no lockfile, the version that `AGENT`
  names when that is exact.
- It never asks for approval, fetches, resolves a ref, starts `git` or a VM,
  or connects to a host.
- It reads no secret's value, no credential that `AUTH` reads, and no host
  variable that an `ENV` value reads.
- It writes nothing, so the directory, `Agentfile.lock`, the store, and the
  download cache stay as they were.
- It reads each file only up to 1 MiB.

When a file is past that size:

| File | Result |
|---|---|
| A `SYSTEM` file | One finding of `system-size`, which says that the file is past the size, and no other rule reads the `SYSTEM` text |
| A `SKILL.md` | One finding of `skill-size`, which says that the file is past the size, and no other rule reads that skill |
| Any other file | A `not checked` warning |

- A skill that the harness never loads because its `SKILL.md` is too long gets
  no finding, even past that size, because `ap build` reports it.

What it can't read:

- What `ap lint` can't read as above gets a warning whose message starts
  with `not checked:` and says why.
- A rule that needs the harness's version gets one when neither the
  lockfile nor `AGENT` gives an exact version.
- A `not checked` warning names `ap build` when a build would supply what
  is missing.
- One thing gets one `not checked` warning, however many rules needed it.

Its rules:

| Rule | It flags | Source of its limit |
|---|---|---|
| `system-size` | The `SYSTEM` text, as the adapter writes it, has more than 200 lines | [Claude Code's page on memory](https://code.claude.com/docs/en/memory): "target under 200 lines per CLAUDE.md file" |
| `system-unread` | The `SYSTEM` text, as the adapter writes it, is longer than the harness reads | The harness's publisher |
| `skill-size` | A skill's `SKILL.md` has more than 500 lines | [The Agent Skills specification](https://agentskills.io/specification): "Keep your main `SKILL.md` under 500 lines" |
| `duplicate-text` | A paragraph of 20 words or more is twice in the `SYSTEM` text and the skills' bodies | Ours |
| `trigger-overlap` | Two skills' descriptions share two thirds or more of their words | Ours |
| `rule-conflict` | Two lines contradict each other | No limit |

- `system-size` and `system-unread` have the line of the first
  `SYSTEM`. <!-- waived: pointer -->Each harness's limit for `system-unread`
  is in [ap lint across harnesses](#ap-lint-across-harnesses).
- `duplicate-text` and `rule-conflict` read the `SYSTEM` text and the body
  of each skill that the harness takes, because those can be in one context
  together.
- For `duplicate-text`, a paragraph is a run of lines that aren't blank, and
  a word is a run of characters between whitespace. Two paragraphs are the
  same when they have the same words in the same order, however their lines
  wrap.
- A line is negative when its first words are `never`, `do not`, `don't`,
  or `must not`. A negative line contradicts another line when the rest of it
  is that line, or that line without a leading `always`, `must`, or `do`.
- `rule-conflict` compares lines in lowercase, without list markers and end
  punctuation, and outside code fences, so `Never use tabs.` contradicts
  `Always use tabs.` and `- Use tabs`.
- `trigger-overlap` compares the descriptions of every two skills that the
  harness takes, because a harness picks a skill by its description.
- For `trigger-overlap`, a word is a run of letters and digits, in
  lowercase, and each word counts once. The share is the number of words
  that both descriptions have, divided by the number that either has.
- `trigger-overlap` flags a skill at most once, and names the first skill
  before it, by line and then by name, that it overlaps. Past 1,000 skills,
  it compares only the first 1,000, by line and then by name, and one more
  finding names the first skill that it leaves out.

**Cost.** `ap lint --cost` prints no rule's finding. In their place, it
prints a table on standard output of what each part of the agent adds to
its context, in tokens.

```
$ ap lint --cost
START  ON USE  LINE  WHAT
 5210       -     3  SYSTEM
   88    2140     9  skill pdf
   95    1730     9  skill pdf-forms
    -       -    11  MCP github, tools not counted
  640       -     -  ap's own tools
 6033                total at start, estimated, without the harness's own prompt and tools
```

- The table's first column, `START`, is what the harness loads when a session
  begins, and its second, `ON USE`, is what it loads only when the agent uses
  the part. Then come `LINE`, the line of the part's instruction, or for the
  `SYSTEM` text, of the first `SYSTEM`, and `WHAT`, which names the part.
- The table has a row for each part that the harness takes, in the order of
  their lines, then of their names: the `SYSTEM` text, a `PROMPT`, each
  skill, command, and subagent, and each MCP server.
- An MCP server's row counts nothing, and says that its tools aren't
  counted, because a server lists its tools only when it runs.
- After the parts comes a row for the tools of `ap`'s own server. It counts
  the tools that the server offers this agent, and is missing when the
  server offers none (see [MCP](#mcp)).
- The last row is the total of `START`. It says that the counts are
  estimates, and that they leave out the harness's own prompt and tools.
- A cell with nothing to show holds `-`, except in the last row, which holds
  only the total and its note.
- A part with a file past the size that `ap lint` reads has a row that says
  so, with `-` for its counts.
- A source that is not checked has a row that says so, beside its
  `not checked` warning.
- A text's token count is its byte length divided by 4, rounded up.
- `--cost` with `--strict` is bad usage.

### ap check

`ap check [--strict] [dir]` checks the agent in `dir` in one pass, without
building it, and changes nothing.

```
$ ap check
ap: Agentfile isn't formatted
Agentfile:3: warning: system-size: SYSTEM has 412 lines, over 200
Agentfile:9: warning: ./skills/deploy/SKILL.md allows mcp__github__create_issue, and no server github is registered
Agentfile:12: warning: MCP server search: NETWORK -mcp.example.com denies its URL
$ echo $?
1
```

It runs three parts, in this order:

1. **Format.** What `ap fmt --check` finds, printed as `ap fmt --check`
   prints it.
2. **Lint.** What `ap lint` finds.
3. **Contract.** Each error and warning that `ap build` gives for the
   Agentfile, its lockfile, and the files its lines name, in the same words,
   found without building, for what `ap check` can read. None is about the
   store, a download, an approval, or a secret's value, which `ap build`
   reads for a `SEAL`.

- Except as this section says, `ap check` does as [ap lint](#ap-lint) does:
  what it reads and can't read, how it prints and orders what a part finds,
  when it exits 1, and what `dir`, `--strict`, and a missing or unreadable
  Agentfile do.
- `ap check` runs every part, whatever an earlier part found, unless the
  Agentfile is missing or past the size that `ap lint` reads, or `ap fmt`
  can't read it.
- It prints each finding once, in the first part that finds it.
- The format part's finding is an error.
- It also checks each `ADD` and `SHARE` path as `ap build` does. One outside
  the build context that the stored approval doesn't cover gets a
  `not checked` warning in place of what `ap build` says about it.
- A file past the size that `ap lint` reads gets what `ap lint` gives it, and
  no contract finding, except `ap build`'s warning of a skill that the harness
  never loads because its `SKILL.md` is too long.
- It never does what `ap lint` never does, and never reads what `ap lint`
  never reads, such as a secret's value.

### ap ls

`ap ls` lists the built agents. It prints one line for each, in the order of
their names, with the agent's name, a space, and the directory that it was built
from. In a directory, it writes a backslash as `\\`, and escapes what approval
prompts escape in a path. Then, if the directory holds a space or a double
quote, it writes the result as a quoted [argument](#arguments). If a stored
agent record is unreadable or uses an unsupported Agentfile edition, `ap ls` and
`_ap/agents` (see [Messages](#messages)) skip it, warn on standard error, and
still list the remaining readable agents.

### ap inspect

`ap inspect <agent>` shows an agent's layers and its approved grants: shares,
host environment variables, secrets, git credentials, network policy, and the
agents it may call. <!-- waived: pointer -->[Grants](#grants) specifies
`ap inspect --grants`.

`ap inspect <agent> --network=<destination>` says whether the agent may reach
a destination, without a run:

```
$ ap inspect myagent --network=https://gist.github.com/x
- https://gist.github.com/x  NETWORK -gist.github.com
```

- It prints one line: `+` or `-`, the destination as you wrote it, and the
  rule that decides, named as `ap logs` names it for a network decision.
- It exits 0 for `+` and 1 for `-`.
- A destination is written as a `NETWORK` rule writes one, without the sign:
  a URL, a host, a host with a port, or an address with or without a port.
- A destination with a sign is bad usage, and the message says that
  `ap run --network` is where a rule goes.
- A destination it can't read is bad usage, and so is `--network` with
  `--grants`.
- It decides from the agent's approved rules and its harness's hosts, as a
  run with no `--network` flag does.
- It starts no VM, resolves no name, and connects nowhere.
- A destination without a port meets only the rules for every port. A URL
  without a port has its scheme's port.
- For a name, it gives the decision by name. When that is `+`, it says on
  standard error that a run can still deny the connection: when your host's
  resolver gives the name no address, by an IP rule, your host's loopback,
  cloud metadata, or a local address, for the address the name resolves to,
  or by the name check. For a host with URL rules, asked about without a URL,
  it also names a `-` URL rule, the request path, and, for traffic that isn't
  HTTP, the host's URL rules. For any other host asked about without a URL,
  it also names the host's decryption when that denies UDP, such as QUIC, on
  the port you give, or on any port if you give none.
- If the agent has no approved grants, it says so on standard error and exits
  with status 125.

### ap rm

`ap rm <agent>` removes an agent and its persisted
state. <!-- waived: pointer -->[Build](#build) says which layers it frees, and
[SHARE](#share) says when it refuses. When it refuses, it lists the runs with
pending changes, newest first. `ap rm --force` keeps an active run's pending
changes, as it keeps the run's log. While a run of the agent is active, `ap rm`
keeps the agent's persisted state, as it keeps the run's log. Once that run has
ended, `ap rm <agent>` removes both and exits 0, though the agent is gone.

An agent that you build under a removed agent's name never gets the state that
`ap rm` kept, or left when it was killed, because `ap build` removes that state
first. While a run of the removed agent is active and the store has its state,
`ap build` names each active run on standard error and exits 1.

An agent's record that `ap` can't read, as after a power loss, never stops
`ap rm` of that agent.

A run's record that `ap` can't read in full, as after a power loss, never stops
`ap rm` or `ap reset`. If the record still says which agent the run started,
and when, they remove the run with that agent's other runs. Otherwise, they
leave the run as it is.

### ap run

<!-- waived: pointer -->
[Run](#run) specifies `ap run`.

### ap ps

`ap ps` lists the active runs. It prints a header row, then one row per
run, newest first, with the run's name, its agent, and when it started. It
exits 0, even when no run is active. A run with forwarded ports also shows
them. They show in a last column, `PORTS`, as
`127.0.0.1:<host port>-><guest port>` for each, and the column appears only
when a run it lists forwards one.

`ap ps`, `ap attach`, `ap exec`, and `ap stop` find an active run whatever
`XDG_RUNTIME_DIR` it started with.

A run that another agent called shows the name of the run that called it, in a
column `CALLER` before `PORTS`, which appears only when a run it lists was
called. A run that no agent called shows `-` there.

`ap ps -a` also lists the finished runs whose logs are kept. It adds each
run's status: `running`, or `exited` and the run's exit status. A run that
has ended shows `exited ?` until its `ap run` records the exit status. The
status shows in a column `STATUS` before `CALLER`.

When `ap ps -a` can't read a run's record in full, it says so on standard
error, names the run, and still lists the other runs. It lists that run as it
lists any other, if the record still says which agent the run started, and
when.

### ap attach

`ap attach <run>` connects your terminal to an active run. For an
interactive run, both terminals show the same screen, and keys from either
reach the harness. For a headless run, it streams the output from then on,
and sends no input. For a session (see [ap api](#ap-api)), it prints the
session's log from then on, as `ap logs` prints it, and sends no input.

- When `ap attach` attaches to an interactive run, its terminal shows the
  harness's whole screen at once, as `ap run`'s terminal shows it.
- Its terminal also takes the kitty keyboard protocol, modifyOtherKeys, and
  focus reports that the harness has turned on, so that your keys reach the
  harness in the form it expects.
- Its terminal also takes the scroll region, origin mode, G0 and G1 character
  sets, and saved cursor that the harness has set, so that later output draws
  there as it does in `ap run`'s terminal. But if the cursor is above the scroll
  region in origin mode by then, and only the other screen has saved one there,
  its terminal saves the cursor itself on the screen in use.
- Its terminal also takes the tab stops, autowrap, insert mode, mouse encoding,
  alternate scroll, and color scheme reports that the harness has set.
- A sequence that the harness has begun and not ended, such as a title or an
  image, goes on there, but one that is longer than 8 KiB by then shows
  nothing there. A sequence that holds an image for kitty goes on there even
  if it is longer, because no terminal gets any of it before it is whole. So
  does a DCS, such as a Sixel image, for the same reason.
- When the run ends, `ap attach` exits with the run's exit status.
- Ending `ap attach`, for example by closing its terminal, leaves the run
  running.
- For an interactive run, `Ctrl-]` typed in `ap attach`'s terminal ends
  `ap attach` with status 0, and the run goes on. Typed in `ap run`'s
  terminal, `Ctrl-]` reaches the harness, as any other key does.
- When your terminal sends `Ctrl-]` as a sequence of the kitty keyboard
  protocol or modifyOtherKeys, a key that types a letter that isn't ASCII, as
  on a Russian layout, ends `ap attach` only if the sequence also names the
  key's place on a US keyboard.
- When `ap attach` to an interactive run ends, your terminal leaves the
  alternate screen, shows its cursor, and turns off mouse and focus reports,
  bracketed paste, and the application cursor keys and keypad. It also turns
  off the kitty keyboard protocol, modifyOtherKeys, and origin mode, turns on
  autowrap, and resets the text's color and style, the character sets, the
  scroll region, and the cursor's shape. It turns left and right margins off
  too. This leaves its cursor in place, except that it can move to the last row
  if the harness turned on origin mode.
- When `ap attach` to an interactive run ends, your terminal also leaves
  insert mode and reverse screen, and turns off a kitty keyboard protocol that
  the harness left on for an alternate screen it is no longer on. If the
  harness changed the palette, or the default text, background, or cursor
  color, each one it changed goes back to the one in your terminal's own
  settings, and the others stay as they are.
- When `ap attach` to an interactive run ends, your terminal also turns off
  reports of a color scheme. If the harness changed alternate scroll, it goes
  back to what it was, or on if your terminal may have lost that. If the harness
  set or cleared a tab stop, your terminal has one every 8 columns again.
- If a signal ends `ap attach` and its terminal takes no output for a second,
  what the harness turned on there stays on.
- The harness's terminal keeps the size of `ap run`'s terminal, whatever
  the size of yours.
- Only `ap run`'s terminal asks you about a URL that the guest asks to
  open, and keys from `ap attach` reach the harness while it does.
- If `ap attach` falls too far behind the run's output, it says so on
  standard error and exits with status 125, and the run goes on.
- With `--gui`, `ap attach` also opens the run's desktop in a window, as
  `ap run --gui` does (see [Run](#run)), and fails with status 125 where
  `ap run --gui` does.
- If its window can't open, `ap attach` says why, and stays attached.
  Closing the window leaves the run running and `ap attach` attached.
  Ending `ap attach` closes its window and leaves the run running.
- The window of `ap run --gui` and the window of each `ap attach --gui` can
  be open at once. Each shows the same screen, and your pointer and keys in
  each reach the desktop. With more than one window, the desktop uses the
  keyboard layout of the window that last opened, got your keyboard, was
  clicked, or changed its layout while it had your keyboard, even once that
  window closes.

### ap logs

`ap logs <run>` shows a run's output and its network
decisions. <!-- waived: pointer -->[Grants](#grants) says what it escapes.

- It prints the run's output from its start, for an active run up to that
  moment, and exits 0.
- A headless run's log keeps standard output and standard error apart, and
  `ap logs` writes the first to its standard output, and the second to its
  standard error.
- An interactive run's log holds what the run showed in your terminal,
  filtered as [Run](#run) says.
- A session's log holds each turn's prompt, with each of its lines started by
  `> `, then the agent's text, and a line for each tool call, which reads
  `tool: <title> (<status>)` with the call's last status in ACP's words, such
  as `completed`. `ap logs` writes it to standard output.
- A link or a file in a session's prompt shows in its log as its URI, on a
  line of its own.
- A finished run's log is kept until `ap rm <agent>` or `ap reset <agent>`
  deletes it.
- Where a write to the log fails, as when the disk is full, the log leaves
  out what that write held, and keeps what comes before and after it.
- If what reads its standard output or standard error goes away, `ap logs`
  stops writing to both.
- It prints the run's network decisions after its output, on standard
  error. Each line has the time, `allow` or `deny`, the destination, and
  the rule that decided. On a terminal, it first ends and resets what the
  output left, as `ap run` does before it lists the hosts it blocked (see
  [Run](#run)). There, the decisions are in the colors of that list.
- A connection's destination is its name, or else its address, with its
  port. A name that the resolver refuses is a decision too, and its
  destination is the name alone.
- The rule is the `NETWORK` line that decided, or else the default, the
  harness's hosts, or your host's loopback.
- Where a host or URL rule, or a harness host, would allow a connection to
  a cloud metadata address that the default `-` denies, the rule is cloud
  metadata.
- Where a host or URL rule, or a harness host, would allow a connection to
  a local address that isn't cloud metadata, and the default `-` denies it,
  the rule is a local address.
- On a host with URL rules, the rule can also be the request path, or, for
  traffic that isn't HTTP, the host's URL rules.
- On a host the proxy decrypts that has no URL rules, the rule for UDP that
  decryption denies, such as QUIC, is the host's decryption.
- A connection to a name that gets no address is denied, and its rule says
  that your host's resolver gave none. A TCP connection whose lookup takes
  longer than 15 seconds counts as one.
- Where the rules would allow a connection to an address in the resolver's
  pool that no name has, the rule is the resolver's pool (see
  [`NETWORK`](#network)).

### ap trace

`ap trace <run>` shows what the agent did in a run, turn by turn, with the
tokens and the cost that its harness reported.

```
$ ap trace k3x9q2mf
> Fix the failing test in parser.rs.
The test expects a trailing comma, so I'll change the parser.
tool: Read parser.rs (completed)
tool: Edit parser.rs (completed)
The test passes now.
turn: 48210 in, 912 out, 49122 total, model claude-opus-5-5
run: 48210 in, 912 out, 49122 total, cost 0.31 USD
```

- `ap trace` takes a session's ID as it takes any run's name, because a
  session's ID is its run's name (see [Sessions](#sessions)).
- It prints each turn on standard output as `ap logs` prints a session's
  log, with its prompt, the agent's text, and a line for each tool call (see
  [`ap logs`](#ap-logs)).
- After each turn's answer, it prints a line that reads
  `turn: <input> in, <output> out, <total> total, model <model>`, with the
  turn's `inputTokens`, `outputTokens`, and `totalTokens`, and its model.
- Last, it prints a line that reads
  `run: <input> in, <output> out, <total> total, cost <cost>`, with the
  totals of the turns above it, and the run's cost.
- Each total adds up its count over the turns that report it.
- Where a turn with an answer didn't report a count that the `run:` line
  shows, `ap trace` says on standard error how many such turns the run's
  totals leave out.
- A count, a model, or a cost that the transcript doesn't hold prints as
  `-`, and so does a total that no turn reports.
- A newline in a prompt or in the agent's text starts a new line. Every
  other control character and bidirectional override that the transcript
  holds prints escaped, as approval prompts show them (see
  [Grants](#grants)).
- It leaves out the agent's reasoning, its plan, each tool call's input and
  output, each turn's stop reason, and the rest of each message's fields.
- `ap trace --json <run>` prints the whole transcript as `ap` keeps it, and
  nothing else, on standard output.
- A transcript writes each control character and bidirectional override in
  a string as a JSON `\u` escape, so `ap trace --json` prints none of them
  inside a message.
- It prints a run's transcript from its start, for an active run up to that
  moment, and exits 0.
- When a write to its standard output or standard error fails, `ap trace` does
  what `ap logs` does (see [Commands](#commands) and [`ap logs`](#ap-logs)).
- Where the adapter's reader left out something that the harness kept,
  because it doesn't know what it is, `ap trace` says so on standard error.
- In a headless or an interactive run, where a `PERMISSIONS` rule denies
  reading the harness's session files, the transcript leaves out what is
  there, and `ap trace` says so on standard error.
- Where a message in the transcript was cut short (see below), `ap trace` and
  `ap trace --json` leave it out, wherever it is, and say so on standard error.
- When the last message of an active run isn't whole yet, they leave it out
  and say nothing about it.
- When a run has ended and its `ap run` still has to write the end of the
  transcript, `ap trace` and `ap trace --json` also say nothing about a last
  message that isn't whole yet.

A run's transcript holds its turns as the Agent Client Protocol's (ACP)
messages, as a session of [`ap api`](#ap-api) has them.

- It holds one JSON-RPC message on each line, in UTF-8.
- A turn is a `session/prompt` request with the prompt, then the
  `session/update` messages that report the turn, then the answer to the
  request, which holds ACP's stop reason.
- Where turns overlap, as when a client sends a prompt before the last one
  is answered, each update belongs to the earliest turn that has no answer
  yet.
- An update that comes when no turn is open is kept where it comes, as part
  of no turn.
- A turn that hasn't ended has no answer yet.
- In a session, a turn that its run's end cut short has the answer that its
  client got, if it got one (see [Turns](#turns)).
- In any other run, a turn that its run's end cut short has no answer.
- A transcript holds no other message.
- A message's session ID, where it has one, is the run's name.
- Every kind of run has a transcript: a headless run, an interactive run, a
  session, and a run that another agent called.
- A headless or an interactive run's transcript is written as the session
  it would have been, with each prompt that its harness took as a turn.
- The transcript of the run that called another shows the call as a tool
  call.
- A resumed run's transcript holds only the turns that the run added (see
  [PERSIST](#persist)).

A transcript's messages have three keys of `ap`'s own, for what ACP's
stable version can't say: `ap/time`, `ap/usage`, and `ap/model`. They are in
the `_meta` of a message's `params`, or of its `result` for an answer.

- `ap/time` holds when `ap` kept the message, in RFC 3339 format, in UTC.
- `ap/time` is on every message but an answer that is an error, because ACP
  gives an error no `_meta`.
- `ap/usage` and `ap/model` are only on a turn's answer, and never on one
  that is an error.
- In a session, `ap/model` is the model that its harness reports as the
  session starts, when its name is 1 to 256 bytes of printable ASCII with no
  space, as [MODEL](#model) says, and is absent otherwise.
- In any other run, `ap/model` is the model that its harness kept with the
  turn, or else with the run's session.
- `ap/model` is absent where the harness reported no model, and `ap/usage`
  where it reported no tokens.

`ap/usage` holds the turn's tokens, added up over each request that the
harness made to its model for the turn. Its members count these:

| Member | What it counts |
|---|---|
| `inputTokens` | The tokens that the model read, with those that it read from its cache or wrote to it |
| `cachedReadTokens` | Those of `inputTokens` that the model read from its cache |
| `cachedWriteTokens` | Those of `inputTokens` that the model wrote to its cache |
| `outputTokens` | The tokens that the model wrote, with its reasoning |
| `thoughtTokens` | Those of `outputTokens` that were its reasoning |
| `totalTokens` | `inputTokens` and `outputTokens` added together, and absent when either is |

- A member that the harness didn't report in full is absent, and is never
  0 or a part of its count.
- A run's cost is the `cost` of the last `usage_update` in its transcript
  that has one, in the unit that the harness gave, such as `USD` or
  `credits`.
- `ap` works out no cost of its own, so a run whose harness reported no
  cost has none, whatever its tokens.
- `ap trace` prints a cost as its amount, a space, and its unit.

<!-- waived: pointer -->
[Harnesses](#harnesses) says what each harness keeps for a headless or an
interactive run's transcript, and what only one harness does.

Where `ap` keeps a transcript, and for how long:

- `ap` keeps a run's transcript in the store, in a file that only you can
  read.
- A run's transcript is kept and deleted with its log, so a finished run's
  transcript is kept until `ap rm <agent>` or `ap reset <agent>` deletes it.
- `ap` keeps no message longer than 4 MiB, as a session drops a longer
  update (see [Messages](#messages)).
- Where a write to the transcript fails part way, as when the disk is full,
  what was written of that message stays, and the next message starts on a
  line of its own.
- A run's transcript holds at most 256 MiB. `ap` keeps no message that
  would take it past that, and none after it, and the run goes on.
- For a transcript that reached its limit, `ap trace` prints what it holds,
  says on standard error that the transcript stops there, and exits 0.

### ap exec

`ap exec <run> <command> [<arg>...]` runs a command inside an active run,
and exits with the command's status.

- The command runs directly, not through a shell, with the harness's user,
  environment, and working directory.
- Its standard input, output, and error are those of `ap exec`. When both
  standard input and standard output of `ap exec` are terminals, the
  command gets a terminal too.
- If `ap exec` ends before a command that has a terminal, the command gets
  `SIGHUP`, as when a terminal closes.
- Its output isn't part of the run's log.
- If the command isn't found, `ap exec` exits with status 127, and if it
  can't be run, with status 126.
- If the run ends while the command runs, `ap exec` exits with status 125.
- Once what reads `ap exec`'s output has gone away, `SIGPIPE` soon ends a
  command that goes on writing, unless it handles that.

### ap stop

`ap stop <run>` stops an active run. It sends the harness `SIGTERM`, and
powers the VM off if the harness hasn't exited 10 seconds later.

- If the VM hasn't booted yet, the harness gets `SIGTERM` once it has, and the
  10 seconds count from then. If the VM hasn't booted 60 seconds after the
  stop, `ap stop` powers it off.
- `ap stop` returns once the VM has stopped. If a write of the run's output
  blocks `ap run` for a second after that, `ap run` leaves the rest out, and
  exits. `ap logs` still prints it.
- If the run's `ap run` is suspended, `ap stop` resumes it. It resumes
  nothing else in the job of that `ap run`.
- Once `ap stop` has reached the run, its `ap run` no longer waits to be in
  the foreground of its terminal.
- An interactive run that `ap stop` reaches before its `ap run` has set your
  terminal's modes leaves them as they are.
- An interactive run that `ap stop` reaches leaves your terminal's modes as
  they are if it ends while its `ap run` is in the background of your
  terminal.
- On success, it prints nothing and exits 0.
- If the harness exits after `SIGTERM`, the run's `ap run` exits with the
  harness's status. If `ap stop` powers the VM off, `ap run` exits with
  status 137.
- On a finished run, `ap stop` does nothing and exits 0.

### ap diff

<!-- waived: pointer -->
[SHARE](#share) specifies `ap diff`.

### ap apply

<!-- waived: pointer -->
[SHARE](#share) specifies `ap apply`.

### ap discard

<!-- waived: pointer -->
[SHARE](#share) specifies `ap discard`.

### ap reset

<!-- waived: pointer -->
[PERSIST](#persist) specifies `ap reset <agent>`, and [Grants](#grants)
specifies `ap reset <digest>`.

- On success, `ap reset <agent>` exits 0 and prints nothing, except on
  standard error when it waits (see [SHARE](#share)).
- While a run of the agent is active, it refuses, even with `--force`. It
  names each active run on standard error and exits 1.
- Without `--force`, while the agent has pending changes, it lists the runs
  that have them on standard error, newest first, and exits 1 (see
  [SHARE](#share)).
- `ap reset <digest>` does the same for an image with no local Agentfile,
  with the same exit statuses, and keeps the image's approval.
- If the store has no approval, state, or run under the digest, it says so on
  standard error and exits 1.

### ap secret

`ap secret set`, `ap secret show`, `ap secret ls`, and `ap secret rm` keep,
show, list, and remove the commands that print secrets'
values. <!-- waived: pointer -->[SECRET](#secret) says when a run reads them.

```
ap secret set GITHUB_TOKEN --command 'pass show github/token'
```

- `ap secret set <name> --command <command>` keeps the command, and no
  value, in `~/.config/ap/secrets`, a file that only you can read.
- The command is kept in the clear, so it mustn't hold the secret itself.
- `ap` never keeps a secret's value on disk in the clear.
- Setting a name that has a command replaces its command.
- `ap secret show <name>` prints the name's command, as it was given.
- It never runs the command and never prints a value.
- `ap secret ls` prints the names that have a command, sorted, one per
  line, and never their commands.
- `ap secret rm <name>` removes the name and its command.
- For a name that has no command, `ap secret show <name>` and
  `ap secret rm <name>` say so on standard error and exit 1.
- `ap secret set <name>` without `--command` says that v0.1.0 has no secret
  store, names `--command` beside the environment variable that
  [SECRET](#secret) reads first, and exits 1. It reads no value.
- `ap secret set` never takes a value as an argument, so a value stays out
  of your shell history and the process list.
- `ap secret` works the same on every host.
- **Planned.** After v0.1.0, `ap` will have a secret store: the macOS
  Keychain, and one on Linux.

### ap acp

`ap acp <agent>` exposes an agent over the Agent Client Protocol.

It is the server of [`ap api`](#ap-api), on its standard input and output,
with `<agent>` fixed, so an editor that speaks ACP starts it as it starts any
ACP agent.

- A `session/new` whose `_meta` names another agent is an error.
- After its standard input closes, `ap acp` exits 0.
- A signal ends `ap acp` at once, as that signal would. Each run it started
  then ends as `ap stop` would end it, even if the signal reached each
  process of its job, as a Ctrl-C at your terminal does.
- A signal that reaches a `SECRET`'s command in a session acts on it as it
  would in your shell.

Each harness reports the agent's text, a tool call's start, and its result.

<!-- waived: pointer -->
[Harnesses](#harnesses) says what each harness does differently.

- When the harness ends a turn with an error and goes on running,
  `session/prompt` answers with an error that holds the harness's message, and
  the session takes the next prompt. <!-- waived: pointer -->Under OpenCode,
  this differs, as [Sessions under OpenCode](#sessions-under-opencode) says.
- A harness's question that wants an answer other than yes or no is
  declined, because `ap` asks a client for a yes or a no and nothing else,
  unless the harness writes it as text in the turn.

### ap api

`ap api` serves the control API on a local socket.

The control API is the [Agent Client Protocol](https://agentclientprotocol.com)
(ACP), at its stable version 1, with methods of `ap`'s own for what ACP lacks.
Building, `ap diff`, `ap apply`, `ap discard`, and `ap secret` aren't part of
it, and stay commands.

#### The socket

- `ap api` binds a Unix socket, `ap-api.sock`, in the directory that holds
  the runs' sockets: `ap` in `$XDG_RUNTIME_DIR`, or else `runtime` in the
  store.
- Only you can read and write the socket.
- It prints the socket's path on standard output, and runs in the foreground
  until you end it.
- If `ap api` can't write the path, it says so on standard error, removes its
  socket, and exits with status 125. If what reads the path goes away, it says
  nothing about it and goes on serving.
- When a signal ends `ap api`, it removes its socket and ends each session.
  Once each session's run has ended, it ends as that signal would.
- A client connects to the socket and speaks ACP on it as on the standard
  input and output of `ap acp`: one JSON-RPC message per line, in UTF-8.
  <!-- waived: why -->
- ACP lets an implementation add a transport of its own, and asks that it be
  documented, which this list does.
- Any process of yours can connect, as any can start `ap run`.
- While one `ap api` runs, a second one fails with status 125, and names the
  first one's process ID.
- A socket that no running `ap api` holds, as after a crash, is replaced.
- `ap api` with no session starts no VM.

#### Messages

`ap` uses these of ACP's messages, and two of its own:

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
| `session/request_permission` | `ap` | Asks a question, as [Questions](#questions) says |

- `ap` answers `initialize` with protocol version 1, whatever version the
  client asks for, as ACP says an agent does.
- A request before `initialize` is an error.
- Its capabilities hold `loadSession` set to false, `promptCapabilities`
  with `embeddedContext` set to true and `image` and `audio` set to false,
  `mcpCapabilities` with `http` and `sse` set to false, and
  `sessionCapabilities` with `list` and `close`.
- Their `_meta` holds `ap/agents` and `ap/runs`, each set to true, which name
  `ap`'s own methods.
- Its `authMethods` is empty.
- Any other request is answered with ACP's `Method not found` error, and any
  other notification is ignored, as ACP asks.
- A message is at most 4 MiB. A longer one from the client is answered with
  ACP's `Invalid request` error, and so is a prompt that would be longer
  once `ap` passes it on.
- An answer that would be longer than 4 MiB is an error that says so
  instead. A longer question is answered as no, and a longer update is
  dropped.
- Where a harness's update about a tool call is too long once its adapter has
  translated it, `ap` sends one with no content and no input in its place,
  if that fits.
- Where a `tool_call_update` of Antigravity's or OpenCode's is longer than
  4 MiB, `ap` sends one with only the call's ID and status in its place, if it
  has a status and no ID in it is longer than 4 KiB. The same goes for one that
  nests more than 64 arrays and objects deep. Any other update of theirs that
  nests that deep is dropped.
- A harness's question that nests more than 64 arrays and objects deep once
  its adapter has translated it is answered as no. So is a question of Claude
  Code's or Codex's that nests that deep as the harness writes it. So is one of
  Antigravity's or OpenCode's.
- Where an answer of Antigravity's or OpenCode's nests that deep, `ap` gives an
  error that says so in its place.
- Where Claude Code writes half of a surrogate pair, which UTF-8 can't hold, the
  client gets U+FFFD in its place. A tool call that the client then allows gets
  it too. Where that makes two names in one object the same, `ap` handles the
  line as one that nests more than 64 arrays and objects deep.
- Where OpenCode writes such a half, the client gets U+FFFD too. `ap` handles a
  line of OpenCode's that repeats a name because of that as one of OpenCode's
  that nests more than 64 arrays and objects deep. A tool call of OpenCode's
  that the client allows gets the half itself, because an answer in ACP holds no
  input.
- `_ap/agents` answers with `agents`, an array with an object for each agent
  in your store, sorted by name, whose fields are `name` and `harness`, the
  harness that its `AGENT` names.
- `_ap/runs` answers with `runs`, an array with an object for each active
  run, newest first, as `ap ps` lists them. Its fields are `run`, the run's
  name, `agent`, its agent's name, `started`, the time it started in RFC 3339
  format, and `caller`, the name of the run that called it, or `null`.
  <!-- waived: why -->
- ACP asks that an extension's names start with a domain that its author
  controls, and `_ap/` and `ap/` name none, which departs from that.
  <!-- waived: why -->
- Only `ap` answers on its socket and on `ap acp`, so another extension's
  name can't meet one of `ap`'s there.

#### Sessions

<!-- waived: pointer -->
[Harnesses](#harnesses) says what each harness does differently.

- A session is a run, and its ACP session ID is its run name. `ap ps`,
  `ap logs`, `ap exec`, `ap stop`, `ap attach`, `ap diff`, `ap apply`, and
  `ap discard` take it as they take any run.
- A session is neither headless nor interactive, even for an agent with a
  `PROMPT`. Its harness starts in its own structured mode, takes one prompt
  after another, and stays open between turns.
- `session/new` names the agent in its `_meta`, as `ap/agent`. It is required
  on `ap api`.
- `ap/network` in the same `_meta` is an array of rules, each as
  `ap run --network` takes one, and does for the session what that option
  does for a run.
- A session's `cwd` is what `--share <cwd>` is to `ap run`: a copy-on-write
  share that becomes the harness's working directory, and needs no approval,
  because your client sent it for you, as your shell would (see
  [SHARE](#share)).
- Where the Agentfile already shares `cwd`, its own share and mode stand, and
  the harness starts in that share.
- A `cwd` inside a directory that the Agentfile shares is shared already, and
  the harness starts at its place in the innermost such share.
- Wherever a session's `cwd` moves the working directory, a relative
  `PERMISSIONS` rule applies in both places, as with `ap run --share` (see
  [PERMISSIONS](#permissions)).
- `ap/share` set to false in the `_meta` of `session/new` leaves `cwd`
  unshared, and then the Agentfile's shares alone decide, as with `ap run`
  and no `--share`.
- A `session/new` that `ap run` would refuse, such as one that names an agent
  that isn't in your store, or a `cwd` that isn't a directory, is an error,
  and starts nothing.
- A `session/new` with `additionalDirectories` or a `systemPrompt` is an
  error.
- A session never sends the agent's `PROMPT`. Each turn's prompt is the one
  that its client sent, as `-p` replaces `PROMPT`.
- A prompt takes text, links to files, and files that the client put in it,
  which reach the harness as text.
- A link to a file inside a share reaches the harness as the file's guest
  path, and any other link as the client sent it.
- When shares nest on your host, a link to a file in them gets its path in the
  innermost one.
- Each symlink in a link's path is followed first, so where the file really is
  decides whether a share holds it.
- A session's `$NAME` values and secrets come from the environment of the
  `ap api` or `ap acp` that started it (see [Variables](#variables)).
- A connection can prompt, cancel, and close only the sessions that it
  started. Any other session ID is an error.
- A session that a connection started ends when that connection closes, when
  `ap api` ends, or when the standard input of `ap acp` closes, so a client
  that dies leaves no VM running.
- A session that is slow to start holds up nothing else on its connection.
- When the agent isn't signed in, its run ends with the harness's error, and
  `session/prompt` answers with an error that says so, except under OpenCode
  with no `MODEL` (see [MODEL under OpenCode](#model-under-opencode)).
- With `AUTH login`, that error names `ap run <agent> -p ""`, where you sign
  in.
- With `AUTH key` or `AUTH token`, that error names the host variable that
  `ap` reads the credential from.
- With no `AUTH` line, that error names `AUTH login`, which keeps a sign-in
  between runs.
- When a harness refuses to open a session with a message longer than 64 KiB,
  the run's error has only the start of that message.

#### Turns

- A turn's updates are ACP's `agent_message_chunk`, `agent_thought_chunk`,
  `plan`, `tool_call`, `tool_call_update`, and `usage_update`, and `ap` sends
  no other kind but `available_commands_update`, which lists the harness's
  commands.
- A turn ends with the answer to `session/prompt`, which holds ACP's stop
  reason.
- That answer's `_meta` holds only `ap/usage`, the turn's tokens as a
  [transcript](#ap-trace) has them, and is absent where the harness reported
  none.
- `session/cancel` ends the turn, and its stop reason is `cancelled`, even
  when the cancel also ends the run.
- `session/close` ends the turn as `session/cancel` does. A prompt that comes
  after it ends as cancelled too, and never reaches the run.
- When a session's run ends during a turn, for any other reason,
  `session/prompt` answers with an error that says the run ended. A later
  request with its session ID is an error.
- A file's path in an update, as a tool call's location or as a diff's
  `path`, is its host path, when the file is inside a share. A guest path
  outside every share is never given as either, because a client would open
  your host's file of that name.
- Such a path that ends with `/`, as a directory's can, keeps that `/`.
- `ap` leaves an image, and any other content that isn't text, a link, a
  file, or a diff, out of a tool call, and sends the client the rest of the
  update, such as the call's status.

#### Questions

Three questions reach the client as ACP's
`session/request_permission`. <!-- waived: pointer -->Under Antigravity, this
differs, as [Questions under Antigravity](#questions-under-antigravity) says.

| Question | When it is asked |
|---|---|
| A grant that needs approval at a run's start, such as a share that now resolves somewhere new (see [Grants](#grants)) | In the session's first turn, before the VM starts |
| A request by the harness under [`MODE`](#mode) | When the harness asks |
| The guest's request to open a URL (see [Run](#run)) | When the guest asks |

<!-- waived: pointer -->
[Harnesses](#harnesses) says what each harness does differently.

- A harness's request names the harness's own tool call. For a grant or a
  URL, `ap` names a tool call of its own, whose title shows what is asked,
  escaped as approval prompts are.
- A grant's question offers `allow_always` and `reject_once`, because a grant
  approved at a run's start is added to the Agentfile's approval. A URL's
  question offers `allow_once` and `reject_once`. A harness's offers what the
  harness does.
- When nothing needs approval, the VM starts with `session/new`.
- A no to a grant's question ends the session's run, and `session/prompt`
  answers with an error that names the grant.
- On yes to a URL, `ap` opens it and relays its callback, as `ap run` does.
- A cancelled turn answers every open question of its session as no, and so
  does an answer whose outcome is `cancelled`.
- A session has at most 16 questions open at once. Its run's next question
  is answered as no, and doesn't reach the client.
- A session's run ends once its guest leaves between 16 and 32 MiB of prompts
  and answers unread, and `session/prompt` answers with an error that says so.

#### What `ap` leaves out of ACP

An agent's files and commands stay in its VM.

- `ap` starts none of the MCP servers that a client sends in `session/new`,
  and says so on standard error, because an agent's MCP servers come from its
  Agentfile and run in the guest (see [MCP](#mcp)).
  <!-- waived: why -->
- ACP says that every agent MUST be able to connect to a client's MCP servers
  over standard input and output, so this departs from ACP.
- `ap` never sends ACP's requests to read a file, write a file, start a
  terminal, or ask you for input, whatever the client offers.
- It offers no session loading, no session modes, no configuration options,
  and no sign-in method.

### ap push

**Planned.** `ap push` shares an agent through a registry. [AGENT](#agent)
and [SEAL](#seal) say which layers it leaves out.

### ap pull

**Planned.** `ap pull` fetches an agent from a registry. [Grants](#grants)
says how a pulled image is approved.

### ap mcp

`ap mcp <run>` lets an app on your host, such as Claude Desktop, Cursor,
VS Code, or Codex, drive the desktop of an active run. It is an MCP server on
its standard input and output, so the app starts it as it starts any local
MCP server.

- It attaches to a run that is already going, and never starts or stops a VM.
- It answers a line longer than 4 MiB with an error, and does nothing else
  with it.
- It offers the computer-use tools that the guest's built-in MCP server gives
  the agent, the ones that [OS](#os) lists, with the same arguments and
  results.
- It offers none of the tools that call agents.
- It carries out at most 16 of the app's calls at once, and answers one past
  that with an error.
- It answers no call that the app has cancelled. A pixel-level call that is
  cancelled before its turn does nothing, and one that has started goes on to
  its end, so no key or button stays pressed.
- It finds the run whatever `XDG_RUNTIME_DIR` the app starts it with, if any.
- If the run's agent has any tier but `desktop`, `ap mcp` names that tier on
  standard error and exits with status 125, before it reads a message.
- If the run ends while the app is connected, `ap mcp` says so on standard
  error and exits with status 125.
- When its standard input closes, `ap mcp` answers each request it has read
  that the app hasn't cancelled, and exits 0.
- More than one `ap mcp` can be attached to a run at once.

`ap mcp` speaks MCP's versions `2026-07-28`, `2025-11-25`, and `2025-06-18`.
It picks one for each request:

- A request whose `_meta` names `2026-07-28` is served as that version says,
  whatever came before it.
- A request whose `_meta` names any other version is answered with MCP's
  `Unsupported protocol version` error.
- That error and the answer to `server/discover` list `2026-07-28` alone,
  because a client asks for the other two with `initialize`.
- A request whose `_meta` names no version is served in the form that
  `2025-11-25` and `2025-06-18` share, whether or not `initialize` came
  before it.
- In that form, `initialize` is answered with the version that it asks for if
  that is `2025-11-25` or `2025-06-18`, and with `2025-11-25` if it asks for
  any other, such as `2025-03-26`.

In each version, `ap mcp` advertises MCP's `tools` capability, and no other
capability or extension.

The agent and each app attached to its run share one desktop, so each sees
what the others do there.

Starting `ap mcp` is your approval, so it needs no grant, and `ap` asks
nothing before an app connects. What the guest shows reaches the app, in
screenshots, window titles, and UI trees. <!-- waived: vendor -->From there,
it can reach the app's model, and through that model the app's tools on your
machine.

### ap boot

`ap boot [--timeout N] [-- COMMAND...]` boots a bare machine with no agent.
Without a command, it prints the machine's kernel release and powers off.
With a command, it runs the command in the machine and exits with its status.
The machine has `N` seconds to finish, or 30 without `--timeout`. When they run
out, `ap boot` stops the machine, says so on standard error, and exits with
status 124. A suspension of `ap boot` by job control for more than two seconds
doesn't count toward its timeout.

### ap --version

`ap --version` prints the version.

## Instructions

### AGENT

```
AGENT <harness>[:<version>]
```

`AGENT` sets the harness, the coding agent that runs inside the VM, and its
version. It must be the first instruction, and it appears exactly once.

```
AGENT claude:2.1.319
AGENT claude:stable
AGENT codex:latest
AGENT antigravity:latest
AGENT opencode:2.5.1
```

| Harness | Runs |
|---|---|
| `claude` | Claude Code |
| `codex` | OpenAI Codex CLI |
| `antigravity` | Google Antigravity CLI |
| `opencode` | OpenCode |

`<version>` is an exact version or a channel the harness publishes, such as
`latest` or `stable`. Without a version, `ap` uses `latest`.

**Planned.** After v0.1.0, `claude-desktop` will run Claude Desktop's Linux
build inside the agent's VM. It will need `OS desktop`, and since it has no
headless mode, it won't take `PROMPT`. ChatGPT Desktop's Linux app is in
preview, without computer use. `ap` doesn't support it yet, and it comes
after Claude Desktop.

Each harness has an adapter. It prepares the harness's first-run state, so a
new VM doesn't repeat the harness's setup.

<!-- waived: pointer -->
[Harnesses](#harnesses) says what each harness does differently.

**Redistribution.** `ap` downloads each proprietary harness from its vendor on
your machine during the build, verifies it against the lockfile, and never
redistributes it.

- **Planned.** `ap push` replaces proprietary harness layers with references.
  The receiving machine downloads them from the vendor, pinned by digest.
- `ap build --exe` leaves proprietary layers out, and the executable
  downloads them on first run. `--include-proprietary` embeds them in an
  executable for your own offline use, with a notice that the file must not
  be shared.

Open-source harnesses, such as Codex, ship inside images as-is.

### OS

```
OS minimal | standard | desktop
```

`OS` chooses one of three curated operating system images. The default is
`desktop`.

| Tier | Contents |
|---|---|
| `minimal` | The harness, a shell, git, and coreutils |
| `standard` | `minimal`, plus curated toolchains |
| `desktop` | `standard`, plus our Wayland compositor, Chromium, and computer-use tools |

`minimal` holds Debian's CA certificates, in
`/etc/ssl/certs/ca-certificates.crt`, so programs in the guest can verify
HTTPS servers.

The OS images are not customizable. Every harness gets the same filesystem,
toolchains, and browser.

How the images are made:

- The userland comes from Debian 13 ("trixie"), at one snapshot.debian.org
  timestamp per `ap` release, so arm64 and x86_64 get the same source
  package versions.
- The images have no systemd.
- Images are read-only, versioned with `ap` releases, pinned by the
  lockfile, and updated with `ap update`.

The `standard` toolchains are git, bash, coreutils, curl, ripgrep, a C build
toolchain (gcc, make, pkg-config), Rust (through rustup), Go, Python
(through uv), and Node.js (through Vite+, `vp`). The version managers come
with a default version installed. A project that asks for another version
(for example, through `rust-toolchain.toml` or `.python-version`) gets it
downloaded at run time, where `NETWORK` allows. Those downloads are not in
the lockfile. <!-- waived: why -->Demand decides which toolchains ship.

In the `standard` and `desktop` tiers, each toolchain's directory comes first
on the `PATH` of the harness and of each command that `ap exec` runs.

The `desktop` tier starts lazily: when a program in the guest first opens
the display, on the first computer-use call, or when a window opens with
`--gui`.

In the `desktop` tier, `WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR` name the
display's socket, and `DISPLAY` names `:0`, its display for X11 apps, for the
harness and for each command that `ap exec` runs. When the compositor ends, the
next program that opens the display, over Wayland or X11, starts it again. A
program that opens the display, over Wayland or X11, while the compositor fails
to start is refused.

In the `desktop` tier, each run has a machine id of its own in
`/etc/machine-id`, so a program in it can start a D-Bus session bus.

**Compositor.** The desktop runs our own Wayland compositor, built on
Smithay, with XWayland for X11 apps. <!-- waived: why -->X11-only tools, such
as `xdotool`, can't see native Wayland windows, so agents use the tools below.

**Computer use.** In the `desktop` tier, the guest's built-in MCP server
(see [Agents calling agents](#agents-calling-agents)) gives every harness
computer-use tools for the agent's own desktop. <!-- waived: pointer -->That
section says how the server speaks MCP's versions `2026-07-28`, `2025-11-25`,
and `2025-06-18`. <!-- waived: pointer -->An app on your host can use the same
tools, as [ap mcp](#ap-mcp) says.

**Screen.** The desktop is one screen of 1280 by 800 pixels, at scale 1. The
screen refreshes 60 times a second, and the compositor tells a window when to
draw its next frame no more often than that. The compositor draws no panel, no
wallpaper, and no window decorations of its own. A new window opens at the
screen's top left corner, at the size it asks for, with each side no longer than
the screen's. A window's popups, such as its menus and tooltips, show over it,
where its app puts them. A Wayland window's newest popup shows over its others.
A Wayland app's popup that wouldn't fit on the screen there flips, slides, or
shrinks to fit, as far as its app allows. When its window moves, a Wayland app's
popup is fitted to the screen again if its app asks for that. As an X11 app
moves or restacks its menus and tooltips, they move and restack on the screen. A
click on an X11 app's menu or tooltip leaves the keyboard where it was. A
Wayland app's menu that asks for a grab raises its window, and has the keyboard
while it is open. Once it closes, the menu that it opened from has the keyboard,
or else its window. A click outside the menu's window and that window's menus
closes the menu, and goes where it would without one. A click in the menu's
window goes to the app, which decides whether the menu closes. While a menu is
open, the pointer reaches no other app's window until a click there closes the
menu. A menu closes too once another window gets the keyboard. When the window
that has the keyboard closes, or its app hides it, the window that its app says
it belongs to is raised and gets the keyboard, or else the topmost window left
gets it. Any other window that closes leaves the keyboard where it was. A
window's app is told that the window is active while the window or one of its
menus has the keyboard, and at no other time. While a button is held, the
pointer reaches only the app that it was pressed in, and another app's menu that
asks for a grab closes at once. The tools' coordinates are screen pixels,
counted from the top left corner.

The pixel-level tools, which are for screenshots, the pointer, the keyboard, and
scrolling, work outside the guest: a screenshot comes from the guest's
framebuffer, and input goes through virtual keyboard and pointer devices. The
pixel-level tools run one at a time, so a call that comes while another runs
waits for it to return. A program in the guest that starts to ask for a
pixel-level tool, and hasn't finished asking 5 seconds later, gets no answer, so
it holds up the calls after it for 5 seconds at most. A program in the guest
that hasn't read all of a pixel-level tool's answer 5 seconds after the host
starts to send it may lose the rest, so an unread answer holds up the calls
after it for 5 seconds at most.

| Tool | Arguments | What it does |
|---|---|---|
| `screenshot` | none | Returns the whole screen as a PNG |
| `pointer_move` | `x` and `y` | Moves the pointer |
| `click` | `x`, `y`, and optionally `button` (`left`, `middle`, or `right`, `left` by default) and `count` (1 by default, 2 for a double click, or 3 for a triple click) | Moves the pointer there and clicks |
| `drag` | `x`, `y`, `to_x`, and `to_y` | Presses the left button at one point, moves to the other, and releases it |
| `scroll` | `x`, `y`, `dx`, and `dy` | Moves the pointer there, and turns the wheel `dx` steps right and `dy` steps down, where a negative count turns it left or up |
| `key` | `keys`, key names joined by `+`, such as `ctrl+l` or `Return` | Presses the keys in order, and releases them in reverse order. `ctrl`, `alt`, `shift`, and `super` name the modifiers, and every other key name is an XKB keysym name |
| `type` | `text` | Types the text |

The `keys` of `key` and the `text` of `type` are each at most 4096 bytes, and
a longer one is an error.

When `key` or `type` presses keys for a keysym, those keys give it in the
desktop's keyboard layout, alone or with Shift, AltGr, or both held, and a
keysym that no key gives that way is refused. Once the key for `shift` is held,
and AltGr's isn't, a key that gives a keysym with only Shift wins over one that
gives it alone, so `ctrl+shift+less` gives `<` in the US layout. `key` also
takes a keysym's number or a character's code point in hexadecimal, such as
`0x100002b` or `U2212`, as XKB names a keysym that its list has no name for.
Instead of refusing a keysym, `key` presses the keys for the other one of its
character, if one of the two is Unicode's, such as `U0456`, and the other is an
older one that XKB doesn't deprecate, such as `Ukrainian_i`.
`ctrl`, `alt`, `shift`, and `super` press the key that gives `Control_L`,
`Alt_L`, `Shift_L`, or `Super_L` alone in that layout, or else `Control_R`,
`Alt_R`, `Shift_R`, or `Super_R`.

`type` is the exception, because it types any text: the compositor in the guest,
and not the virtual keyboard, types a text with a character that isn't printable
ASCII, a newline, or a tab, or that the layout has no keys for. The compositor
also types a text that would take more than 15 key presses, counting each press
of Shift or AltGr, because the guest can lose virtual keys that come faster than
the compositor reads them. While Caps Lock is on, the compositor types every
text, so each letter keeps the case it was given, and Caps Lock stays on. `key`
presses the same keys whether Caps Lock is on or off, as a person does, so while
it is on, a letter that `key` presses comes in the other case. `type` types a
line feed, a carriage return, and the two together as one newline each, and
refuses a text with any other control character but a tab. A space, a tab, or a
newline is never pressed with Shift. An X11 app that reads a text's keys late,
but before the next input or change of layout, still gets each character of a
text with at most 96 different characters, besides spaces, tabs, and newlines.

**Settled results.** An action returns once the screen has stopped changing,
which is when the compositor has drawn nothing new for 250 milliseconds. If the
screen is still changing 3 seconds after the action sent its last input, as with
a video or a spinner, the action returns anyway and says so. Every tool that
sends input or changes a window waits this way, the pixel-level tools too, and
each step of a batch waits before the next one starts. `screenshot`, `capture`,
`windows`, and `ui_tree` don't wait, and return what is there.

The compositor adds these tools:

| Tool | Arguments | What it does |
|---|---|---|
| `windows` | none | Lists the windows, each with its ID, title, app ID, position, size, and whether it has the keyboard |
| `launch` | `command`, a program and its arguments | Starts the program as `agent`, with no shell, and returns the ID of the first window it opens, or says that none opened within 10 seconds |
| `focus` | `window` | Raises the window and gives it the keyboard |
| `move` | `window`, `x`, and `y`, and optionally `width` and `height` together | Moves the window, and resizes it when given a size |
| `close` | `window` | Asks the window to close, as its own close button would |
| `capture` | `window` | Returns the window as a PNG |
| `ui_tree` | `window` | Returns the window's UI tree, each element with its ID, role, name, position, size, and the actions it takes |
| `ui_act` | `window`, `element`, and `action` | Performs one of the element's actions, such as pressing a button |
| `batch` | `steps`, each a tool's name and its arguments | Runs the steps in order as one call, stops at the first that fails, and returns how many ran and the last one's result |

`windows` returns a JSON array, with an object for each window, whose fields are
`id`, `title`, `app_id`, `x`, `y`, `width`, `height`, and `focused`. An X11
window's app ID is its class, and its title and class each end before their
first NUL. The compositor numbers windows from 1 as they open, and never reuses
a number while it runs. `capture` draws the window from its own pixels, so a
window under another comes back whole. A window's size in both is no larger than
the screen's. A capture holds the window's popups too, as far as they lie over
the window. An X11 app's menu or tooltip is a popup of the window that the app
makes it transient for, directly or through other open menus. When the app names
no window that is open, it is a popup of each window that the app opened on the
same connection to X.

`ui_tree` returns a JSON object for the window's element, whose fields are `id`,
`role`, `name`, `actions`, and `children`, which holds an object of the same
kind for each element under it. The tree is built from each app's AT-SPI
data. <!-- waived: vendor -->Apps have to expose that data, and support varies.
An element with a place on the screen has `x`, `y`, `width`, and `height` too,
in the screen's pixels, as `click` takes them. A window whose app exposes no
tree is a tool error. A window's element is the one that its app names with the
window's title, so two windows of one app with the same title both give the
first one's tree.

When a tree has more than 2000 elements, more than 64 levels under the
window's element, or more than a mebibyte of text in its IDs, names, and
actions, `ui_tree` returns the elements that come before the first one that
would take it past one of those limits, in the order its JSON lists them. An
element whose `children` leaves out some of the elements under it has
`unread` too, the number that it leaves out. `ui_tree` leaves out an element
that the app lists but no longer has, as when it goes away while the tree is
read. Such an element counts toward those limits, but not in `unread`. A
window whose own element goes away is a tool error. A window whose element
alone holds more than a mebibyte of text is a tool error, and so is an
element that takes more than 32 actions, or an app that doesn't finish
answering within 5 seconds.

`launch` runs the program in a process group of its own, with the harness's
environment and working directory, as `ap exec` runs a command, with an empty
input, and its output goes nowhere. The first window that a process in that
group opens is the program's, and `launch` waits 10 seconds at most for it.
`launch` stops waiting once the program, and every process in its group, has
ended, and says that the program ended, with the status that `ap exec` would
exit with. `move` keeps the window's place among the windows over and under it.
`move` refuses a point off the screen, and cuts a size larger than the screen's
to the screen's. A window stays wholly on the screen, so one that is moved or
grows where it wouldn't fit goes as far left and up as it must.

`batch` takes from 1 to 32 steps, each an object with a tool's `name`, and its
`arguments` if it has any. Steps that don't fit this are a bad argument, and
none of them runs. A step that names no tool, names `batch` or a tool that calls
an agent, or has a bad argument, fails like a step that the host refuses. The
result of a batch that ran starts with a text that says how many steps ran, the
one that failed included, and how many were given. The last step's result
follows, as that tool's own call returns it, and the batch fails when that step
fails.

Chromium that `launch` starts listens for DevTools on `127.0.0.1:9222` in
the guest, where MCP browser tools in the guest can use it.

A program that `launch` starts has `AT_SPI_BUS_ADDRESS` in its environment
too, which names the compositor's accessibility bus, and
`ACCESSIBILITY_ENABLED` set to `1`. Chromium that `launch` starts puts its
pages' elements in its tree.

<!-- waived: pointer -->
[Harnesses](#harnesses) says what each harness does differently.

### SYSTEM

````
SYSTEM <text>
SYSTEM <path>
SYSTEM
```
<text>
```
````

`SYSTEM` sets the harness's global instructions, the equivalent of a global
`AGENTS.md`.

<!-- waived: pointer -->
[Harnesses](#harnesses) says what each harness does differently.

The values of repeated `SYSTEM` lines concatenate in file order, separated by a
blank line.

```
SYSTEM ~/.claude/CLAUDE.md
SYSTEM Never push to main.
```

<!-- waived: pointer -->
See [Text values](#text-values) for the forms.

### PROMPT

````
PROMPT <text>
PROMPT <path>
PROMPT
```
<text>
```
````

`PROMPT` embeds your instructions in the agent, so the same task can run on
a schedule or be repeated without retyping it.

```
PROMPT Review the diff on the current branch and list risks.
```

`-p` replaces `PROMPT` for that run.

```
ap run reviewer -p "Review only the tests."
```

An empty prompt clears `PROMPT` for that run.

```
ap run reviewer -p ""
```

<!-- waived: pointer -->
See [Text values](#text-values) for the forms.

### MODEL

```
MODEL <model>
```

`MODEL` sets the model the harness uses. `<model>` is passed to the harness
unchanged, so it accepts whatever names or aliases the harness
accepts. <!-- waived: pointer -->Under OpenCode, this differs, as
[MODEL under OpenCode](#model-under-opencode) says.

```
MODEL opus
```

Without `MODEL`, the harness uses its default model.

<!-- waived: pointer -->
[Harnesses](#harnesses) says what each harness does differently.

A [session](#sessions) records the model that its harness reports as the session
starts, which is the first model it reports (see [AGENT across
harnesses](#agent-across-harnesses)), so that you see when an alias such as
`opus`, or the harness's default, moves to another model.

- `ap` records or compares once for each run.
- When the lockfile has no `MODEL` line, the `ap` that started the session
  adds one to `Agentfile.lock` in the directory that the agent was built
  from (see [Build](#build)), and says so in one line on standard error.
- Where that directory has no lockfile, `ap` writes nothing.
- When a symlink has taken the place of that directory since the build, or of
  one above it, `ap` neither reads nor writes a lockfile through it, says on
  standard error that the path changed, and goes on with the run.
- When another directory has taken the place of that one since the build, and
  its lockfile has no `MODEL` line, `ap` adds none, says so on standard error,
  and goes on with the run. Where the lockfile there has one, the session
  compares the model with it. A directory that you made again, such as by
  cloning its repository again, is another one until you build the agent again.
- When `ap` can't read the lockfile or write the line, it says so on
  standard error, and the run goes on. It refuses a lockfile over 4 MiB, as a
  build does.
- A session reads the lockfile when its harness reports, so it compares with
  the lockfile as it is then, such as after a `git pull`, with no rebuild.
- When the harness reports the model that the lockfile holds, `ap` changes
  nothing, and says nothing about the model.
- When the harness reports another model than the lockfile holds, the run
  goes on. `ap` prints one line on standard error that names the run, both
  models, and `ap update`, and the lockfile stays as it is.
- A session neither records nor compares a model when the lockfile doesn't
  name the agent's harness, or when its `MODEL` line doesn't hold the name
  that the agent was built with, or `-` for an agent with none.
- A recorded model changes nothing that a run passes to the harness.
- A reported model's name is 1 to 256 bytes of printable ASCII, with no
  space. `ap` neither records nor compares any other report, and says so on
  standard error. Any reported name that `ap` shows is escaped as approval
  prompts are (see [Grants](#grants)).
- An interactive or a headless `ap run` neither records nor compares a
  model.

**Planned.** After v0.1.0, an interactive and a headless `ap run` will
record and compare the model too.

### EFFORT

```
EFFORT low | medium | high | xhigh | max
```

`EFFORT` sets how much the model reasons before it
answers. <!-- waived: pointer -->Under Codex, this differs, as
[EFFORT under Codex](#effort-under-codex) says.

```
EFFORT high
```

<!-- waived: pointer -->
[Harnesses](#harnesses) says what each harness does differently.

- Without `EFFORT`, the harness uses its default effort.
- `EFFORT` works with or without `MODEL`. <!-- waived: pointer -->Under
  OpenCode, this differs, as [EFFORT under OpenCode](#effort-under-opencode)
  says. <!-- waived: pointer -->Under Antigravity, this differs, as
  [EFFORT under Antigravity](#effort-under-antigravity) says.
- A level the harness doesn't accept is a build warning, and the adapter uses
  the nearest lower level, or the harness's lowest level if none is lower.
- A level the model doesn't support is left to the harness, at run time.

### MODE

```
MODE read | ask | edit | auto | full
```

`MODE` sets how much the harness does inside the VM without
asking. <!-- waived: pointer -->Under Claude Code, this differs, as
[MODE under Claude Code](#mode-under-claude-code)
says. <!-- waived: pointer -->Under Codex, this differs, as
[MODE under Codex](#mode-under-codex) says. <!-- waived: pointer -->Under
OpenCode, this differs, as [MODE under OpenCode](#mode-under-opencode) says.
The default is `auto`.

<!-- waived: pointer -->
[Harnesses](#harnesses) says what each harness does differently.

- The harness's workspace is the working directory plus every `SHARE` and
  `REPO`. The adapter adds those on the harness's command line, with
  `--add-dir` or a configuration override. <!-- waived: pointer -->Under
  Codex, this differs, as [MODE under Codex](#mode-under-codex)
  says. <!-- waived: pointer -->Under OpenCode, this differs, as
  [MODE under OpenCode](#mode-under-opencode) says. For a single file, it adds
  the parent directory, unless that is the home directory.
  <!-- waived: intro -->
- `auto` depends on the harness.

When the harness needs an approval, the request goes to whoever started the
run: your terminal for `ap run`, or the control API client. A run that
another agent started sends its requests to whoever started the first run
in the chain, never to the calling agent. When there is no one to ask,
requests are denied.

`MODE` governs the harness's own tools. Hooks, MCP servers, and other code
that runs outside those tools aren't bound by it. So whatever the mode, the
agent can still change what its `rw` shares and persisted state hold, use a
secret's bound hosts, and reach what `NETWORK` allows. Narrow those with
`SHARE` modes, `PERMISSIONS`, and `NETWORK` rules.

### ADD

```
ADD <src> [<dest>]
```

`ADD` copies a host file or directory into the image at build time.

```
ADD ./fixtures/database.sqlite
ADD ./prompts /opt/prompts
```

- In the guest, what `ADD` copies belongs to the user `agent`, with its
  read, write, and execute bits from the host. A directory that `ADD` makes
  above it, outside `/home/agent`, belongs to root.
- Inside a directory, symlinks are copied as symlinks and never followed.
  Special files (devices, sockets, FIFOs) are skipped with a warning.
- When `<src>` is a directory, files ignored by git (according to the
  `.gitignore` files inside it) are skipped. A `.gitignore` never applies to
  a `.git` or to what is in it, but an ignored directory is skipped with the
  `.git` in it. A file named explicitly is always copied.
- A file of 4 GiB or more is an error.
- `ap build` keeps up to 16 MiB of a line's files in memory, reads each file
  that doesn't fit again as it writes the layer, and fails when one of those
  changed in between.
- `ap build` fails when the `.gitignore` files that a line reads, and the files
  that `ap` may change for the harness, are over 16 MiB in all.

<!-- waived: advice -->
Never use `ADD` for credentials; use [`SECRET`](#secret).

### REPO

```
REPO <source> [<dest>] [history]
```

`REPO` clones a git repository into the image at a pinned commit.

```
REPO torvalds/linux
REPO jgabor/agent-plus history
REPO https://codeberg.org/forgejo/forgejo ~/src/forgejo
```

- `<source>` is a [source](#sources). A source with a subdirectory is an
  error, because `REPO` clones a whole repository.
- Without `<dest>`, the repository lands in `~/git/<repository name>`. A
  trailing `.git` is not part of the name.
- By default, `REPO` stores only the pinned commit (depth 1), leaves Git LFS
  pointers unresolved, and does not fetch submodules. `history` stores
  the full history.
- In the guest, the repository belongs to the user `agent`. A directory
  that `REPO` makes above it, outside `/home/agent`, belongs to root.
- The clone is on the branch that the ref names, or that a local repository's
  `HEAD` names. When that names no branch, the clone's `HEAD` is detached at the
  commit.
- The `origin` of a remote source's clone is the source's repository, and the
  clone's branch tracks the branch on `origin`. The clone of a local repository
  has no `origin`, because the agent can't reach a path on your host.
- A local path is the top directory of a git repository on your host, or a
  bare repository. Any other local path is an error that names it.
- `REPO` clones the commit that a local repository's `HEAD` names when
  `ap build` runs.
- The lockfile records nothing for a local repository, and each build reads
  its `HEAD` again. A change in the repository makes a new layer only when
  `HEAD` names another commit or another branch, or when a `REPO` with
  `history` finds that a shallow repository has more or less of its history.
- `ap build` reads a local repository the way it reads any repository an
  agent wrote (see [SHARE](#share)), so it runs none of its hooks. In its git
  directory, `ap build` follows no symlink. A local repository that keeps its
  git directory elsewhere, as a linked worktree and a submodule do, is an
  error. So is one without an object that the clone needs, such as one that
  borrows objects from another repository. So is one whose object format isn't
  SHA-1.
- `ap build` fails with an error that names a local repository when it would
  read more than 1 TiB of its objects in all, counted as [SHARE](#share)
  counts an agent's. It keeps the objects that it read last from the
  repository's packs in memory, at most 96 MiB of them. Beneath a delta, one
  that it still keeps counts without its own delta and what is beneath that.
- With `history`, the clone of a shallow local repository has the history
  that the repository has.
- Without `<dest>`, a local repository is named after the last name in its
  path, as the Agentfile writes it. `.` is named after the Agentfile's
  directory. A path that ends in `..`, or that holds no name, needs a
  destination.
- To keep work, have the agent push it (where `NETWORK` and a `SECRET` allow),
  or work in a `SHARE` instead.
- With `PERSIST home`, a persisted repository is replaced or kept whole,
  never file by file. When a rebuild moves a `REPO` to a new commit, the
  next run starts from the new commit, unless the agent left work in its
  copy. Work means a moved `HEAD`, new commits, branches, tags, or stashes,
  or files that differ from `HEAD` and that git doesn't ignore. With work,
  the agent keeps its copy at the old commit: `ap` moves the old repository
  into the persisted home, so it no longer depends on the old layer. To
  move to the new commit, have the agent pull it, or delete all persisted
  state with `ap reset <agent>`. What git ignores here is what the repository's
  `.gitignore` and `.git/info/exclude` files name, and a `~/.config/git/ignore`
  that the agent wrote, because `ap` reads no git config. Commits that the agent
  only fetched count as new commits. A repository that `ap` can't read within
  its limits counts as one with work, and so does one with files in a submodule
  or with a linked worktree. Once `ap` has moved a repository into the persisted
  home, it stays the agent's copy through every later rebuild. A repository that
  the agent keeps hides a new one beneath it. A repository that the agent
  deleted stays deleted. A run that would start in that repository fails, and
  the error names it. When a rebuild removes a `REPO`, its repository leaves the
  persisted home too, unless the agent left work in it. Files that the agent
  itself made at a new `REPO`'s path stay in the repository's place. A directory
  there with none of the agent's files in it gives way to the repository. A
  `REPO` is new when the agent's last run didn't have it. A new one shows
  beneath a directory that the agent made, and where the agent deleted what the
  image had. Whatever else that build's image has there stays hidden, such as a
  file that the agent deleted. When a rebuild removes that `REPO`, the
  directories above it can stay, empty. A directory that the agent made, and
  that has a `.git` in it, can still hide a new repository beneath it.
- When `ap` checks a repository for work, it also has limits of its own,
  beside the ones in [SHARE](#share):

  | What it reads | At most |
  |---|---|
  | The agent's files that hold its refs, its index, and its files that say what git ignores, and then the paths in its index, with each path counted in full | 512 MiB for each of the two |
  | The files that say what git ignores, the agent's and the `REPO`'s own | 4 MiB in all, and 4,096 bytes for each line |
  | The paths that it matches with those lines | 268,435,455 steps in all, where each byte of a line that it compares takes at least one |

  An object larger than 512 MiB isn't past a limit here, because `ap` reads
  only the type of each object that the agent wrote, and neither is a tree of
  `HEAD` past SHARE's limits, because `ap` doesn't read that tree.

### PLUGIN

```
PLUGIN <source> [<name>...]
```

`PLUGIN` installs a harness plugin. `ap` translates it for the harness set
by `AGENT`, whatever format the plugin was written in.

```
PLUGIN https://github.com/anthropics/claude-plugins-official/tree/main/external_plugins/context7
PLUGIN anthropics/claude-plugins-official context7 github
```

- With `<name>` arguments, `<source>` must be a marketplace, and the names
  select the plugins to install.
- Without names, `<source>` must be a plugin. A source that is only a
  marketplace is an error that lists its plugins.

A marketplace's entry can name a plugin in another git repository.
`ap build` fetches that repository as it fetches a remote source, and the
lockfile records its commit.

| Kind | Needs | Takes |
|---|---|---|
| `github` | `repo` | `ref`, `sha` |
| `url` | `url` | `path`, `ref`, `sha` |
| `git-subdir` | `url`, `path` | `ref`, `sha` |

- A `sha` counts before a `ref`, and without either it is the default branch.
- `path` is the plugin's directory in the repository.
- `repo` is `owner/repo` on GitHub. `url` is that, a URL, or `user@host:path`.
- A plugin there with no manifest is named after its entry.
- An error in a plugin there names that repository.
- An entry with any other kind of source, such as an npm package, is an error
  that names the plugin and the kind.
- An entry whose git source lacks what its kind needs, or gives it in another
  form, or whose `path` leaves the repository, is an error only when you name
  its plugin.
- Your git credentials for that repository are a [grant](#grants) of its own,
  which the grant for the marketplace doesn't cover.

The keys `commands`, `agents`, `skills`, `hooks`, `outputStyles`, and `themes`
of a Claude Code marketplace's entry add to its plugin's components, as Claude
Code reads them.

- The hooks on an event in the entry replace the plugin's own on that event.
- When the plugin has no `.claude-plugin/plugin.json`, the entry is its
  manifest, so its hooks replace all of the plugin's own, and its
  `mcpServers`, `lspServers`, `userConfig`, and `channels` count too.
- An entry that sets `strict` to false, and any of those first six keys, is an
  error when its plugin has that manifest.
- An entry that sets `agents` is an error when its plugin keeps a subagent in a
  folder of `agents/`, and has no manifest that sets `agents`.
- An entry whose `commands` or `agents` make `ap` name each file in folders of
  the plugin is an error when the paths of those files take more than 256 KiB
  in all.
- An entry's components count only when `ap` reads its plugin in Claude Code's
  format, so under `AGENT codex`, a plugin with a Codex manifest gets none of
  them.
- An entry whose source is the marketplace's root, and that sets `skills`,
  gives its plugin only the skills that it lists.

A Codex marketplace's entry that sets `skills`, `mcpServers`, `apps`, or
`hooks` is the `.codex-plugin/plugin.json` of a plugin that has no manifest.
Otherwise, a Codex marketplace's entry adds nothing to its plugin.

<!-- waived: pointer -->
[Sources](#sources) has the limits on every remote source. `ap build` also
fails, with an error that names the source, when a remote `PLUGIN`'s plugins'
manifests, the marketplace's, and the files that `ap build` reads components
from would take more than 16 MiB, where each takes its first 256 KiB at most,
in whole blocks of 4 KiB, and at least one, and one that `ap` changes for the
harness takes its whole size too. For a `PLUGIN` whose names pick a plugin in
another repository, each of these limits counts that repository too, once
`ap build` has read the marketplace.

Recognized formats:

| Format | Plugin manifest | Marketplace manifest |
|---|---|---|
| Claude Code | `.claude-plugin/plugin.json` | `.claude-plugin/marketplace.json` |
| Agent Plugins 1.0 | `plugin.json` at the plugin root, with `$schema` set to `https://agent-plugins.org/schemas/1.0.0/plugin.schema.json` | none |
| Codex | The Agent Plugins 1.0 `plugin.json` at the plugin root, with `.codex-plugin/plugin.json` as a fallback | `.agents/plugins/marketplace.json` |
| Antigravity | `.antigravity-plugin/plugin.json`, with `.gemini-plugin/plugin.json` and then a `plugin.json` at the plugin root whose `$schema` is `https://antigravity.google/schemas/v1/plugin.json` as fallbacks | none |

A plugin that ships several manifests is read from the one native to the
target harness, then from Agent Plugins 1.0, then from the others in table
order. A root `plugin.json` with neither the Agent Plugins 1.0 `$schema`
nor Antigravity's, in a plugin with no other manifest, is an error that
names the `$schema` it has, if any.

The first manifest in that order, and a `.codex-plugin/plugin.json` beside an
Agent Plugins 1.0 `plugin.json` with no `extensions.com.openai` object, which
`ap` reads together, is an error that names it when it is a symlink, or is in a
folder that is one, such as `.antigravity-plugin -> x`, whether or not the
folder has one, because `ap` reads no manifest through a symlink. A root
`plugin.json` that is a symlink counts as one with either `$schema`, because
`ap` can't see which it has. So does one longer than 256 KiB, the most of a
manifest that `ap` reads, and it is an error that names it when it is the
first.

Without names, a source with no plugin manifest and no marketplace
manifest is read as a Claude Code plugin, from Claude Code's default
locations, and is named after its directory. At the root of a remote
source, that is the repository's name. A source with nothing in those
locations either is an error.

A root `plugin.json` with the Agent Plugins 1.0 `$schema` is read as Codex
reads it, whatever the target harness.

- The plugin's name comes from `plugin.json`, its skills from `skills/`,
  and its MCP servers from `mcp.json`, as Agent Plugins 1.0 says.
- It has no hooks, because Codex loads none from it. When the `hooks` key
  of its `extensions.com.openai` object or, when that object is absent, of
  `.codex-plugin/plugin.json` names any, a build warning names that key.
  Otherwise, a `hooks/hooks.json` gets the warning. A `hooks` key that is
  `null` or empty names none.

An Antigravity plugin's skills come from `skills/` and the folders that its
manifest's `skills` names, its subagents from the Markdown files directly in
`agents/`, its hooks from `hooks.json`, and its MCP servers from
`mcp_config.json`. Its `name` is its directory's when its manifest has none
or an empty one, and a hook in `hooks.json` that sets `enabled` to false is
left out. A subagent with no `name` in its front matter is an error that
names its file, because Antigravity loads none without one.

A broken component of a plugin, such as a skill that breaks the Agent Skills
specification, a hooks file that isn't one, or an MCP server that breaks its
file's format, is an error that names the component's file, and the server if it
is one. The same holds for a server that breaks the format of the file that an
[`MCP`](#mcp) source is read from.

- Under `AGENT claude`, a skill that breaks that specification gets a build
  warning instead, which names the plugin, the skill, and what is wrong, and
  `ap` installs the skill, because Claude Code loads it.
- Such a skill stays an error when its plugin's name and its own take more than
  255 characters together, because Claude Code doesn't load it then.
- `ap` names such a skill as Claude Code does, with a `-` for each character but
  a letter from A to Z in either case, a digit, `_`, and `-`: after its folder
  when that is in a folder of skills, and otherwise after its `name` without a
  leading `<plugin>:`, or after its folder when that leaves nothing.
- A key twice in any one object of a plugin's manifest, hooks file, or MCP
  file, or of the file that an `MCP` source is read from, is an error that names
  the file and the key, even in an object that `ap` doesn't read.
- A manifest's `name`, or a key that `ap` reads skills, commands, subagents,
  hooks, or MCP servers from, is an error that names it when its value is
  `null` or of a kind the format doesn't take.
- A path that `ap` reads skills, commands, subagents, hooks, or MCP servers
  from is an error that names it when it doesn't start with `./`, has a
  `..` part, or names nothing in the plugin. The plugin's root, `./` or `.`,
  is a path only in a Claude Code manifest's `skills`.
- A list in a `hooks` key that Codex loads is an error when it mixes paths
  and hooks objects.

A file that a manifest reaches twice, such as a default location that it
names again, is read once, as the first component that reached it. Except in
`.codex-plugin/plugin.json`, a skill inside a skill read before belongs to
it, so the order of a Claude Code manifest's `skills` matters:
`["./extra/a", "./extra/a/sub"]` gives the skill `a`, and
`["./extra/a/sub", "./extra/a"]` gives `sub` and `a`.

`ap` names the commands of a Claude Code plugin as Claude Code does.

- A file that the `commands` key names is read before each folder that it
  names, so `["./commands", "./commands/x/b.md"]` gives the command `b`, and
  not `x:b`.
- A command inside two folders that the key names takes its name from the
  nearer one, whatever their order, so `["./a", "./a/b"]` gives the command
  `x` for `a/b/x.md`, and not `b:x`.
- In an object, a `source` can be a folder, whose commands take their names
  from their files and folders, and nothing else in the object.
- A folder with a `SKILL.md`, with `SKILL` in any case, gives one command,
  which has the folder's name, such as `foo` for `commands/foo/SKILL.md`, and
  the other files in it and below it give none.
- A `SKILL.md` that the key names itself is the command `SKILL`, unless an
  object gives it another name.

`ap` renders a plugin's skills, commands, subagents, hooks, and MCP servers for
the harness version in the lockfile, as a plugin in the harness's own
format. <!-- waived: pointer -->Under OpenCode, this differs, as
[PLUGIN under OpenCode](#plugin-under-opencode) says.

<!-- waived: pointer -->
[Harnesses](#harnesses) says what each harness does differently.

- A component with no equivalent in that harness, such as a command or a
  subagent for Codex, or a hook on an event the harness never fires,
  produces a build warning that names it.
- A plugin in the harness's own format gets the same warning for a component
  that the harness wouldn't load or run as written, and keeps the component,
  because `ap` installs such a plugin as it is.
- A skill, a command, or a subagent that the harness doesn't take gets no
  other build warning, and neither does an MCP server that it doesn't register.
- Two components that the harness shows by the same name, from any
  combination of `PLUGIN`, `SKILL`, and `MCP` instructions, are an error.
- A plugin's skill may share its name with one from another plugin or from
  `SKILL`, because the harness shows it as
  `<plugin>:<name>`. <!-- waived: pointer -->Under OpenCode, this differs, as
  [PLUGIN under OpenCode](#plugin-under-opencode) says.
- A skill and a command with one name have the same name, because Claude
  Code runs both as `/<plugin>:<name>`. A subagent and an MCP server each
  have names of their own, so a skill and a subagent may share one. An MCP
  server in both `.mcp.json` and a Claude Code manifest's `mcpServers` is an
  error too.
- Two plugins with the same name, from one `PLUGIN` instruction or several,
  are an error.
- A plugin rendered from another format keeps its other files, so a script
  that a server or a hook runs is still there. `ap` takes out each file and
  folder that the harness would read a component from, and puts there the
  components that it renders.
- When `ap` renders a plugin, it leaves out an MCP server that the plugin
  turns off, which a plugin read from `.codex-plugin/plugin.json` does with
  `enabled` set to false, and an Antigravity plugin with `disabled` set to
  true.
- In a plugin in the harness's own format, which `ap` installs as it is, a
  symlink at or above a file or folder where that format keeps a component
  by default, such as `hooks -> elsewhere`, or in such a folder, such as
  `skills/<name> -> elsewhere`, is an error that names it, because `ap`
  reads no component through a symlink. So is one directly in a folder that
  the manifest's `skills` names, such as `extra/<name> -> elsewhere`, or
  anywhere in one that its `commands` names, outside a folder with a
  `SKILL.md`. A symlink inside a skill's folder is a file of the skill, and
  stays.
- A plugin rendered for Antigravity, or read from Antigravity's manifest,
  whose name can't be the name of a folder, such as `..`, is an error that
  names it, because Antigravity keeps each plugin in a folder named after
  it.
- `ap` writes each component's fields as its plugin sets them, such as a
  command's `model` and allowed tools, a skill's or subagent's `model`, and an
  MCP server's `env`. <!-- waived: pointer -->Under Claude Code, this
  differs, as [PLUGIN across harnesses](#plugin-across-harnesses)
  says. <!-- waived: pointer -->Under Codex, this differs, as
  [PLUGIN under Codex](#plugin-under-codex)
  says. <!-- waived: pointer -->Under OpenCode, this differs, as
  [PLUGIN under OpenCode](#plugin-under-opencode)
  says. <!-- waived: pointer -->Under Antigravity, this differs, as
  [PLUGIN under Antigravity](#plugin-under-antigravity) says. `MODEL`,
  `EFFORT`, `MODE`, `ENV`, and `SECRET` don't change them, and a `${VAR}` in a
  server still resolves as [MCP](#mcp) says. <!-- waived: pointer -->Under
  Codex, this differs, as [PLUGIN under Codex](#plugin-under-codex)
  says. <!-- waived: pointer -->Under Antigravity, this differs, as
  [PLUGIN under Antigravity](#plugin-under-antigravity) says.
- A tool that a skill, a command, or a subagent allows, in a plugin or from
  [`SKILL`](#skill), written in the harness's form for a tool of an MCP server,
  gets a build warning when it names a server that no `MCP` line and no plugin
  registers, and that isn't `ap`'s own. The warning names the component's file,
  the tool, and the server.
- A tool of `ap`'s own server that such a component allows gets a build
  warning that names the component's file and the tool when the server
  doesn't offer it to this agent. That is a tool for calling agents when
  `POLICY` allows no agent, a computer-use tool outside the `desktop` tier,
  or a tool that the server doesn't have (see
  [Agents calling agents](#agents-calling-agents)).

### SKILL

```
SKILL <source> [<name>...]
```

`SKILL` installs skills in the [Agent Skills](https://agentskills.io)
format.

```
SKILL https://github.com/anthropics/skills/tree/main/skills/algorithmic-art
SKILL anthropics/skills pdf docx
SKILL ./skills/my-skill
```

<!-- waived: pointer -->
[Harnesses](#harnesses) says what each harness does differently.

- When `<source>` is a directory with a `SKILL.md`, `ap` installs that
  skill.
- Otherwise, `ap` installs every skill found under `<source>`, and `<name>`
  limits the set.
- `ap build` fails, with an error that names the source, when it would install
  more than 256 skills from a remote `SKILL`.
  <!-- waived: pointer -->
- [Sources](#sources) has the limits on every remote source.
- A skill that breaks the Agent Skills specification is an error that names its
  `SKILL.md`, except as [SKILL under Claude Code](#skill-under-claude-code)
  says.
- The adapter writes skills to the harness's skills directory.
  <!-- waived: pointer -->
- [PLUGIN](#plugin) says which tools that a skill allows get a build warning.

### MCP

```
MCP <source>
MCP <name> <url>
```

`MCP` registers Model Context Protocol servers with the harness.

```
MCP https://github.com/anthropics/claude-plugins-official/tree/main/external_plugins/github
MCP example https://mcp.example.com/mcp
```

- The first form registers the servers declared in the source's `.mcp.json`
  or `mcp.json`.
- The second form registers a remote server that speaks MCP over HTTP. A
  server that needs a header is declared in a `.mcp.json` instead (the first
  form), where `${VAR}` can name a `SECRET`.

<!-- waived: pointer -->
[Harnesses](#harnesses) says what each harness does differently.

Rules:

- MCP servers run inside the guest, never on your
  host. <!-- waived: pointer -->[NETWORK](#network) says how the guest reaches
  a server on your host.
- Packages that commands like `npx` and `uvx` download at run time need
  `NETWORK` to allow the registry, and they are not in the lockfile.
- **Planned.** After v0.1.0, `ap build` will fetch those packages and lock
  them.
- `${VAR}` references in server configuration resolve against the guest
  environment, which includes `ENV` values and `SECRET`
  placeholders. <!-- waived: pointer -->Under Codex, this differs, as
  [MCP under Codex](#mcp-under-codex) says.
- A `${VAR}` without a default, in a server's configuration, gets a build
  warning that names the server and the variable, unless an `ENV` key, a
  `SECRET`, or a `SEAL` names it, or
  [Guest environment](#guest-environment) lists it for this agent. The
  plugin variables `CLAUDE_PLUGIN_ROOT`, `CLAUDE_PLUGIN_DATA`,
  `PLUGIN_ROOT`, and `PLUGIN_DATA` get no such warning.
- A remote server, from an `MCP` line or a plugin, whose URL the network
  policy denies gets a build warning that names the server and the rule
  that decides, named as `ap inspect --network` names it.
- A server whose host a variable stands for gets no such warning, because
  only a run knows its host. Neither does a server on the guest's own
  loopback.
- The network policy denies a URL whose port a variable stands for only where
  it denies that URL on every port, because only a run knows its port.
- The adapter writes the servers from `MCP`, and `ap`'s own (see
  [Agents calling agents](#agents-calling-agents)), into a file it manages,
  and points the harness at it (`--mcp-config` for Claude Code) or writes it
  where the harness reads it, so a rebuild's changes reach a persisted home.
- When `ap`'s own server would offer no tool, the adapter leaves it out of
  that file.
- A server from `MCP` named `ap` fails the build in every tier, and the
  error names the server and its line, because `ap`'s own server has that
  name.
- In a headless run and in a session, the first prompt sees each MCP server
  that starts within 15 seconds of the harness starting its servers, whatever
  the harness, unless the harness's section under [Harnesses](#harnesses) says
  otherwise. A server that neither starts nor fails holds the first prompt for
  at least those 15 seconds, and then the harness goes on without it.
- `ap build` captures the source's directory. A stdio server's `command`
  with a `/` that starts with neither `/` nor `$` names a file in it, and a
  bare name is looked up on `PATH`, as the harness does. A relative
  `command` that leaves the directory, such as `../tools/server`, fails the
  build, and the error names the server.
- `${CLAUDE_PLUGIN_ROOT}` in a stdio server's `command`, `args`, or `env`
  names the source's directory on every harness, as it names a plugin's
  directory in Claude Code.
- An argument that is a relative path to a file in the source's directory
  names that file, as in `"args": ["./dist/index.js"]`. Every other value is
  written as it is, so `.` in `args` names the harness's working directory.
- A stdio server's relative `cwd`, or one that starts with
  `${PLUGIN_ROOT}`, names a directory in the source's directory, and the
  server starts there on every harness.
- `${PLUGIN_ROOT}` in a stdio server's `args` or `env` names the source's
  directory on every harness, and the adapter sets `PLUGIN_ROOT` to that
  directory in the server's environment.
- Each `MCP` line with a local source has a plugin data directory, as
  Agent Plugins 1.0 defines one, at `~/.local/share/ap/mcp/<id>`, where
  `<id>` is the first 16 hex digits of the SHA-256 of the source as
  written.
- Each `MCP` line with a remote source has one too, where `<id>` comes in the
  same way from the URL of the source's repository, followed by `/` and the
  subdirectory if it names one. For a shorthand, that URL is
  `https://github.com/<owner>/<repo>`. `<id>` leaves out the ref, so moving to
  another commit, tag, or branch keeps the directory.
- `ap build` makes the directory, empty, in the image, and the agent owns
  it.
- `${PLUGIN_DATA}` in a stdio server's `args`, `env`, or `cwd` names that
  directory on every harness, and the adapter sets `PLUGIN_DATA` to it in
  the server's environment. `ap build` makes a `cwd` in it too.
- `${CLAUDE_PLUGIN_DATA}` in a stdio server's `command`, `args`, or `env`
  names the plugin data directory on every harness, as it names a plugin's
  data directory in Claude Code.
- A source with both files is read from `.mcp.json` for `claude`, and from
  `mcp.json`, Agent Plugins 1.0's file, for any other harness.
- A `.mcp.json` with no `mcpServers` key is read as the servers themselves,
  as Claude Code reads a plugin's.
- `ap` drops the keys of a server that it doesn't translate, such as Claude
  Code's `headersHelper` and `oauth`, even for Claude Code.
- A server whose transport the harness doesn't have, `sse` or `ws` on Codex,
  produces a build warning that names it, and isn't registered.
  <!-- waived: pointer -->
- [PLUGIN](#plugin) says what an error in a source's file names, and which
  servers get no other build warning.
  <!-- waived: pointer -->
- [Sources](#sources) has the limits on every remote source.

### COMPRESSION

```
COMPRESSION <level>
```

`COMPRESSION` sets the zstd level for the layers this Agentfile builds. The
default is `3`.

```
COMPRESSION 19
COMPRESSION -3
```

- Levels `1` to `22` follow zstd. Negative levels `-1` to `-7` select the
  fast modes, like `zstd --fast=N`.
- Base layers (the OS and the harness) keep the level their publisher
  chose.
- Layers are addressed by their uncompressed content, so changing the level
  recompresses layers without changing what is inside them.
- A layer that agents at different levels share is kept at the level of the
  last of them to build it, and a later build leaves it there if its
  agent's last build had the layer and was at the same level.

### ENV

```
ENV <key> <value>
```

`ENV` sets an environment variable inside the guest. The value follows the
[single-line text](#text-values) rule: one quoted string is unquoted, and
anything else is taken verbatim.

```
ENV LOG_LEVEL debug
ENV AWS_REGION $AWS_REGION
ENV EDITOR ${EDITOR:-vi}
```

<!-- waived: pointer -->
[Harnesses](#harnesses) says what each harness does differently.

- The value is either literal or uses [variables](#variables) read from
  the host at run time. A host value is never baked into the image.
- Every `ENV` value is visible to the agent and to every process in the
  VM. <!-- waived: advice -->Never put credentials in `ENV`; use `SECRET`.
- An `ENV` value that reads the host variable of a hidden `SECRET` or `SEAL`,
  or the one that [`AUTH key`](#auth) takes its key from, is an error, as in
  `ENV TOKEN $GITHUB_TOKEN` with `SECRET GITHUB_TOKEN`, because it would hand
  the agent the value that the other line hides.
- A name can appear on only one `ENV`, `SECRET`, or `SEAL` line.
- None of the three can use a name that the adapter sets, such as
  `CLAUDE_CONFIG_DIR`, another name whose value the run would replace, such as
  `HOME`, `USER`, `LOGNAME`, or a certificate variable under
  [SECRET](#secret), or a name that the harness reads for sign-in, because only
  [`AUTH`](#auth) signs the harness in.
- An `ENV` or a `SECRET` line can set `PATH` or `BROWSER`, in place of `ap`'s
  value.
- A name the harness reads only to reach a model through another provider,
  such as Claude Code's `ANTHROPIC_FOUNDRY_API_KEY`,
  `AWS_BEARER_TOKEN_BEDROCK`, or `CLAUDE_CODE_USE_VERTEX`, isn't one it
  reads for sign-in, because `AUTH key` and `AUTH token` hold a credential
  only for the harness's own provider.

### SECRET

```
SECRET <name> [@<host>...] [visible]
```

`SECRET` gives the agent a credential that, by default, it can use but
never read.

```
SECRET GITHUB_TOKEN
SECRET STRIPE_API_KEY @api.stripe.com
SECRET AWS_SECRET_ACCESS_KEY visible
```

<!-- waived: pointer -->
[ENV](#env) says which names a `SECRET` can't use.

<!-- waived: pointer -->
[Harnesses](#harnesses) says what each harness does differently.

**Where the value comes from.** At run time, `ap` reads the value from the
host environment variable `<name>`. If that is unset, it runs the command
that `ap secret set <name> --command` kept (see [ap secret](#ap-secret)). A
missing value makes the run fail, and the error names the secret.

- `ap run` runs the command with `sh -c` on the host, once per run, before
  any VM starts.
- Its standard input and standard error stay on the terminal, so a password
  manager can prompt.
- The value is its standard output without the trailing newlines, as
  `$(...)` gives it.
- A command that exits with a failure, or prints nothing, fails the run
  with 125. The error names the secret and how the command ended, and never
  shows what it printed.
- Only `ap secret set` on the host can name a command, never an Agentfile.
- `AUTH key` and `AUTH token` read their variable in the same way.

**Hidden (the default).** Inside the guest, the environment variable
`<name>` holds a placeholder. The egress proxy replaces the placeholder with
the real value only under both of these conditions.

- on TLS connections to the secret's bound hosts
- in request headers on the adapter's allowlist (for example,
  `Authorization` and `x-api-key`), never in query strings or bodies

The allowlist is `Authorization` and `x-api-key` for every adapter, and
Antigravity's and OpenCode's add `x-goog-api-key`. A value that holds a line
break replaces the placeholder only in `Basic` credentials, where it is
encoded, so the proxy never puts a line break in a header. A value that holds
a NUL byte is treated as one that holds a line break is.

A connection counts as one to a bound host only when the name behind the
address it connects to (see [NETWORK](#network)), its TLS server name, and
each request's `Host` or `:authority` all name that host, under either
network default. On any other connection, the placeholder passes through
unchanged.

In an `Authorization: Basic` header, which git sends over HTTPS, the proxy
decodes the credentials, replaces the placeholder in them, and encodes them
again. When `GITHUB_TOKEN` or `GH_TOKEN` is bound to `github.com`, `ap` also
configures git in the guest to use it, so `git push` works over HTTPS. If
both are, git uses `GH_TOKEN`, as the GitHub CLI does.

The real value is never sent to any other host.

A remote MCP server whose header names a hidden `SECRET` or `SEAL`, as
`${NAME}`, gets a build warning that names the server, the header, and the
secret when the server's host isn't one of the secret's bound hosts, or when
the header isn't on the adapter's allowlist, because the server would get the
placeholder.

A placeholder is 32 random hexadecimal characters, new on each run.

Bound hosts:

- Bound hosts come from the `@<host>` list. A bound host matches that exact
  host only, not its subdomains. A bound host matches in any case, with or
  without a final dot. An `@<host>` list replaces the adapter's defaults.
- Well-known names have adapter defaults, so `@<host>` is optional for them.

  | Name | Default bound hosts |
  |---|---|
  | `ANTHROPIC_API_KEY` | `api.anthropic.com` |
  | `OPENAI_API_KEY`, `CODEX_API_KEY` | `api.openai.com` |
  | `GEMINI_API_KEY` | `generativelanguage.googleapis.com` |
  | `GITHUB_TOKEN`, `GH_TOKEN` | `github.com`, `api.github.com` |

- A hidden secret with neither `@<host>` nor an adapter default is an error.
- A bound host is a name that a `NETWORK` host rule takes, with an optional
  final dot. Any other bound host, such as `@.`, `@a..com`, `@-a.com`,
  `@1.2.3`, or a name with a label longer than 63 characters, is an error. An
  IPv4 address is an error too, because a TLS server name can't hold one.
- A bound host that `NETWORK` denies is an error.
- A bound host that is one of the harness's own hosts is an
  error. <!-- waived: pointer -->Use [`AUTH`](#auth) for those.

<!-- waived: pointer -->
[NETWORK](#network) says when the proxy decrypts TLS. The guest trusts a
certificate authority generated for each run. `ap` installs it in the guest's
system store and Chromium's policy, and sets `NODE_EXTRA_CA_CERTS`,
`SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE`, `CURL_CA_BUNDLE`, and `GIT_SSL_CAINFO`,
because many tools ignore the system store.

**`visible`** hands the real value to the agent. <!-- waived: advice -->Use it
for credentials a proxy cannot inject, such as AWS request-signing keys and SSH
keys.

A hidden secret does not stop misuse during a run: the agent can still call
its bound hosts with it. Narrow what it can reach with `NETWORK` URL rules.

**Planned.** After v0.1.0, a `SECRET` will be able to restrict the methods it
works with, as for a read-only GitHub token.

### SEAL

```
SEAL <name> [@<host>...] [visible]
```

`SEAL` encrypts a credential into the image, for handing a working agent to
someone. At run time it works like a [`SECRET`](#secret) with the same
arguments, and the rules for bound hosts and `visible` are the same.

```
SEAL DEPLOY_TOKEN @deploy.example.com
SEAL AWS_SECRET_ACCESS_KEY visible
```

<!-- waived: pointer -->
[ENV](#env) says which names a `SEAL` can't use.

- `ap build` reads the value from the same places a run reads a `SECRET`'s,
  encrypts it with [age](https://age-encryption.org), and stores the
  ciphertext in its own layer. The recipients are the SSH public keys in
  `~/.config/ap/recipients`, one per line. Without that file, `ap build`
  asks for a passphrase, and fails if there is no terminal to ask on.
- `ap build` reads no value, and runs no command that `ap secret` keeps, before
  you approve its `SEAL`. A `SEAL` whose value is missing fails the build, and
  the error names the secret.
- In the recipients file, blank lines and lines that start with `#` are
  skipped. Any other line that isn't a key that works fails the build, and the
  error names the file and the line. So does a file with no key, whose error
  names the file.
- `ap build` asks for the passphrase twice, never shows it, and fails if it is
  empty or the two differ. A signal that ends `ap build` while it asks leaves
  your terminal's modes as they were. One passphrase seals every `SEAL` of an
  image, so a build that seals one again asks for it, and seals each of them
  again.
- The SSH keys that work are `ssh-ed25519` ones, and `ssh-rsa` ones of 2048 to
  8192 bits. For another kind of key, the error names it and the kinds that
  work, and for an `ssh-rsa` key of another size, the size that it needs.
- A private key works in OpenSSH's own format, with no encryption or a cipher
  that age reads, such as `aes256-ctr`, the default of `ssh-keygen`. An
  `ssh-rsa` one also works in an unencrypted `PEM` file. For a PKCS#8 file, an
  encrypted `ssh-rsa` `PEM` one, or another cipher, the error says instead that
  `ssh-keygen -p` rewrites the file. No error shows a private key's secret
  bytes.
- The layer is keyed by the ciphertext, never by the plaintext.
- A rebuild reuses the stored ciphertext while the value and the recipients
  are unchanged, checked against a keyed hash that `ap` keeps on the host,
  so the layer stays cached. A rebuild that seals nothing asks for no
  passphrase, so it needs no terminal. `ap update` seals each value again,
  which is how you change the passphrase.
- The host decrypts it at run time, with the matching private key from
  `~/.ssh` or by asking for the passphrase. A run that can't decrypt it
  fails, and the error names the secret.
- `ap build --exe` includes sealed layers, so a handed-over executable keeps
  the secret.
- **Planned.** `ap push` never includes sealed layers, so a sealed secret can't
  reach a registry. A pulled agent has no sealed layer, so it reads the secret
  from your environment or secret store, like any other secret.

### AUTH

```
AUTH login | key | token
```

`AUTH` chooses how the harness signs in. The adapter maps `AUTH login` to
that harness's own sign-in files, so an `AUTH login` line still works after
you change `AGENT` too.

<!-- waived: pointer -->
[Harnesses](#harnesses) says what each harness does differently.

```
AUTH login
```

| Method | How the harness signs in | What the agent can read |
|---|---|---|
| `login` | Through its own login flow, inside the agent, with your subscription, such as Claude Max or ChatGPT Pro, or your account. The sign-in is kept between runs | The harness's credential file |
| `key` | With the harness's API key from your host | A placeholder only |
| `token` | With a subscription token from your host. Claude Code only | The token |
| no `AUTH` line | Through its own login flow, on each run. Nothing is kept | The harness's credential file, during the run |

With **`AUTH login`**, `ap` never reads, parses, or sends the credentials that
the harness's login flow creates. The one exception is the sign-in callback,
which it relays without parsing (see [Run](#run)). The harness's own credential
file stays in the agent's persisted state (see [PERSIST](#persist)), much as a
dev container keeps credentials in a volume.

With **`AUTH key`**, the agent sees only a placeholder, and the adapter signs
the harness in with it. The proxy swaps in the real value on the hosts the
adapter lists for that key, with the same checks as for a hidden
secret. <!-- waived: pointer -->Under OpenCode, this differs, as
[AUTH under OpenCode](#auth-under-opencode) says.

- A headless run can't complete a login flow, so one that isn't signed in,
  including a called run, ends with the harness's error and status, except
  under OpenCode with no `MODEL` (see
  [MODEL under OpenCode](#model-under-opencode)). Sign an agent with a
  `PROMPT` in with `ap run <agent> -p ""`. <!-- waived: advice -->In CI, use
  `AUTH key`.
- The adapter never turns off a sign-in method the harness offers.
- With `AUTH login` or `AUTH token`, any code in the agent, including plugin
  code, can read the credential and send it anywhere the agent can reach.
  Under `NETWORK -`, that is the hosts you allowed and the harness's own,
  other sites those servers also serve (see the limits under
  [NETWORK](#network)), and anywhere an agent it may call can reach (see
  [POLICY](#policy)). Under `NETWORK +`, it is anywhere.

### SHARE

```
SHARE <src> [<dest>] [rw | ro]
```

`SHARE` gives the agent a live view of a host file or directory while it
runs.

```
SHARE ./references
SHARE ./data /data
SHARE /var/log/output.log rw
SHARE ~/notes ro
```

| Mode | Agent writes | Your files |
|---|---|---|
| copy-on-write (default) | Allowed; kept on your host as the run's pending changes | Unchanged until `ap apply` |
| `rw` | Allowed | Changed immediately |
| `ro` | Fail with a read-only error | Unchanged |

How it works:

<!-- waived: pointer -->
- [Paths](#paths) says where a share appears in the guest, and
  [Grants](#grants) says which shares need your approval.
- A missing `<src>` is an error, at build time and at run time. `ap build`
  records whether `<src>` is a file or a directory, and a run fails if that
  changed, because it can change the working directory (see [Run](#run)).
- The agent sees only what is under the share's root. A symlink inside the
  share appears to the guest as a symlink and is resolved inside the guest,
  never on your host, so it can't reach host files outside the share.
- A directory that `ap` makes in the agent's home to hold a share or
  persisted state belongs to the agent, so the agent can write beside it.
- If a program on your host replaces a file that you share by itself, instead
  of changing it, as some editors do when they save, opening it in the agent
  fails with a `Stale file handle` error until the next run.
- The agent can't remove or rename a shared file, which fails with a
  `Device or resource busy` error.
- In a copy-on-write share, once the agent has written a shared file, it
  keeps its own copy, even if a program on your host replaces or removes
  yours.
- In a copy-on-write share, `stat` on a shared file that you replaced, and
  the agent hasn't written, still describes the file the run started with.
- Files the agent has not written show your changes live. The exception is
  the `.git` directory at the root of a copy-on-write share: everything in
  it except objects is captured when the run starts, so commits you make
  during the run don't move `HEAD` under the agent. If git changes `.git`
  on your side while it is captured, it is captured again. If it keeps
  changing, the run fails to start and says so. Objects are read live,
  which keeps the capture small in a large repository, so pruning objects
  on your side during a run can remove ones the agent needs. The files that
  Git LFS keeps in `lfs/objects` of that `.git` directory, or of a submodule's
  git directory in it, count as objects.
- Tracked files stay live, so a commit, pull, or branch switch on your side
  during a run looks like uncommitted changes to the agent.
- In a linked worktree, `.git` is a file that points outside the share, so
  git doesn't work inside the guest, and `ap apply` applies files rather
  than a branch. Share the main working tree if the agent needs git.
- In a copy-on-write share, renaming a directory that holds your files, or
  making a hard link, fails with an `Invalid cross-device link` error, as it
  does in overlayfs, so tools copy instead.
- File locks pass through to the host.
- A lock that would wait for another holder fails at once with an
  `Operation not supported` error, because the agent's machine waits for
  each answer from your host.
- An agent's first POSIX lock on a file fails if the name the agent last
  reached the file by is gone.
- In a copy-on-write share, when you replace a file that the agent has
  open for reading, the agent keeps reading the file it opened, and its
  locks stay on that file.
- In a copy-on-write share, when you remove a file that the agent has open
  for reading, the agent keeps reading the file it opened.
- In a copy-on-write share, `fstat` on a file that the agent has open for
  reading, and hasn't written, describes the file it opened, after you
  replace or remove that file.
- In a copy-on-write share, `fstat` on a file that the agent has open still
  describes that file, after the agent removes it or renames another over it.
- In a copy-on-write share, the agent can still change the mode and times of
  a file that it made or changed, and has open, after it removes that file or
  renames another over it.
- In a copy-on-write share, once you replace or remove a file that the agent
  has open for reading, and hasn't written, changing its mode or times
  through the open file fails.
- In a copy-on-write share, `stat` on a directory that a process works in or
  has open still describes that directory, with a link count of 0, after the
  agent removes it or renames another over it.
- In a copy-on-write share, once the agent removes a directory that a process
  works in or has open, or renames another over it, the directory lists
  nothing, and the agent can still change its mode, and its access and
  modification times, but its change time stays the same.
- In an `ro` or `rw` share, `fstat` on a file the agent holds open fails
  once the name the agent last reached the file by is removed, unless the
  file has no name left and the agent removed its last name in that share.
- In a copy-on-write share, a file or a directory keeps its inode number,
  even once the agent changes or renames it.
- In a copy-on-write share, when the agent changes or renames a file that has
  other hard links, the file keeps its inode number, and the other links get a
  new one.
- In an `ro` or `rw` share, files on different filesystems or btrfs
  subvolumes of your host never have the same inode number.
- In an `ro` or `rw` share, a file with the same device number on your host
  as the share's root keeps its inode number, if that is below 2^40.
- In an `rw` share, the agent can give back a mode it took away from a
  file or a directory, while the agent's kernel still holds the file in its
  cache.
- In an `rw` share, the agent can change the mode and times of a file or a
  directory it can't read, if you own it and its group is your primary
  group, as you can on your host. On a host that doesn't let you make a
  user namespace, it can't.

In `rw` shares, the files your host acts on are read-only to the agent.

- An entry named `Agentfile` or `Agentfile.lock` can't be created, changed,
  removed, or renamed, so an agent can't change what a later build does.
- An entry named `.git` can't be created, removed, or renamed, and when it
  is a file (as in worktrees), it can't be changed.
- In every git directory, including `.git/modules/*` and
  `.git/worktrees/*`, these are read-only, because git runs hooks and
  configured commands on your host: `config`, `config.worktree`,
  `commondir`, `gitdir`, and `hooks/`.
- Beneath `.git/modules` and `.git/worktrees`, every directory counts as a
  git directory, because a submodule's name can hold `/`.
- A directory that holds `HEAD`, and either `commondir` or both `objects`
  and `refs`, is a git directory too, because that is how git finds a bare
  repository. None of those entries can be removed or moved out of it.
  Its `modules` and `worktrees` are protected as they are in `.git`. Your
  filesystem decides whether it holds those entries, so on one that tells
  case apart, `head` isn't `HEAD`.
- Anywhere else, the agent can't make the entry that would complete that
  set, so nothing the agent wrote becomes a bare repository.
- A directory or a symlink can't be moved or linked beneath
  `.git/modules` or `.git/worktrees`, or to `modules` or `worktrees` in a
  git directory, and no symlink can be made in those places, so nothing
  the agent wrote becomes a git directory.
- Names match case-insensitively, as they do on macOS filesystems. Trailing
  dots are ignored too, as they are on vfat and exFAT filesystems.
- A second name in the same directory for one of these entries is protected
  as that entry is, such as `AGENTF~1`, the short name that vfat gives
  `Agentfile`.
- On vfat, a new name counts as the short name that vfat could give it, such
  as `co nfig`, which opens as `config` too when vfat is mounted with
  `nonumtail`.
- On vfat, `İ`, `ı`, and each run of bytes that aren't UTF-8 count as an `i` in
  a new name, because in some of vfat's character sets a name with one of them
  opens with an `i` too.
- On a drive mounted as `msdos`, a new name that is cut to the same name as one
  of these entries counts as that entry, such as `agentfilxyz` for `Agentfile`.
  So does one that differs from that only in the dot at its start, such as `git`
  for `.git`, because with `dotsOK=yes` the two can open as one.
- A file with more than one hard link can't be changed in place in an `rw`
  share, because another of its names may be one of these.
- A change these rules refuse fails with an `Operation not permitted`
  error.

Anything else the agent changes in an `rw` share, it changes for real,
including files your tools run later, such as build scripts and hooks kept
in the working tree. <!-- waived: pointer -->[`PERMISSIONS`](#permissions) can
protect specific files.

The agent can't make a device, a FIFO, or a socket in an `rw` share, change
a file's owner, or set an extended attribute.

In a share, what your user owns on your host appears owned by the agent's
user, and what your primary group owns appears owned by the agent's group.
Any other owner appears as uid or gid 65534, `nobody`. A share never changes
who owns a file on your host.

**Bringing changes back.** Unapplied copy-on-write changes are kept per run,
and they survive the end of the run until you apply or discard them. Before
`ap run` exits, it writes each file the agent changed in a copy-on-write share
to disk, apart from git-ignored ones, so that a power loss after the run can't
empty one that `ap apply` then applies. It also writes the list of the agent's
changes there, deletions and renames included, so that `ap diff` still shows
them after a power loss. The next run starts from your current files, not from
earlier unapplied changes. If a run is killed while the agent
renames a file or directory in a copy-on-write share, `ap diff` and `ap apply`
still read the run, and find the rename either made or not made. If a run is
killed while the agent deletes a file or an empty directory in a copy-on-write
share, its pending changes have the deletion either made or not made.

When `ap` reads git state that an agent wrote, here or in a persisted
repository, it reads refs, objects, the index, and ignore files with its
own code. It reads refs from loose files, `packed-refs`, and reftable. It
never runs that repository's hooks or uses its config or attributes, because
those can run commands.

- `ap diff <agent | run>` shows what changed, during a run or after it.
  - It prints a unified diff of each changed text file against your file as
    it is now, in the form `git diff` prints.
  - A binary file, a mode change, and a symlink each get one line instead.
    So does a file that `ap apply` would skip, other than a git-ignored one,
    and the line says why.
    A mode change line shows any change to a file's permission bits.
    A directory gets no line of its own, as in `git diff`, except as below
    for one that you can't list or search.
    A file of yours that is special, or that you can't read, gets one line
    that says so when the agent changed, removed, or replaced it, before all
    that the agent has there.
  - For a share whose root holds a `.git` directory, the first line says how
    many commits the branch would carry. It counts the commits the agent's
    `HEAD` reaches that your repository doesn't have. If `ap` can't read the
    agent's history, the line says why instead.
  - Each path is relative to its share's root. When a run has more than one
    copy-on-write share, each share's changes start with a line that names
    its root. A shared file is its share's root, and its path is its name.
  - It uses no pager and no color.
  - It exits 0 whether or not anything changed.
  - If a file the agent wrote is gone, or is now a directory, when `ap diff`
    gets to it, `ap diff` reads the share again at least once before it fails.
  - It holds at most 16 MiB of the diff in memory, and prints a longer one as
    it reads the share. If it reads the share again after that, it shows only
    what it hasn't shown yet. When it can't read a share, it prints nothing if
    none of the diff is out yet, and otherwise ends after a whole change.
  - When your version of a text file and the agent's hold more than 4,000,000
    lines in all, the diff shows one change, from the first line that differs
    to the last.
- `ap discard <agent | run>` throws the changes away. With nothing pending,
  `ap discard` does nothing and exits 0.
- `ap apply <agent | run>` brings them back.
  - When the share's root on your host holds a `.git` directory, the agent's
    commits, and the files it wrote but didn't commit, land as a new branch,
    `ap/<agent>/<run>`, imported as git objects and checked with `git fsck`.
    The branch starts from the commit your `HEAD` was at when the run
    started. If the agent's history no longer descends from that commit, or
    the repository had no commits, the branch is the agent's history as it
    stands. When the agent's `HEAD` names no commit, or the commit your
    `HEAD` was at when the run started, and the agent left no files
    uncommitted, there is no branch. Your working tree, hooks, and config
    are not touched. Neither are your `HEAD` and your index. An `ap apply`
    stopped after it wrote the branch leaves it. A later `ap apply` of the
    run takes the branch, as it stands, as the import while it names the
    commit that the last `ap apply` to write it gave it. Otherwise, if the
    branch already exists, `ap apply` refuses the import, says so, and
    everything stays pending.
  - Before the agent's objects or the branch move in, `ap apply` writes the
    objects to a quarantine directory and runs your host's
    `git fsck --strict` on them, against your repository. It never runs
    `git` on anything else the agent wrote.
    An `ap apply` stopped before it wrote the branch leaves everything
    pending, and a later one imports the whole branch or none of it.
  - When the share's root is on vfat, `ap apply` refuses the branch import if a
    directory in any commit it would import holds a name that could open as
    `.git` as a new one, even one that you have too, says why, and everything
    stays pending. That doesn't count a directory that your repository already
    has as a git object.
  - `ap apply` also refuses the branch import if the root directory of a commit
    it would import holds a second name of your `.git`, such as `GIT~2` on vfat,
    or `git` when vfat is mounted with `nonumtail`, says why, and everything
    stays pending. The same goes for each other directory of such a commit in
    which you have a `.git`, such as that of a repository inside the share. To
    find such a name, `ap apply` looks up at most a million paths of those
    commits in your directories, and 64 MiB of them, and past that, it refuses
    the branch import, says why, and everything stays pending. A directory
    counts toward both limits once for each version of it that those commits
    hold. Where they hold the same directory in more than one place, every path
    in it counts again for each place after the first.
  - The files the agent wrote but didn't commit land as one last commit on
    the branch. When nothing is uncommitted, there is no such commit. Its
    author and committer are `Agent+ <ap@localhost>`, its subject is
    `Uncommitted changes from <agent>/<run>`, and its time is when `ap apply`
    ran, in UTC.
  - A file that the agent never changed or removed, or that `ap apply` skips,
    git-ignored ones included, is in the last commit as the agent's `HEAD`
    holds it, so a change you made to it during the run is left out.
  - Where the agent's `HEAD` holds a directory with a git-ignored file in
    it, and the agent wrote a file or symlink in its place, `ap apply`
    skips that file and says why. Instead, the last commit holds the
    directory as if the agent had deleted it, so its git-ignored files are as
    that `HEAD` holds them.
  - Where the agent's `HEAD` holds a git-ignored file, and a directory is in
    its place in the share, `ap apply` skips each file and symlink the agent
    wrote in that directory, and says why.
  - Where the agent's `HEAD` holds a submodule, and a directory is in its place
    in the share, `ap diff` and `ap apply` skip each file the agent changed in
    that directory, and say why, because a branch holds only a submodule's
    commit.
  - Where the agent wrote an object, such as a commit, in a submodule's git
    directory beneath `.git/modules`, `ap diff` and `ap apply` skip that
    directory, and say why.
  - With no `git` on your host, or in a repository whose object format isn't
    SHA-1, `ap apply` refuses the branch import, says why, and everything
    stays pending.
  - `ap diff` reads the tree of the agent's `HEAD` in each directory that
    holds a path the agent changed, and beneath each directory the agent
    deleted or replaced with a file or symlink. `ap apply` reads it there,
    and then reads it again, there and beneath each directory the agent
    deleted.
  - `ap diff` and `ap apply` read the agent's git state within these limits:

    | What they read | At most |
    |---|---|
    | Each object, each pack index, `HEAD`, each loose ref, `packed-refs`, and the list of the tables in the reftable | 512 MiB each; nothing of a larger file, and only the start of a larger object |
    | All the pack indexes, all the tables in the reftable, and all the ref names in those tables, with each name counted in full | 512 MiB for each of the three; none of the pack indexes when they are larger than that in all |
    | All the objects read to walk the history of `HEAD`, and then all those read for its tree | 64 GiB for each of the two |
    | The paths in the tree of `HEAD`, each time it is read | A million paths, 64 MiB of paths in all, and 1024 bytes for each path |

    Past any of these limits, or at an entry in the tree of `HEAD` whose name
    is empty, `.`, or `..`, or holds a `/`, `ap diff`'s first line says why,
    and `ap apply` refuses the branch import, says why, and everything stays
    pending.
  - Toward the 64 GiB, an object that a pack holds as a delta counts with that
    delta and every object and delta beneath it, each time it is read. Each
    object, with its delta, counts as at least 16 KiB. Each block of
    compressed data after the first in an object or a delta counts as 4 KiB
    more, each time it is read.
  - `ap diff` and `ap apply` skip each file the agent wrote that is larger
    than 512 MiB, say why, and read none of it.
  - `ap diff` and `ap apply` skip each file and symlink the agent wrote at a
    path too long for your host, and say why.
  - Otherwise, changed, added, and deleted files are applied to your files,
    even if a repository lies above or below the share. Where a file changed
    on your side after the agent first changed it, or you changed or added one
    after the agent removed or replaced a directory above it, the agent's
    change to that file is not applied, `ap apply` reports it, and it stays
    pending. The same holds for a file or symlink that the agent wrote in place
    of your directory, if you changed or added a file in the directory, at any
    depth, after the agent emptied it, or changed the directory itself, such as
    by removing a file directly in it. Your directory then stays, even with
    nothing left in it. A directory in it that you changed or added counts as
    a file there does.
  - A shared file is applied as a file, even if a `.git` directory or a
    `.gitignore` file lies beside it, because neither is in its share.
  - If you can read a file of yours larger than 512 MiB, `ap diff` shows it
    as a binary file.
    Neither it nor `ap apply` reads such a file to compare it with the
    agent's.
  - Nothing is ever applied under a path component that matches `.git`
    case-insensitively, in any repository, including nested ones.
    That counts the names along the share's own path on your host, so
    nothing is applied to your files in a share at or beneath a `.git`
    directory.
  - A second name in the same directory for your `.git` counts as `.git`,
    such as `GIT~1`, the short name that vfat gives it.
  - Nothing is applied to your files at or beneath a directory that
    holds `HEAD`, and either `commondir` or both `objects` and `refs`,
    because that is how git finds a bare repository. That counts what you
    have there and what the agent made there, with the agent's names
    matched case-insensitively, so nothing the agent wrote becomes a bare
    repository.
  - As in an `rw` share, a name matches `.git` or one of those entries
    without its trailing dots, and without the code points that macOS
    filesystems ignore. The names of the directories above one of those
    entries match the same way, and however their accented letters are
    encoded, so what the agent made in `x` and in `X.` counts as in one
    directory.
  - On vfat, a new name that could open as `.git` counts as it, as in an `rw`
    share.
  - On vfat, each name that the agent wrote at or beneath counts as the one of
    those entries that it could open as, such as `H EAD`, which opens as
    `HEAD` too when vfat is mounted with `nonumtail`. That holds even where
    you have an entry of that name, because vfat can shorten the name anew
    when `ap apply` replaces it.
  - Where your filesystem takes two other names for one directory, as vfat
    does a long name and its short one, `ap apply` counts what already landed
    there under either name, so it completes no bare repository. As an
    exception, `ap diff` shows a file skipped for that reason as a change,
    because it can't tell before anything lands.
  - Symlinks are never followed. A symlink is applied only if its target
    stays inside the share. `ap apply` skips a symlink whose target has `..`
    after a name, such as `a/../b`, and says why, because a later run could
    make `a` a symlink. Special files are never applied.
  - Git-ignored files are neither shown nor applied. `ap diff` and
    `ap apply` report how many files they skipped, and why.
    Your `.gitignore` files in the share decide which files are
    git-ignored, and ones the agent wrote don't. `ap diff` counts them
    across every share.
    If you can't read a `.gitignore` file that is in no ignored directory,
    `ap diff` and `ap apply` fail and name it, and that share's changes stay
    pending, when the agent changed anything in its directory, at any depth
    and outside the share's own `.git`, or removed or replaced that directory
    or one above it.
    Otherwise, both go on without it, and neither mentions it. One in a
    directory that you can't search counts as one that isn't there.
  - A directory in the share, outside `.git`, that you can't list or search
    stops neither `ap diff` nor `ap apply`. Neither mentions it, unless the
    agent removed or replaced it or a directory above it, or changed
    something in it that you can't look up. `ap diff` and `ap apply` skip
    each such change, and say why. It stays pending, with all that the agent
    wrote in a directory it replaced. A git-ignored directory that you can't
    list or search counts as one git-ignored file. As an exception, where the
    share's root holds a `.git` directory, the changes land on the branch, and
    `ap diff` shows them after a line that says why it can't show yours.
    `ap apply` skips a symlink whose target names something in a directory you
    can't search, and says why. A change in a directory that you can search
    and write in, but not list, is shown and applied as any other is, whether
    the directory is in the share or holds a shared file.
  - Where your directory holds a git-ignored file, a `.git` entry, or a bare
    repository, at any depth, and the agent wrote a file or symlink in its
    place, `ap apply` skips that file and says why, unless the directory
    changed on your side. The directory stays, with its git-ignored files and
    repositories, as if the agent had deleted it.
  - Where the agent removed or replaced your directory, `ap apply` leaves
    each directory at or beneath that path that you changed or added since,
    even an empty one, whatever it does with the agent's change there.
  - `ap apply` makes a directory only to hold what it applies, and gives
    each file it writes and each directory it makes the permission bits
    the agent gave it.
  - An `ap apply` killed while it writes a file can leave a copy of it in
    the same directory, until the next `ap apply` of the run, or an
    `ap discard`, `ap rm --force`, or `ap reset --force` that throws the run's
    changes away, removes it, if it is still there. When one that throws the
    changes away, or an `ap apply` that imports a branch, can't remove the
    copy, it says why, exits 1, and keeps the run's changes pending. When
    any other `ap apply` can't remove the copy, the write of the file it is a
    copy of fails, so that file stays pending, even if it was applied already
    or is skipped.
  - When an `ap apply` was stopped, neither `ap diff` nor the next `ap apply`
    of the run reports a file it applied as changed on your side, unless you
    changed it since. A file of yours that it was about to apply counts as
    one it applied if it is the same as the agent's or, where you can't read
    it, if it took the place of what you had, with the agent's permission
    bits and size.
- `ap apply` and `ap discard` fail while the run is active. After `ap apply`,
  the only changes still pending are ones it couldn't apply, because they
  changed on your side too, you can't reach them, or a write failed, and
  `ap discard` removes them. If the branch import fails, everything stays
  pending. `ap apply` exits 1 if anything stays pending.
- `ap apply`, `ap discard`, `ap rm`, `ap reset`, and `ap build --replace` take
  turns, even for different runs, because two runs can change the same file, and
  none may delete or move what an `ap apply` is landing or still uses. One that
  waits for its turn says so on standard error, even if it then succeeds.
- A name means an agent in the store if there is one, and a run otherwise.
  `ap` never gives a run the name of an agent in the store.
- With an agent name, `ap diff`, `ap apply`, and `ap discard` act on its
  single run with pending changes. If several runs have pending changes,
  each command lists them and exits 1, without a prompt. The list is newest
  first. A run has pending changes once its agent changes a file in a
  copy-on-write share, even if it changes the file back.
- If a run's record no longer says which agent it started, or when, `ap diff`,
  `ap apply`, and `ap discard` of an agent leave that run out, and name it on
  standard error if it has pending changes. With that run's own name, they act
  on it, but `ap diff` and `ap apply` fail if the root of one of its
  copy-on-write shares holds a `.git` directory, because the branch would have
  no name. `ap build --replace` leaves that run's pending changes as they are.
- `ap rm` and `ap reset` delete pending changes too, so they refuse while an
  agent has any, unless you pass `--force`.

`ap run --share <directory>` adds a copy-on-write share for a single run.
It can appear once and takes no destination: the path resolves against your
current directory, it maps to `~/<directory name>`, and it becomes the
working directory, ahead of any `WORKDIR` in the Agentfile. The run fails if
the share's destination overlaps another one, if the path isn't a directory, or
if its name is missing, as for `/`, or isn't UTF-8.

### WORKDIR

```
WORKDIR <path>
```

`WORKDIR` sets where the harness starts.

```
SHARE ./app
REPO torvalds/linux
WORKDIR ~/app/packages/web
```

<!-- waived: vendor -->
Harnesses read project instructions, settings, and MCP servers from their
working directory, so where they start decides which project they
see. <!-- waived: pointer -->[Run](#run) says where a harness starts without
`WORKDIR`, or with `ap run --share`.

<!-- waived: pointer -->
[Harnesses](#harnesses) says what each harness does differently.

- `<path>` is a guest path (see [Paths](#paths)).
- A path that isn't a directory when the run starts fails the run, and the
  error names it. `ap` doesn't create it.

### PERSIST

```
PERSIST sessions | home
```

`PERSIST` names the state that survives between runs.

```
PERSIST sessions
```

<!-- waived: pointer -->
[Harnesses](#harnesses) says what each harness does differently.

- Only `PERSIST home` keeps the rest of what a harness writes, such as the
  prompts you typed (`~/.claude/history.jsonl` and `~/.codex/history.jsonl`)
  and Claude Code's file snapshots for
  rewinding. <!-- waived: pointer -->Under Claude Code, this differs, as
  [AUTH under Claude Code](#auth-under-claude-code)
  says. <!-- waived: pointer -->Under OpenCode, this differs, as
  [MODE under OpenCode](#mode-under-opencode)
  says. <!-- waived: pointer -->Under Antigravity, this differs, as
  [PERSIST under Antigravity](#persist-under-antigravity) says.
- Persisted state lives in the store, under the agent's name, together with
  the sign-in from `AUTH login`. It survives rebuilds. `ap reset <agent>`
  deletes it. <!-- waived: pointer -->[Grants](#grants) says where an image
  with no local Agentfile keeps it.
- Only `AUTH login` persists a sign-in.
- While a run lasts, the store also holds files that it doesn't keep: with
  `PERSIST home` and no `AUTH login`, the harness's login files, and with
  `AUTH login` and no `PERSIST home`, the rest of what the harness writes in
  the directory of its sign-in, such as `~/.claude/history.jsonl`. `ap run`
  removes the files that it doesn't keep when the run ends, and the next run
  of the agent removes what an ended run left, such as the login files when
  `ap run` was killed, or any of them when your host
  crashed. <!-- waived: pointer -->Under Claude Code, this differs, as
  [AUTH under Claude Code](#auth-under-claude-code)
  says. <!-- waived: pointer -->Under OpenCode, this differs, as
  [MODE under OpenCode](#mode-under-opencode)
  says. <!-- waived: pointer -->Under OpenCode, this differs, as
  [PERSIST under OpenCode](#persist-under-opencode) says.
- With `PERSIST home`, the home keeps the sign-in from `AUTH login`, so you
  sign in again after you add `PERSIST home`, and a run after you remove
  `PERSIST home` has the sign-in from before. Removing `AUTH login` deletes
  the sign-in from the home, and the rest of the home stays.
- Two directories with the same name both appear as `~/<name>` in the guest,
  and `ap` puts the right history in place when the run
  starts. <!-- waived: pointer -->Under OpenCode, this differs, as
  [PERSIST under OpenCode](#persist-under-opencode) says. A run whose working
  directory isn't a share uses one history for the agent.
- A working directory inside a directory share, such as a `WORKDIR` in a
  subdirectory of one, uses that share's
  history. <!-- waived: pointer -->Under OpenCode, this differs, as
  [PERSIST under OpenCode](#persist-under-opencode) says.
- Persisted state is readable by everything in the guest, except what a
  `-read` rule denies (see [PERMISSIONS](#permissions)).
- If a run is killed while the agent renames a file or directory, the next
  run finds the rename either made or not made.
- If a run is killed while the agent deletes a file or an empty directory,
  another run finds the deletion either made or not made.
- Concurrent runs of the same agent share the sign-in and its
  sessions. <!-- waived: pointer -->Under OpenCode, this differs, as
  [PERSIST under OpenCode](#persist-under-opencode)
  says. <!-- waived: pointer -->Under Antigravity, this differs, as
  [PERSIST under Antigravity](#persist-under-antigravity) says. When another
  run renames a file or directory, a run sees it removed and made again at the
  new name, with a new inode number. File locks pass through to the host, so a
  harness's own locks work across runs. <!-- waived: vendor -->Those locks
  protect the file, not the token exchange, so two runs can still race a
  refresh.
- `fstat` on a file in persisted state that a run has open still describes
  that file, after any run of the agent removes it or renames another over it.
- In persisted state, a run can give a file or a directory the owner it already
  has, which changes nothing, even after that run removes it or renames another
  over it while a process works in the directory or has the file open.
- Without `PERSIST home`, a file or a directory in persisted state keeps its
  inode number while a run lasts, even once the agent changes or renames it.
- With `PERSIST home`, a file or a directory that the agent makes in the home
  keeps its inode number while a run lasts, even once the agent changes or
  renames it, if its inode number on your host is below 2^62.
- With `PERSIST home`, a file of the image in the home can get a new inode
  number once the agent changes it, and a directory of the image can get one at
  any time.
- With `PERSIST home`, a file or a directory of the image that the agent hasn't
  changed has an inode number above 2^63 in the home, so a program that reads
  the number as a double can take two of them for one.
- While job control suspends one run of an agent, the agent's other runs
  still reach the persisted state.
- With `PERSIST home`, a second run of the agent fails while one is active, and
  the error names the active one. Files the adapter manages (the harness binary
  and its generated configuration) are regenerated from the image on every run.
  For other files that both the agent and a rebuild changed, the agent's version
  wins. A repository from `REPO` counts as one file here (see [REPO](#repo)). A
  share isn't part of a persisted home: its destination always shows the share,
  and its changes follow [SHARE](#share).
- With `PERSIST home`, a run fails, and names the path, when the home has a
  symlink on the way to a share's destination or to a file the adapter
  manages, or a file above one.
- A persisted home keeps whatever a run leaves in it, such as `.bashrc`, a
  program in `~/.local/bin`, or harness settings that the adapter doesn't
  manage, and that can run code in every later run, with the same
  grants. <!-- waived: pointer -->Under Antigravity, this differs, as
  [PERSIST under Antigravity](#persist-under-antigravity) says.
- `ap run --resume <agent>` resumes the harness's latest session for that
  directory, by session ID, so a headless session counts
  too. <!-- waived: pointer -->Under Antigravity, this differs, as
  [PERSIST under Antigravity](#persist-under-antigravity) says.
  `ap run --resume` needs `PERSIST sessions` or `PERSIST home`. It fails if
  that directory has no session, or if another run of the agent is active in
  it. A resumed run ignores `PROMPT`, and takes `-p` and `-i` as any other run
  does (see [Run](#run)). A session continues on the agent's current image,
  even after a rebuild.

### PERMISSIONS

```
PERMISSIONS +read:<path> | -read:<path>
PERMISSIONS +write:<path> | -write:<path>
```

`PERMISSIONS` decides which files in shares and in persisted state the
agent can read and write. `ap`'s filesystem serves those files and enforces
the rules on your host, so they hold for every process in the guest,
whichever harness runs: the harness, plugin code, and any script the agent
starts. A rule for a guest path outside every share and persisted state is
an error that names the path, at build time and at run time.

```
SHARE . rw
PERMISSIONS -write:.husky
PERMISSIONS -write:.github/workflows
PERMISSIONS -read:.env
```

- By default, everything inside the guest is allowed.
- A rule covers its path and everything under it. There are no wildcards.
- The most specific rule wins, as in [NETWORK](#network): a longer path
  beats a shorter one, and two rules for the same path and access with
  opposite signs resolve to deny.
- `<path>` is a guest path. A relative path resolves against the working
  directory (see [Run](#run)), so `.env` follows the project the agent is
  working in. When `ap run --share` moves the working directory, a relative
  rule applies in both places, so `--share` can't lift it. Use `~/` or `/`
  for anything else.
- `read` covers reading or running a file and listing a directory. `write`
  covers creating, changing, renaming, and removing. A denied access fails
  with a permission error. In an `ro` or `rw` share, a change that `SHARE`
  refuses too fails with the error that `SHARE` gives it.
- Rules apply to a file's real path, so a symlink can't get around them.
  A rename or a hard link fails if it is from or to a path that a `read` or a
  `write` rule denies, or a path above one, and so does creating a symlink at
  such a path, because a file would otherwise leave its rule behind.
- A `-` rule also covers what its path leads to through symlinks in shares,
  as they are when the run starts, and the path after each symlink on the
  way. So if `.github` is a symlink to `ci/github`,
  `-write:.github/workflows` covers `ci/github/workflows` too. A `..` after
  a missing entry or a file goes up from it as from a directory, because the
  agent could make one there. What a symlink leads to outside every share
  and persisted state holds none of your files, so it adds nothing to the
  rule. A `+` rule doesn't follow symlinks, so a symlink the agent made
  can't widen what it allows.
- A `-write` rule also covers what each symlink in a share beneath its path
  leads to, in the same way, and so on beneath that. So if `docs/api` is a
  symlink to `../generated/api`, `-write:docs` covers `generated/api` too.
  There, the rule is only as specific as its own path, or as what that path
  leads to, so a `+write` rule for a longer path wins. `ap` doesn't look for
  symlinks in what such a `+write` rule covers, because the agent could have
  made them. The run fails if `ap` can't list a directory that it looks for
  symlinks in, unless your user can't go through that directory either.
- A `-` rule follows the symlinks in persisted state in the same way, both
  those that an earlier run left and those that come from the image. So when
  an earlier run left `~/notes` as a symlink to `~/private` in a persisted
  home, `-read:~/notes/key` covers `~/private/key` too.
- In persisted state, a `-read` rule doesn't hide a file that comes from the
  image until the agent changes it. No rule covers the files the adapter
  manages there, which come from the image on every run (see
  [PERSIST](#persist)).
- In persisted state, the rules don't bind how `ap` sets the run up before
  the harness starts, so a rule that stops the harness from writing its own
  state doesn't stop the run from starting.
- Paths in a share match the way your host's filesystem does, so on macOS,
  `-read:.env` also covers `.ENV`.
- On vfat, a `-` rule for a path in ASCII also covers a new name that could open
  as that path, such as `se cret`, which opens as `secret` too when vfat is
  mounted with `nonumtail`.
- On exFAT, a rule also covers a new name that is its path with dots after it,
  such as `secret.` for `secret`, because exFAT cuts those dots off.
- On a drive mounted as `msdos`, which cuts each name to 8 bytes and an
  extension of 3, a rule also covers a new name that is cut to the same name as
  its path, such as `secret.txt.x` for `secret.txt`. There, a `-` rule also
  covers such a name with a dot before it, such as `.secret` for `secret`, or
  without the one that its path has, because with `dotsOK=yes` the two can open
  as one file.
- In a directory that your user can't go through when the run starts, a `-`
  rule for a path in ASCII also covers a new name, or a file with more than one
  hard link, that could open as that path on another filesystem, such as `.ENV`
  for `.env`. There, a `+` rule covers a new name only as its path spells it.
- The same holds in a directory that your user can go through but not list when
  the run starts, unless the filesystem's type, or what a rule names there,
  shows whether case matters. `ap` treats a directory beneath one of these, on
  the same filesystem, as it treats that one. In each, a `-` rule for a path
  outside ASCII also covers a name that could open as that path in the same way,
  such as `CAFÉ` for `café`.
- In a directory whose names don't match byte for byte, access to a file also
  fails while `ap` can't tell whether a rule names it, such as once your user
  can't go through that directory.
- A `+` rule only allows again what a broader `-` rule denied. It can't make
  an `ro` share writable, or open the files that `SHARE` keeps read-only.
- A `+write` rule for a path in an `ro` share, or for one of the files that
  `SHARE` keeps read-only in an `rw` share, gets a build warning that names
  the rule, because it can't make them writable.
- The build judges a relative rule's path against the working directory of
  a run without `--share`.

`PERMISSIONS` grants nothing on your host, so it needs no approval. It sees
files, not commands, so it can't express a rule like "no `git push`".

### PORT

```
PORT <guest port> [<host port>]
```

`PORT` forwards a TCP port from the guest to the host, so you can open a
server the agent starts in your own browser.

```
PORT 5173
PORT 8080 9000
```

- The host side binds to `127.0.0.1` only. The guest side connects to the
  guest's loopback interface, so a server that binds only `localhost`, as
  Vite does by default, works.
- When the harness exits, the run's end waits for what the server sent on
  each forwarded connection to reach your client, for 5 seconds at most. If
  you stop the run before the harness exits, those 5 seconds count from
  `ap stop`.
- Without `<host port>`, `ap` uses the same number, or the next free port
  if it is taken, and prints the URL.
- Any other port that `ap` can't bind, such as a taken `<host port>`, or one
  below 1024 that your user may not bind, is an error.
- `PORT` is not a [grant](#grants), so it needs no approval.

### NETWORK

```
NETWORK + | -
NETWORK +<rule> | -<rule>
```

`NETWORK` decides which destinations the agent can reach. `+` allows and `-`
denies.

**Default.** A bare `NETWORK +` allows every destination that no rule
denies, including your local network, services listening on your host's
network addresses, and cloud metadata endpoints when the host runs in a
cloud. A bare `NETWORK -` denies every destination that no rule allows.
Without a bare rule, the default is `-`. `true`, `yes`, and `1` mean `+`;
`false`, `no`, and `0` mean `-`. Two bare rules that disagree are an error.

<!-- waived: label -->
**Rules.**

| Kind | Example | Matches |
|---|---|---|
| Host | `+kagi.com`, `+github.com:22` | `kagi.com` and its subdomains, on any port or the given port |
| IP or CIDR | `-1.1.1.1`, `+10.1.0.0/16`, `-[2606:4700::]/32:443` | Connections to those addresses, on any port or the given port |
| URL prefix | `+https://github.com/jgabor/agent-plus` | That scheme and exact host, and paths under that prefix |

- A URL rule's path ends where a path segment ends, so
  `https://github.com/jgabor/agent-plus` matches
  `https://github.com/jgabor/agent-plus/issues`, but never
  `https://github.com/jgabor/agent-plus.git` or
  `https://github.com/jgabor/agent-plus-evil`.
- Request paths are normalized (RFC 3986) before matching. A `-` URL rule
  compares the paths with every escape decoded, because many servers decode
  them all. So `-https://example.com/@private` denies `/%40private/x`. A `+`
  URL rule matches only the normalized path, so `+https://example.com/@public`
  doesn't allow `/%40public`. An escape counts as one byte of a path's length,
  so escaping a path never makes a rule longer. When the normalized paths of a
  `-` and a `+` URL rule differ only in what they escape, the `+` rule wins
  for each request that it matches.

What happens to a path with each of these shapes:

| Shape | Request under a host with URL rules | URL rule path |
|---|---|---|
| Encoded slashes (`%2F`) | Denied | Refused |
| A `.` or `..` segment, even written with `%2e` | Denied | Refused, because a normalized request path never has one |
| A path that doesn't start with `/` | Denied | Not applicable (a URL rule's path starts with `/`) |
| A `%` that two hex digits don't follow | Denied | Refused |
| An empty segment, as in `/a//b` (a path may end with one `/`) | Denied | Refused, because a request path with one is denied |
| A backslash, even escaped | Denied, because some servers read a backslash as a slash | Refused, because a request path with one is denied |
| A `;`, even escaped | Denied, because some servers drop a `;` and what follows it in its segment | Refused, because a request path with one is denied |
| A `#` in the request target or URL rule | Denied, because an HTTP request target can't have one, and some servers read what follows it as part of the path | Refused, because a URL rule has no fragment |

- IPv6 addresses go in brackets.
- Names match in any case, with or without a final dot. An IPv4-mapped IPv6
  address, such as `::ffff:1.1.1.1`, meets the rules for its IPv4 address as
  well as its own. A plain IPv4 address meets an IPv6 rule only when the rule
  is inside `::ffff:0:0/96`, so `10.9.0.1` meets `+[::ffff:10.0.0.0]/104`, but
  `1.1.1.1` doesn't meet `-[::]/0`.

**Evaluation.** The most specific matching rule wins, so line order never
matters. For each connection:

1. **Name decision.** Among URL and host rules that match the connection's
   name, take the most specific. A URL rule beats a host rule, a longer
   path beats a shorter one, and a host with more labels beats one with
   fewer. A rule with a port beats the same rule without one.
2. **Address decision.** Among IP rules that match the real destination
   address, take the one with the longest prefix. Prefixes compare in IPv6
   bits, so an IPv4 `/8` is as long as an IPv6 `/104`. A rule with a port
   beats the same rule without one.
3. If both decisions exist and disagree, deny. If only one exists, it
   decides. If neither exists, the default decides.
4. Two equally specific rules with opposite signs resolve to deny.

```
# Allows https://api.anthropic.com/v1/messages, on a harness host.
AGENT claude
# Denies https://api.openai.com/v1/responses, on a harness host of codex.
NETWORK -
# Allows https://github.com/torvalds/linux.
NETWORK +github.com
# Denies https://gist.github.com/x.
NETWORK -gist.github.com
# Allows https://codeberg.org/forgejo/forgejo/issues, while the default denies
# https://codeberg.org/other/repo.
NETWORK +https://codeberg.org/forgejo/forgejo
```

**Command line.** `ap run --network=<rule>` adds rules for a single run. A
bare rule on the command line replaces the Agentfile's default, and
command-line rules win ties against Agentfile rules. An Agentfile rule that
loses a tie this way decides nothing in that run. The checks that
`ap build` runs on `NETWORK` and `SECRET` rules run again on the merged
rules, and a failure fails the run.

**Harness hosts.** The hosts the harness needs for its model API and sign-in
stay allowed under `NETWORK -`, so an agent never loses its own
model. <!-- waived: pointer -->Under OpenCode, this differs, as
[NETWORK under OpenCode](#network-under-opencode) says. An explicit `-` rule
for such a host still wins. The hosts follow from `AGENT`, so the grants you
approve name the harness, not its hosts. <!-- waived: pointer -->Under
OpenCode, this differs, as [NETWORK under OpenCode](#network-under-opencode)
says. A build that changes the harness under `NETWORK -` asks
again, and names the hosts the new harness adds. It leaves out a host when an
approved host rule allows it on every port and no `-` rule, such as one for IP
addresses, denies a connection to it, unless it has a URL rule, a narrower `-`
rule beneath a `+` rule that covers it, or a secret bound to it, so with
`+api.openai.com` approved, a change to `AGENT codex` names only
`auth.openai.com` and `chatgpt.com`. When the approved rules allow every host
that the new harness adds, the build doesn't ask. These hosts are an
exfiltration path: code in the agent can send data to them with a key it brought
itself. With `AUTH key`, the proxy allows only requests that carry the key's
placeholder on the key's hosts. There, each header on the adapter's allowlist
that a request carries must hold only the placeholder, which in an
`Authorization` header can follow `Bearer` in any case, but never `Basic`. The
proxy also refuses a chunked request with trailers there, because they can hold
a key of their own. The server can get what came before the last chunk of such a
request, but never that chunk or the trailers. The other harness hosts stay an
exfiltration path.

<!-- waived: pointer -->
[Harnesses](#harnesses) says what each harness does differently.

**Your host.** Services on your host's loopback interface are reachable
only as `host.ap.internal`, and only when a `+` rule names it. The proxy
refuses any other connection whose real destination is a loopback or
unspecified address, including IPv4-mapped forms, and an IP rule can't
allow one.

**Cloud metadata and local addresses.** A host or URL rule, or a harness
host, never allows a connection whose real destination is a cloud metadata
address, including in IPv4-mapped form, or a local address. The IP rules
decide such a connection, or else the default, and a `-` host or URL rule
still denies it. So under `NETWORK -`, a name you allow reaches such an
address only when an IP rule allows the address too, as
`NETWORK +10.20.0.0/16` can for an internal name such as `git.corp.example`.

The cloud metadata addresses are the link-local blocks, `169.254.0.0/16` and
`fe80::/10`, and the addresses outside them where clouds serve metadata or
credentials: `100.100.100.200`, `168.63.129.16`, `fd00:ec2::254`,
`fd00:ec2::23`, `fd20:ce::254`, `fd00:c1::a9fe:a9fe`, `fd00:a9fe:a9fe::1`, and
`fd00:42::42`.

The local addresses are those that IANA's special-purpose address registries
mark as not globally reachable, multicast addresses, and each address on one of
your host's own interfaces at the time of the connection. An IPv6 address that
carries an IPv4 address, as IPv4-mapped, IPv4-compatible, NAT64
(`64:ff9b::/96`), and 6to4 (`2002::/16`) addresses do, is local exactly when
that IPv4 address is. When `ap` can't list your host's addresses, it counts each
address that a name resolves to as one of them.

<!-- waived: label -->
**Enforcement.**

- **DNS.** The guest's only resolver is inside `ap`. It answers a name only
  if a host or URL rule, the harness hosts, or the default could allow a
  connection to it. For a name it doesn't answer, it says that the name
  doesn't exist. For a name it answers, only an `A` query gets an address, and
  every other record type, such as HTTPS or SVCB, gets an empty answer, so
  clients can't use Encrypted Client Hello to hide the server name.
- **Attribution.** The resolver answers each name with its own address
  from a private pool, so `ap` knows which name every address belongs to.
  The pool never overlaps a `+` IP rule, and overlaps a `-` IP rule only
  when every private `/16` outside the guest's own network meets an IP rule.
  `+` IP rules that leave no private `/16` for the pool, such as `+0.0.0.0/0`,
  are a build error. A connection is attributed to the name behind the address
  it connects to, which is how host rules apply to traffic without a server
  name, such as SSH. A connection to an address in the pool that no name has is
  refused. If the pool runs out, a name that has no address yet gets a server
  failure, and every name keeps the address it has.
- **Name checks.** When a host or URL rule decides a connection, or when no rule
  decides one to a harness host, the attributed name must agree with whatever
  the protocol shows without decrypting: the TLS server name (SNI), or the
  `Host` header of plain HTTP. That includes a connection that the default
  allows to a harness host at a cloud metadata or local address. Any other
  connection skips this check, so under `NETWORK +`, clients that resolve names
  on their own (DNS over HTTPS, hard-coded addresses) keep working. For an
  address from the pool, the proxy resolves the name itself and connects only to
  the addresses it gets. It resolves through your host's resolver configuration
  as it is at each connection, which on Linux is `/etc/hosts` and the servers in
  `/etc/resolv.conf`, so a run follows your host to another network. On Linux, a
  name that your host resolves only through another source, such as a `.local`
  name through mDNS, gets no address. On a Mac, `ap` asks macOS's own resolver,
  so a name gets the addresses that other programs there get for it, such as
  those in `/etc/hosts`. There, a `.local` name gets the addresses that mDNS has
  for it, if macOS lets `ap` use the local network.
- **What the name check reads.** The proxy refuses plain HTTP that it can't
  check request by request: a request with no `Host` header or more than one, a
  `CONNECT` request or one whose target names a host, an `Upgrade` request, and
  a body whose length a server could read another way. When the guest sends
  nothing first, as in protocols where the server speaks first, the proxy
  connects after a quarter of a second, and checks the guest's first bytes when
  they come. On a connection that starts with text, TLS that starts where the
  text ends, as it does after `STARTTLS`, gets the same name check as TLS from
  the first byte. The text ends at its first control character other than tab,
  carriage return, or line feed.
- **Decryption.** The proxy decrypts TLS, with the per-run certificate
  authority, only where it must.
  - on hosts with URL rules, because the rules need the request path
  - under a broader rule of the opposite sign: with `+github.com` and
    `-gist.github.com`, on every TLS connection that `+github.com` allows,
    because a client can reuse one connection for several names. The
    default is never such a rule, so under `NETWORK +`, a `-` rule on its
    own never causes decryption. The narrower rule is a `-` rule that covers
    the connection's port: one for a name under the `+` rule's, a URL rule
    for the `+` rule's own name, or a rule for that name on one port when the
    `+` rule names no port.
  - on a hidden secret's bound hosts and on the hosts of `AUTH key`, to
    inject the value

  On a decrypted connection, the proxy verifies the upstream server's
  certificate and checks every request's host and path, including each
  request on a reused HTTP/2 connection (`:authority`). On a host with URL
  rules, traffic that isn't HTTP is denied. TLS that the proxy decrypts and
  that doesn't carry HTTP is denied, because the proxy can't check the names
  in it. On a host that the proxy decrypts for a rule, TLS that starts where
  a connection's text ends, as it does after `STARTTLS`, is denied, because
  the proxy decrypts TLS only from a connection's first byte. A request
  that the rules deny never reaches the server, and the proxy resets the
  connection it came on.
  The proxy connects to the server before the first request, but nothing
  the server sends reaches the guest until the rules allow a request. The
  proxy reads what the guest sends, and what the server answers passes
  unread.

  The proxy verifies an upstream server's certificate against the root
  certificates compiled into `ap`, plus those in the file that `SSL_CERT_FILE`
  names in your host's environment. A file that can't be read, or isn't a
  regular file, adds none. On a connection that it decrypts, the proxy offers
  `h2` beside `http/1.1` only to a host with URL rules where it puts in no
  secret's value, and the guest gets HTTP/2 only when the server chose it.
  There, the proxy refuses an HTTP/2 request whose `:scheme` isn't `https`, or
  that RFC 9113 calls malformed for a reason other than a byte in its `:path`,
  and asks the server never to push. It refuses a `:path` with a byte that isn't
  visible ASCII, a `<` or `>`, a backtick before the query, or a `"` in the
  query. It doesn't take the other bytes that RFC 3986 leaves out of a `:path`,
  such as `{` and `|`, as malformed, because some clients send them unescaped.
  It passes the guest's frames on without priority signals, frames of a type it
  doesn't know, or the debug data of `GOAWAY`. On one connection, the guest can
  have at most 1,024 HTTP/2 requests that it has neither ended nor reset, and
  the proxy resets the connection when it opens one more.
- **Harness hosts are never decrypted for a rule.** A rule set that would
  need it, such as a URL rule for a harness host or `-console.anthropic.com`
  under `+anthropic.com`, is a build error, because those connections can
  carry your subscription sign-in. IP rules don't change this, because a
  build can't know the addresses a harness host's name resolves to.
- **Several addresses.** The proxy opens a TCP connection to a name through
  the first to answer of the name's addresses that the rules allow. It tries
  them in the order your host's resolver gives, but with IPv6 and IPv4
  addresses in turn. It starts on the next address 250 milliseconds after it
  started on the last one, or as soon as that one fails, and the earlier ones
  can still answer. When a name has more than 16 addresses, the proxy uses
  only the first 16, but with the first 8 of each family among them, or all
  that a family with fewer has.
- **UDP** follows the same rules, with names attributed through the
  resolver. The proxy denies UDP on every port to a host that it decrypts on
  any port, for any reason that **Decryption** gives, so clients that try
  QUIC fall back to TCP.
  A UDP flow closes after 60 seconds with no datagram either way, as it
  would behind a NAT, and a reply that comes later is dropped.
  A reply larger than one frame reaches the guest in IP fragments.
  A reply to a guest address that answers no ARP request or neighbor
  solicitation is dropped after at most 10 seconds.
- **ICMP** isn't carried, so `ping` gets no reply.
- **Addresses that aren't unicast.** A TCP segment or UDP datagram that the
  guest sends to a broadcast, multicast, or unspecified address is dropped
  unanswered.
- **Connections at once.** The guest can have at most 64 TCP connections
  that it has started but not finished opening, and a SYN past that is
  dropped unanswered, so the guest sends it again. The guest can have at most
  2,048 TCP connections at once, with those counted, and a SYN past that is
  dropped unanswered too until one of them closes. The guest can send UDP to
  at most 32 destination ports at once, and a datagram to another port is
  dropped. The guest can have at most 2,048 UDP flows at once, and one more
  closes the flow that has gone longest without a datagram either way. The
  guest's connections and UDP flows together can outnumber your host's soft
  limit on open files.
  <!-- waived: label -->
- **Limits.**
  - Under `NETWORK +`, a deny rule for a name is best effort: a client that
    connects to a literal IP address without a name only meets IP rules.
  - On a TLS connection that the proxy doesn't decrypt, it sees the server
    name but not the requests inside. A server you allow can then be asked
    for other names it serves, including names the policy denies: other
    names on its certificate, or other sites behind the same shared front,
    such as a CDN.
  - On a host without URL rules, TLS that starts after the control character
    that ends a connection's text, as PostgreSQL's does, is neither checked
    nor decrypted, and a client can end its text on purpose with a control
    character that its server ignores.
  - `NETWORK` covers only the agent's own connections. The agent can ask
    an agent it may call to connect for it (see [POLICY](#policy)), and a
    harness's hosted tools, such as web search, run on the vendor's servers,
    so a query can carry data out even under `NETWORK -`.

  <!-- waived: advice -->
  Use URL rules where a server's other names matter, because URL rules turn
  on decryption.

### POLICY

```
POLICY + | -
POLICY +<agent> | -<agent>
```

`POLICY` decides which other agents this agent may list, start, and message
through the built-in MCP server (see
[Agents calling agents](#agents-calling-agents)). `+` allows and `-` denies.

```
# May call `reviewer` and `tester`, and no other agent.
POLICY +reviewer
POLICY +tester
```

```
# May call every other agent in your store except `stranger`.
POLICY +
POLICY -stranger
```

- A bare `+` or `-` sets the default, with the same spellings as `NETWORK`.
  Two bare rules that disagree are an error.
- Without a bare rule, the default is `-`.
- `<agent>` is an exact agent name, and it can name an agent you haven't
  built yet. Two rules with opposite signs for one name resolve to deny.
- In the [grants](#grants) of an agent, `ap build` lists who the agent may
  call, even when that is no agent.
- Plugins can't add rules.
- `ap` decides each call from the `POLICY` you approved for the calling
  agent's image, never from anything the guest sends.
- A called agent can call the agents its own `POLICY` allows, so a chain can
  reach further than this agent's own list.

## Guest environment

<!-- waived: pointer -->
[Run](#run) says which user the agent runs as, its home, and its working
directory. <!-- waived: pointer -->[Paths](#paths) and [REPO](#repo) say where
the content of `ADD`, `SHARE`, and `REPO` is.

| Path | Content |
|---|---|
| `~/.claude`, `~/.codex`, `~/.gemini`, `~/.config/opencode`, `/etc/opencode`, `~/.agents/skills` | Harness configuration generated by the adapter |

`~/.claude.json` is reserved, like the harness configuration directories
(see [Paths](#paths)).

Every run has `HOME`, `USER`, `LOGNAME`, `PATH`, `BROWSER`, and the
certificate variables that [SECRET](#secret) names, and a run in the `desktop`
tier also has `WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR`, and `DISPLAY`.

<!-- waived: pointer -->
[Harnesses](#harnesses) says what each harness does differently.

### Agents calling agents

The guest's built-in MCP server lets the agent list, start, and message the
agents that [`POLICY`](#policy) allows. <!-- waived: pointer -->[OS](#os) says
which other tools it has in the `desktop` tier. The server is named `ap`, and
serves MCP's streamable HTTP transport at `http://127.0.0.1:999/mcp` in the
guest. It refuses a request that carries an `Origin` header, as a web page's
request does, so a page in the guest's browser can't use it. It speaks the three
versions of MCP that [ap mcp](#ap-mcp) does, advertises the same capabilities,
and picks a version for each request as `ap mcp` does, unless the request's
`MCP-Protocol-Version` header names `2026-07-28`. Such a request is served or
refused as that version says, whatever its `_meta` names. A request whose header
names a version that the server doesn't speak is refused with HTTP status 400.

A tool call stops once its client gives up on it. In version `2026-07-28`, a
client gives up on a call by closing the connection that it came on. In the
other two versions, a closed connection stops nothing. There, a client gives
up on a call by sending `notifications/cancelled` with the call's ID, and with
the `Mcp-Session-Id` header that the server's answer to `initialize` gave it.
A call that this stops is answered with an error. Once a client has given up
on a call, the server carries out no later step of its `batch`. It no longer
waits for a called agent's turn either. When a client gives up on
`start_agent`, the run that the call started stops, because its caller never
got its name. When it gives up on `message_agent` or `wait_agent`, the turn
goes on. A call that a chain's first run makes does nothing when its client
gives up on it before `ap` starts on it. A computer-use tool that has begun
finishes.

| Tool | Arguments | What it does |
|---|---|---|
| `list_agents` | none | Returns the names of the agents it may call, as a JSON array, sorted |
| `start_agent` | `agent` and `prompt` | Starts a run of the agent, with the prompt as its first turn, and returns when that turn ends |
| `message_agent` | `run` and `prompt` | Sends the prompt to a run that this agent started, and returns when that turn ends |
| `wait_agent` | `run` | Returns when the turn of a run that this agent started ends |
| `stop_agent` | `run` | Stops a run that this agent started, as `ap stop` does |

- `start_agent`, `message_agent`, and `wait_agent` return a JSON object whose
  fields are `run`, the called run's name, `stop`, ACP's stop reason for the
  turn, or `null` while the turn goes on, and `text`, what the agent wrote in
  the turn so far.
- `text` holds the last 64 KiB of what the agent wrote, cut where a
  character starts.
- Where the harness ends a tool call at a time limit, `start_agent`,
  `message_agent`, and `wait_agent` return before it, with `stop` set to `null`,
  and `wait_agent` waits for the rest.

<!-- waived: pointer -->
[Harnesses](#harnesses) says what each harness does differently.

- `message_agent` to a run whose turn goes on is an error.
- A `prompt` longer than 32 KiB is an error, and starts or messages
  nothing.
- `list_agents` lists the agents that are in your store and that `POLICY`
  allows. It leaves out the caller, and every agent in the chain that started
  it, so chains can't loop.
- `start_agent` with any other name is an error that doesn't say whether that
  agent exists.
- When `POLICY` allows no agent, as with no `POLICY` line or `POLICY -`, the
  server offers none of these tools, so a model's context holds no tool that
  can only fail.
- Outside the `desktop` tier, the guest serves the server only when `POLICY`
  allows an agent.
- A called agent runs from its stored image, with its own approved grants.
  A called run never rebuilds it. The caller can send prompts and read
  results, but this server gives it no way to change the called agent's
  configuration. It starts a run with a prompt only, never with run options
  such as `--share` or `--network`.
- A called run is a session. It stays open after it answers, so the caller
  can message it again. Only the run that started it can message or stop
  it. It also stops when that run ends, and a message to a stopped run is
  an error.
- A called run is started by the `ap` process of the first run in the chain,
  so its `$NAME` values and secrets come from that process's environment.
- So that the called agent doesn't treat a prompt from a calling agent as your
  instruction, `ap` labels it with a first line, `[Message from agent <agent>,
  run <run>. It comes from another agent, not from your user.]`, where
  `<agent>` and `<run>` name the caller, then a blank line, then the prompt. A
  prompt from you, through the control API or an editor, has no label.
- A called run is at most 3 calls below the first run of its chain, and a
  chain holds at most 8 called runs open at once. A call past either limit is
  an error that names the limit.
- Approvals for a called run, such as a share that now resolves somewhere
  new or a request under `MODE ask`, go to you, never to the calling agent
  (see [Grants](#grants) and [MODE](#mode)).
- When the chain's first run is a session, its client gets a called run's
  questions, in the first run's session, with a tool call of `ap`'s own whose
  title names the called agent and its run (see [Questions](#questions)).
- A called run's question names its agent and run as
  `ap: approve for agent <agent>, run <run>?`, and shows the run's own title
  after it, escaped as approval prompts are. A session's client gets none of
  the run's tool call but that title. It gets the options that the run
  offers, and its choice goes back to the run. On a terminal, `y` or `Y`
  picks the run's option that allows once, or else the one that allows
  always, and any other key picks the one that rejects once, or else always.
  A question that is denied picks that one too, and a question with no such
  option is cancelled. When a called run ends while its question is open on
  a terminal, the question closes as soon as anything else is shown or
  asked. In a session, such a question stays open until the client answers
  it, and that answer goes nowhere.
- When the first run is an interactive `ap run`, a called run's questions are
  asked on the bottom line of its terminal, as the question to open a URL is
  (see [Run](#run)). One question is open at a time, and a called run's
  question that arrives while one is open is denied. A headless `ap run`
  reads none of your keys, so a called run's questions are denied there.
- A called run's question that is longer than that line also takes the lines
  above it, as many as it needs, so that all of it shows. One that needs more
  lines than the terminal has is denied, and `ap` warns how to approve it.
  When your terminal changes size while a question is open, the question is
  drawn again for the new size, or denied if it no longer fits, and a key that
  comes before that denies it.
- When the first run is an interactive `ap run`, what its called runs write to
  standard error, such as their harnesses' errors and the hosts that their
  `NETWORK` blocked, waits until the first run has ended and your terminal's
  modes are put back. So does what `ap` warns of as it answers a call.
  All of it then shows on standard error, escaped as approval prompts are,
  after the hosts that the first run's `NETWORK` blocked and a line that says
  it was held back. On a terminal, what the first run's guest left open is
  ended and reset before it, as before those hosts. There, all of it is in
  the colors of those hosts. Past 1 MiB of it, the oldest lines are left out,
  and that line says how many bytes they held. When a signal ends the first
  run, none of it shows.
- Any code in the agent, including plugin code, can use this server, and
  whatever `POLICY` allows, it allows to all of that code.

## Harnesses

<!-- waived: intro -->
This section says what differs between harnesses, and what only one harness
does.

### ap lint across harnesses

For `system-unread`, each harness's limit on the `SYSTEM` text, as the
adapter writes it:

| Harness | Limit | Source |
|---|---|---|
| `claude` | 4 MiB (4,194,304 bytes) | [Claude Code](https://code.claude.com/docs/en/memory) skips `~/.claude/CLAUDE.md` past 4 MiB |
| `codex` | None | [Codex](https://github.com/openai/codex/blob/rust-v0.171.0/codex-rs/codex-home/src/instructions/mod.rs) reads `~/.codex/AGENTS.md` whole; the 32 KiB `project_doc_max_bytes` cap in [Codex's `AGENTS.md` guide](https://developers.openai.com/codex/guides/agents-md) applies only to project files |
| `antigravity` | 24,000 bytes | [Antigravity](https://github.com/google-antigravity/antigravity-cli/releases/tag/1.5.30) truncates each rule file, including `~/.gemini/AGENTS.md`, at 24,000 bytes |
| `opencode` | 512 KiB (524,288 bytes) from `2.4.4` onward; none before `2.4.4` | [OpenCode](https://github.com/anomalyco/opencode/blob/v2.5.1/packages/core/src/session/instructions.ts) skips `~/.config/opencode/AGENTS.md` past 512 KiB |

### ap trace across harnesses

What each harness keeps for a headless or an interactive run's transcript,
and how its counts map to `ap/usage`, at the version pinned for tests:

| Harness | Source | Tokens (`ap/usage`) | Model | Cost | Stop reason | Left out |
|---|---|---|---|---|---|---|
| `claude` | `<session-id>.jsonl` in the working directory's folder under `~/.claude/projects/` (see [PERSIST](#persist)), appended in place including on `--resume` | `assistant` `message.usage`, counted once per `requestRef` and skipping `"<synthetic>"`: `inputTokens` is `input_tokens` + `cache_read_input_tokens` + `cache_creation_input_tokens` (treating omitted cache counts as `0`, since `input_tokens` holds all uncached input); `outputTokens` is `output_tokens` (includes thinking); `totalTokens` is `inputTokens` + `outputTokens`; `cachedReadTokens` (`cache_read_input_tokens`), `cachedWriteTokens` (`cache_creation_input_tokens`), and `thoughtTokens` (`output_tokens_details.thinking_tokens`) are absent when the turn's sum is `0` or omitted, because Claude Code writes `0` when the model omits them | `message.model` of the turn's last non-synthetic `assistant` entry, or that entry's `requestedModel` when absent | `cost-state.totalCostUSD` in `USD`, written at exit; cumulative over the session (includes subagents and earlier resumed runs, even though `run:` tokens leave both out), and absent (`-`) while active or if killed before it exits | `message.stop_reason` of the turn's last non-synthetic `assistant` entry | Subagent turns (kept in `<session-id>/subagents/agent-<id>.jsonl`; the main file keeps only the `Agent` call and its result); thinking text the API doesn't send (headless runs ask the API for none by default with `thinkingDisplay` `"omitted"`, while the file keeps whatever thinking text the API sends). Nothing is left out on compaction: compacted turns stay in the file before a `compact_boundary` marker and an `isCompactSummary: true` summary |
| `codex` | `rollout-<time>-<id>.jsonl` under `~/.codex/sessions/<year>/<month>/<day>/` (see [PERSIST](#persist)), appended in place including on `--resume` | `token_usage_record` `payload.usage`, summed over each response in `payload.turn_id`: `inputTokens` is `input_tokens` (includes cached reads and writes); `outputTokens` is `output_tokens` (includes reasoning); `totalTokens` is `inputTokens` + `outputTokens`; `cachedReadTokens` (`cached_input_tokens`), `cachedWriteTokens` (`cache_write_input_tokens`), and `thoughtTokens` (`reasoning_output_tokens`) are absent when the turn's sum is `0` or omitted, because Codex writes `0` when the model omits them (OpenAI's Responses API omits cache writes) | `turn_context.payload.model` of the turn's last `turn_context` entry before the turn ends | None (prints `-`) | No API stop reason (`task_complete` records completion and `turn_aborted` records interruption) | Subagent turns and tokens (each subagent keeps its own `rollout-<time>-<id>.jsonl` with `thread_source: "subagent"`; the parent keeps only the spawn/wait calls and final reply); a command's output or an MCP tool's result past 64 KiB; reasoning summaries unless enabled (`turn_context.payload.summary` defaults to `"none"`); transient streaming deltas, plan updates, approvals, and hooks. Nothing is left out on compaction or rollback: earlier turns stay in the file before a `compacted` or `thread_rolled_back` marker |
| `antigravity` | `agy acp` `session/list` and `session/load` run offline in the guest after `agy` exits, reading `<id>.db` under `~/.gemini/antigravity-cli/conversations/` (see [PERSIST](#persist)); requires `authenticate` (`gemini-api-key`) with a `GEMINI_API_KEY` (a placeholder works offline with no sign-in), replays `user_message_chunk`, `agent_thought_chunk`, `tool_call` (one update per call with final status, locations, input, output, and `diff` for file edits), and `agent_message_chunk`, and replays the whole conversation from turn 1 including on `--resume` | None (prints `-`): `session/load` emits no `usage_update` and no token counts | None (prints `-`): `session/load` returns `agy acp`'s default model in `models.currentModelId` and `configOptions` rather than the model the run used | None (prints `-`) | None (`session/load` emits no per-turn stop reason; an executor error such as exhausted output-token retries replays as an `agent_message_chunk`) | The transcript while active or if killed before exit (replay runs only after `agy` exits); original per-message timestamps (`session/list` carries only a session-level `updatedAt`); subagent turns (each subagent keeps its own `.db` hidden from `session/list`; the parent replay keeps only the `invoke_subagent` `tool_call` with no output); `plan` updates (`update_steps` replays as a `tool_call`); tool-call progress updates before completion. Nothing is left out of earlier turns on compaction: compacted turns replay in full, while the compaction checkpoint summary itself is omitted |
| `opencode` | `opencode acp` `session/list` and `session/load` run offline in the guest after `opencode` exits, reading `~/.local/share/opencode/opencode.db` (see [PERSIST](#persist)); requires no `authenticate` (needs at least one model in OpenCode's catalog, so free models must stay enabled when no provider is configured), replays `user_message_chunk`, `agent_thought_chunk`, `tool_call`, `tool_call_update` (with `diff` for completed file edits), `agent_message_chunk`, and compaction `session_info_update`, and replays the whole session from turn 1 including on `--resume` | None (prints `-`): `session/load` emits no `usage_update` and no token counts | The `model`-category entry's `currentValue` in `session/load`'s `configOptions`, which names the session's last selected model (not per-turn when a session switches models) | None (prints `-`): `session/load` emits no `usage_update` and no cost, even when OpenCode's database records a session cost | None (`session/load` emits no per-turn stop reason) | The transcript while active or if killed before exit (replay runs only after `opencode` exits); original per-message timestamps (`session/list` carries only a session-level `updatedAt`); subagent turns (each subagent keeps its own child session, listed by `session/list` with `_meta["opencode/child-session"]`; the parent `session/load` keeps only the `subagent` `tool_call` and its result); `plan` updates; `diff` content on file edits when the file on disk was later deleted or changed so the stored patch no longer reverse-applies. Nothing is left out on compaction: earlier turns stay in the session and replay alongside a compaction `session_info_update` |

What holds for a transcript that is replayed through a harness's ACP server,
as a headless or an interactive run's is under Antigravity and OpenCode:

- After the harness ends, the replay of the run's sessions gets at most 60
  seconds, so a stalled server can't hang the run.
- Before the harness starts, the replay of sessions from earlier runs gets at
  most 8 seconds, because you wait for it.
- `ap stop` ends a replay early.
- A replay has no network but a loopback of its own, so neither the harness's
  ACP server nor an MCP server that it starts reaches the internet, your
  network, or a port on your host.
- When a replay fails or runs out of time, `ap trace` says on standard error
  that the transcript leaves something out, and the run still exits with the
  harness's status.
- A replayed turn that finished without a harness stop reason is recorded with
  stop reason `end_turn`, while the run's last turn has no answer if it has no
  agent update or an unfinished tool call.
- An unfinished replayed turn followed by another turn is recorded with stop
  reason `cancelled`.
- A run that creates or changes no session leaves no replayed transcript, even
  when `PERSIST sessions` holds earlier sessions.
- When a non-resumed run modifies an earlier persisted session, `ap` skips that
  session and `ap trace` says on standard error that the transcript leaves
  something out.
- Where a transcript holds several replayed sessions, they come one after
  another, from the earliest `updatedAt` that the harness's `session/list`
  gives to the latest, whatever the UTC offset of each.
- A session that `session/list` gives no `updatedAt` comes before every one
  that has it.
- A session whose `updatedAt` isn't a valid RFC 3339 time comes before every
  one whose `updatedAt` is, and several of them are in the byte order of that
  text.
- Replayed sessions that these rules leave level are in the byte order of their
  IDs.

### ap acp across harnesses

What else a turn in `ap acp` reports differs by harness:

| What a turn reports | `claude` | `codex` | `antigravity` | `opencode` |
|---|---|---|---|---|
| The model's reasoning, as `agent_thought_chunk` | A summary of it, which the adapter asks for with `--thinking-display summarized` | A summary of it | A summary of it | What the model's provider sends of it |
| A plan, as `plan` | From `TodoWrite`, `TaskCreate`, and `TaskUpdate`, which Claude Code gives only some models | From `update_plan`, which Codex gives a model only when a setting turns it on | Nothing. Its `update_steps` tool comes as a tool call | Nothing |
| A tool call's output while it runs | Nothing, until the call ends | A command's output, and an MCP server's progress messages | Nothing, until the call ends | Nothing, until the call ends |
| A file that a tool call changed, as a `diff` | Only from `Edit`, `Write`, and `NotebookEdit` | Only from `apply_patch` | Only from `write_file` and `edit_file` | Only from `edit` and `patch` |
| A turn's stop reason | `end_turn`, `max_tokens`, `refusal`, or `cancelled` | `end_turn` or `cancelled` | `end_turn` or `cancelled` | `end_turn`, `refusal`, or `cancelled` |
| The options of a question it asks | `allow_once` and `reject_once`, and `allow_always` when Claude Code suggests a rule, unless it says not to offer one | `allow_once` and `reject_once`, and `allow_always` when Codex offers to remember the answer for the session, or suggests a rule | `allow_once` and `reject_once` | `allow_once` and `reject_once`, and `allow_always` when OpenCode offers to save a rule |
| The harness's commands, as `available_commands_update` | Its commands and skills, without those that it marks as only for a terminal | Its enabled skills. Its app server lists no slash commands, and gives one such as `/compact` to the model as text | The commands that it lists | The commands that it lists |

- Once Antigravity or OpenCode has started its session, the commands that it
  lists reach the client at once, as `available_commands_update`, whether or
  not the client has sent a prompt.
- The commands of Claude Code and Codex also reach the client without a prompt,
  and the whole list comes again each time that it changes.
- A prompt to Codex that starts with `/` and the name of a listed skill, alone
  or before whitespace, gives Codex that skill beside the prompt's text.
- The adapter turns on no harness's plan tool.
- Each entry of a plan has the `priority` `medium`, because no harness gives
  one.
- Where the line in which Claude Code or Codex ends a tool call is longer than
  4 MiB, `ap` sends only the call's status, so what the call already showed
  stays. The same goes for such a line that nests more than 64 arrays and
  objects deep.
- Where the line in which Codex starts a tool call nests that deep, the call
  has no content and no input. `ap` sends no `tool_call` for a call that
  Claude Code starts in such a line, only how it ended.
- When a client answers a harness's question with `reject_once`, the
  harness refuses that one tool call, and the turn goes on, except with
  Antigravity or OpenCode, whose turn ends there.
- Questions that `ap acp` declines because they want an answer other than yes
  or no include those of Claude Code's `AskUserQuestion` tool and Codex's
  `request_user_input` tool, and an MCP server's form with fields to fill in,
  or a link it asks you to open.

### AGENT across harnesses

A harness reports the model it uses in a session this way:

| Harness | How it reports the model it uses |
|---|---|
| `claude` | The `model` of the first `system/init` event that `stream-json` writes, which comes as the session's first turn starts |
| `codex` | The `model` in the result of `thread/start` |
| A harness that speaks ACP itself | The current value of its configuration option whose category is `model`, once the adapter has set the session's options, before the first prompt |
| `antigravity` | As a harness that speaks ACP itself, through `agy acp` |
| `opencode` | As a harness that speaks ACP itself, through `opencode acp` |

<!-- waived: vendor -->
Claude Code and Antigravity are proprietary.

### SYSTEM across harnesses

| Harness | File |
|---|---|
| `claude` | `~/.claude/CLAUDE.md` |
| `codex` | `~/.codex/AGENTS.md` |
| `antigravity` | `~/.gemini/AGENTS.md` |
| `opencode` | `~/.config/opencode/AGENTS.md` |

### MODE across harnesses

| Mode | The harness | `claude` | `codex` | `antigravity` | `opencode` |
|---|---|---|---|---|---|
| `read` | reads and explores, and doesn't edit. In an interactive Claude Code run, approving its plan lets it start editing, and in an interactive Antigravity run, approving a command outside its sandbox lets that command edit. In an Antigravity session, `ap` refuses each tool call that Antigravity asks about, such as an edit, a command, or a read outside its workspace, which ends the turn. Antigravity doesn't ask before an edit under `/tmp`, or `$TMPDIR` when it is set, so that session can still change a share there | `plan` | `read-only` sandbox, approval `never` | `default`, the sandbox, `proceed-in-sandbox`, and a deny rule `write_file(*)`. In a session, only `default` | The `plan` agent. `read`, `glob`, `grep`, and `question` are allowed, a policy denies `edit`, and every other action asks |
| `ask` | reads, and asks before anything else. Antigravity doesn't ask before an edit under `/tmp`, or `$TMPDIR` when it is set, so it can change a share there | `default` | `read-only` sandbox, approval `on-request` | `default` | The `build` agent. `read`, `glob`, `grep`, and `question` are allowed, and every other action asks |
| `edit` | also edits files in its workspace. Claude Code asks before commands other than common file operations. Codex runs commands inside its sandbox and asks before leaving it. So does Antigravity, except in a session, where it asks before each command. OpenCode asks before every command | `acceptEdits` | `workspace-write` sandbox, approval `on-request` | `accept-edits`, the sandbox, `proceed-in-sandbox`, and an allow rule `write_file(<directory>)` for each directory of the workspace. In a session, `accept-edits`, with no sandbox | As `ask`, with `edit` allowed in the workspace |
| `auto` | runs without routine prompts. The harness's own reviewer checks actions beyond reads and workspace edits (Claude Code) or beyond the sandbox (Codex and Antigravity). OpenCode has no reviewer and no sandbox, so it is close to `full`, and the VM is the boundary | `auto` | `workspace-write` sandbox, approval `on-request`, reviewer `auto_review` | `auto`. Where the locked version refuses it with the `AUTH` method, `edit`'s settings, with a build warning | The `build` agent, with OpenCode's own default rules, which allow every action, except that reading a `.env` file asks |
| `full` | skips permission prompts and the harness's checks, except the few actions the harness never auto-approves. The VM is the boundary | `bypassPermissions` | `--dangerously-bypass-approvals-and-sandbox` | `--dangerously-skip-permissions` | Every action allowed, `.env` files included, and `--auto` on a headless run |

- Except under OpenCode, the adapter sets the mode on the harness's command
  line, with flags, Codex's `-c` overrides, or a settings file it writes, or
  with `session/set_mode` in an Antigravity session, every time it starts the
  harness, including on `--resume`, so a project's settings or an earlier
  session can't pick a different one.

### PLUGIN across harnesses

Each component of a `PLUGIN` goes where this table says:

| Component | `claude` | `codex` | `antigravity` | `opencode` |
|---|---|---|---|---|
| Skills | `skills/` | `skills/` | `skills/` | `~/.config/opencode/skills/<plugin>/` |
| Commands | `commands/` | none | none | `~/.config/opencode/commands/<plugin>/` |
| Subagents | `agents/` | none | `agents/` | `~/.config/opencode/agents/<plugin>/`, as subagents |
| Hooks | `hooks/hooks.json` | `hooks/hooks.json` | `hooks.json` | none |
| MCP servers | `.mcp.json` | `mcp.json`, or `.mcp.json` with `.codex-plugin/plugin.json` | `mcp_config.json` | The adapter's file (see [MCP under OpenCode](#mcp-under-opencode)) |

- In a plugin's MCP servers, `${CLAUDE_PLUGIN_ROOT}` and
  `${CLAUDE_PLUGIN_DATA}` become `${PLUGIN_ROOT}` and `${PLUGIN_DATA}` for
  Codex, and the other way around for Claude Code. A stdio server's command
  that names a file in the plugin starts with `${CLAUDE_PLUGIN_ROOT}/` for
  Claude Code, and with `./` for Codex. An Agent Plugins 1.0 stdio server
  with no `cwd` starts in the plugin on Claude Code too, as it does on
  Codex.
- In a plugin read from `.codex-plugin/plugin.json`, an MCP server's
  `bearer_token_env_var`, `env_http_headers`, and `env_vars` name variables, and
  under every harness, the server gets their values from the guest environment.
  As in Codex, `env` wins over `env_vars`, `env_http_headers` wins over
  `http_headers`, and `bearer_token_env_var` wins over both. A variable that
  `ap` can't give a server, because its name isn't a letter or `_` and then
  letters, digits, and `_`, or because its `source` is `remote`, produces a
  build warning that names the server, the key, and the variable, and the server
  runs without it.
- A hook's command from an Antigravity plugin runs in the plugin's folder
  under Claude Code and Codex too, with `PLUGIN_ROOT` and `PLUGIN_DATA` set,
  as Antigravity runs it. So `ap` writes a `cd` to that folder before the
  command, and for Claude Code, which sets neither variable, an `export` of
  both.
- A hook's command from a plugin read from `.codex-plugin/plugin.json` runs
  under Claude Code with `PLUGIN_ROOT` and `PLUGIN_DATA` set too, as Codex
  runs it. `ap` writes only the `export` before it, and no `cd`, because
  Codex doesn't run a hook in the plugin's folder.
  In such a command, `${PLUGIN_ROOT}`, `${PLUGIN_DATA}`,
  `${CLAUDE_PLUGIN_ROOT}`, and `${CLAUDE_PLUGIN_DATA}` become the paths
  before a shell reads it, even inside single quotes, as under Codex. So `ap`
  writes a command that has one of them as an `eval`, after the `export`.
- A hook handler from a Claude Code plugin that has `args` runs its program
  with each argument under Codex and Antigravity too. Both ignore `args`, so
  `ap` writes one command, which is `exec` with the program and its arguments,
  quoted for the shell. In it, only `${CLAUDE_PLUGIN_ROOT}` and
  `${CLAUDE_PLUGIN_DATA}` become the plugin's directories, and any other text,
  such as `${CLAUDE_PROJECT_DIR}`, reaches the program as written. A
  `command` handler whose `args` isn't a list of strings is left out with a
  build warning that names it, because Claude Code doesn't run it.
- A hook handler from an Antigravity plugin with no `type` gets the type
  `command`, which is Antigravity's default, because Claude Code and Codex
  load no handler without one.
- A hook handler from an Antigravity plugin whose `timeout` is missing or
  isn't a number above 0 gets 30 seconds, which is what Antigravity gives one
  without, and not the 600 of Claude Code and Codex. A fraction of a second is
  rounded up, and a `timeout` above 2147483647 becomes that, as in a plugin
  rendered for Antigravity.
- The matcher of a `PreToolUse` or `PostToolUse` hook from an Antigravity
  plugin gets the harness's names for the tools that it matches in Antigravity,
  where it is a regular expression for a whole name. For Claude Code, they are
  `Bash` for `run_command`, `Read` for `view_file` and `read_file`, `Write` for
  `write_to_file` and `write_file`, `Edit` for `replace_file_content`,
  `multi_replace_file_content`, and `edit_file`, `Glob` for `find_by_name`,
  `Grep` for `grep_search`, `NotebookEdit` for `notebook_edit`, `WebFetch` for
  `read_url_content`, `WebSearch` for `search_web`, `Agent` for
  `invoke_subagent`, and `mcp__.*` for `call_mcp_tool`. For Codex, they are
  `Bash` for `run_command`, `apply_patch` for each tool that is `Write` or
  `Edit` in Claude Code, `spawn_agent|collaborationspawn_agent` for
  `invoke_subagent`, whose name in Codex depends on the model, `webrun` for
  `search_web` and `read_url_content`, and `mcp__.*` for `call_mcp_tool`. A
  matcher with `mcp__.*` is written to match whole names, such as
  `^(Bash|mcp__.*)$`. A matcher that is empty, `*`, or `.*` stays as written,
  and one with a part that is nothing but `.*`, such as `run_command|.*`,
  becomes `*`.
- `ap` splits such a matcher into parts as it does a regular expression for
  Antigravity (see [PLUGIN under Antigravity](#plugin-under-antigravity)), but
  each part has to match a whole name. A part that matches every
  `mcp_<server>_<tool>`, such as `mcp_.*`, becomes `mcp__.*`, because
  Antigravity offers the model some MCP servers' tools under names of that form.
  Each tool that a part matches and `ap` knows no name for in the harness is
  left out with a build warning that names it, such as `list_dir`, because
  Claude Code and Codex list folders with commands, or `view_file` for Codex,
  which reads files with commands too. A part that matches no tool that `ap`
  knows in Antigravity, such as `Bash`, is left out with a build warning that
  names it too, and so is a group whose matcher has nothing else.
- Such a hook on `Glob` or `Grep`, which Claude Code has only in an agent or
  subagent without `Bash`, or on `webrun`, which Codex has only with some
  models, runs only there, and gets a build warning that says so.
- A plugin in Antigravity's format that keeps a hook on `PreToolUse` or
  `PostToolUse` under Claude Code or Codex gets a build warning that names the
  event, because a script written only for Antigravity can't read the call,
  which it gets in `tool_name` and `tool_input` and not in `toolCall`, and
  can't deny it with a `decision` of `deny`. As in a plugin rendered for
  Antigravity, `ap` doesn't translate the call or the answer, and keeps the
  hook.
- A plugin in Antigravity's format that keeps a `SessionStart` hook under Claude
  Code or Codex gets a build warning that names the event, because `ap` doesn't
  translate the hook's answer, and neither harness gives the model the
  `injectSteps` in it.
- A `PostToolUse` hook from an Antigravity plugin goes on `PostToolUseFailure`
  too for Claude Code, so that it also runs after a tool that failed, as in
  Antigravity. Codex runs such a hook after a command that fails, but not after
  any other tool that fails, such as a subagent that doesn't start, so one kept
  on any tool but `run_command` gets a build warning that says so.
- For Claude Code, a `PostToolUse` hook from a Codex plugin that runs for `Bash`
  goes on `PostToolUseFailure` too, for `Bash` alone, so that it also runs after
  a command that failed, and after no other tool that did, as in Codex. On that
  event, Claude Code gives the hook the command's output in `error` and not in
  `tool_response`, and ignores an `additionalContext` whose `hookEventName` is
  `PostToolUse`, because `ap` doesn't translate the call or the answer.
- For Claude Code, the `tools` of a subagent from an Antigravity plugin get the
  names that the matcher of an Antigravity plugin's hook gets, except for
  `call_mcp_tool`, and `read_file` is `Glob` and `Grep` too, and `search_web` is
  `WebFetch` too, as Antigravity's own guide maps them. A tool whose name starts
  with a capital letter or `mcp__`, as Claude Code's own do, stays as written.
  `manage_task` and `call_mcp_tool` are left out with no build warning, because
  Antigravity gives both to every subagent, whatever its `tools` says. Any other
  tool, such as `list_dir`, is left out with a build warning that names it and
  the subagent, because Claude Code doesn't start a subagent when it has none of
  the tools that its `tools` names.
- A subagent from an Antigravity plugin that sets `tools` keeps the tools of its
  plugin's MCP servers under Claude Code, because Antigravity gives every
  subagent each server's. Its front matter there holds its name, its
  description, its `model`, its `tools`, and its `disallowedTools`, and nothing
  else.
- The matcher of a `PreToolUse`, `PermissionRequest`, or `PostToolUse` hook
  from a Claude Code plugin keeps what it has for Codex, and gets Codex's names
  for the tools that it matches in Claude Code, unless it matches them already.
  They are `apply_patch` for `Edit`, `Write`, and `MultiEdit`, `spawn_agent`
  and `collaborationspawn_agent` for `Agent` and `Task`, and `webrun` for
  `WebFetch` and `WebSearch`.
- For Claude Code, the matcher of a Codex plugin's hook on one of those events
  gets `Edit` and `Write` for `apply_patch`, `Agent` for `spawn_agent` and
  `collaborationspawn_agent`, and `WebFetch` and `WebSearch` for `webrun` in
  the same way. So `Edit` alone becomes `Edit|Write` there, because Codex takes
  either name for `apply_patch`. What works in both, such as `Bash`,
  `Edit|Write`, or `mcp__github__.*`, stays as written.
- Such a matcher that is empty, `*`, or `.*` stays as written too, and one with
  a part that is nothing but `.*`, such as `Read|.*`, becomes `*`. `ap` splits
  any other that is a regular expression into parts as it does for Antigravity
  (see [PLUGIN under Antigravity](#plugin-under-antigravity)).
- Each other tool or part that such a matcher names, and that `ap` knows no
  tool for in the harness, stays in it and gets a build warning that names it,
  such as `Read` for Codex, which reads files with commands, or `update_plan`
  for Claude Code, because a hook for it may never run. Such a matcher for
  `Glob`, `Grep`, or `webrun` gets the same build warning as one from an
  Antigravity plugin.
- Where one harness reads such a matcher as a list of whole names and the other
  as a regular expression, `ap` writes it so that it matches the same names,
  such as `Bash|Read` for `Bash, Read`, or `^(mcp__my-server__get)$` for
  `mcp__my-server__get`, which Codex reads as regular expressions.
- Such a hook that runs for a tool that edits files, starts a subagent, or reads
  the web, as one on `*` does, gets a build warning that names the event,
  because Claude Code and Codex give its script that call's `tool_input` in
  different forms, such as the `file_path` of an `Edit` and the whole patch of
  an `apply_patch` in `command`. `ap` doesn't translate the call, and keeps the
  hook. One that runs only for `Bash` or MCP servers' tools gets no such
  warning, because their calls have the same form in both.

### MCP across harnesses

- The harness also loads the MCP servers it finds on its own, as it does on
  your host: a plugin's servers, a project's `.mcp.json` or Codex project
  configuration, servers kept in Claude Code's `.claude.json`, and claude.ai
  connectors under a claude.ai sign-in.

### AUTH across harnesses

`AUTH` can appear once, and for Claude Code, Codex, and Antigravity, the
adapter maps `AUTH key` to that harness's own API key, so an `AUTH key` line
still works after you change `AGENT` among them. For OpenCode, it maps
`AUTH key` to the key of the provider that `MODEL` names, so after you change
`AGENT` to `opencode`, the line works with a `MODEL` of that provider, such as
`anthropic/claude-haiku-5-5` for the key that Claude Code read.

With `AUTH key`, on your host, `ap` reads `ANTHROPIC_API_KEY` for Claude Code,
`CODEX_API_KEY` for Codex, and `GEMINI_API_KEY` for Antigravity, the way it
reads any [secret](#secret).

### PERSIST across harnesses

| Name | Keeps | Claude Code | Codex | Antigravity | OpenCode |
|---|---|---|---|---|---|
| `sessions` | Conversation history, so runs can resume | `~/.claude/projects` | `~/.codex/sessions` | `~/.gemini/antigravity-cli/conversations` | `~/.local/share/opencode/opencode.db` |
| `home` | The agent's whole home directory, including `sessions` but not shares | `/home/agent` | `/home/agent` | `/home/agent` | `/home/agent` |

<!-- waived: vendor -->
Each harness keeps its sign-in, its first-launch state, and its conversation
history in its own files. <!-- waived: vendor -->It replaces some by rename,
writing a new copy and moving it over the old one, and writes others in place.

| State | Kept by | Claude Code | Codex | Antigravity | OpenCode |
|---|---|---|---|---|---|
| Sign-in | `AUTH login` | `~/.claude/.credentials.json`, replaced by rename | `~/.codex/auth.json`, replaced by rename, and the locks `auth.lock` and `auth.json.lock` beside it | `~/.gemini/antigravity-cli/antigravity-oauth-token-unified`, `~/.gemini/antigravity-cli/antigravity-oauth-token-unified-session`, and `~/.config/antigravity/credential-user-scope` | `~/.local/share/opencode/opencode.db`, written in place, with its write-ahead log beside it |
| First-launch state | `AUTH login` and `PERSIST home` | `~/.claude.json`, replaced by rename | None. `~/.codex/config.toml` holds it, and comes from the image on every run | `~/.gemini/antigravity-cli/settings.json`, which only `PERSIST home` keeps. Each run marks onboarding complete there, and trusts its working directory | None. OpenCode asks nothing at its first launch |
| Locks between runs | `AUTH login` | `~/.claude/.claude.json.lock` and `~/.claude/.oauth_refresh.lock` | `~/.codex/auth.lock` and `~/.codex/auth.json.lock` | None | None |
| Conversation history | `PERSIST sessions` and `PERSIST home` | Each session's files in `~/.claude/projects/<directory>/`, appended in place | A file per session in `~/.codex/sessions/<year>/<month>/<day>/`, appended in place | A SQLite database per conversation (`<id>.db`) in `~/.gemini/antigravity-cli/conversations/`, updated in place with a write-ahead log beside it | The same database as the sign-in |

- For Claude Code and Codex, the adapter maps each name to that harness's
  own files, so a `PERSIST` line still works after you change `AGENT` from
  one to the other.
- The Antigravity adapter maps each name to Antigravity's own files too, and
  keeps one history per host directory, as Claude Code and Codex do.
- Under Claude Code and Codex, both `PERSIST` names keep one history per host
  directory.
- Under Claude Code and Codex, the latest session for `ap run --resume` is the
  one whose session file changed last, because each harness appends to that
  file as the session goes on.
- Under Claude Code and Codex, when the working directory goes through a
  symlink in a share, `ap run --resume` looks for a session in the directory
  that the symlink leads to when the run starts. It does the same for a symlink
  from the image, such as one that a `REPO` checks out, and for one that the
  agent made in a home from `PERSIST home`.
- Under Claude Code and Codex, `ap run --resume` also finds a session that ran
  in the same host directory when that had another path in the guest, such as
  before you renamed it and ran `ap build --replace`, and the session goes on at
  the new path.

### Agents calling agents across harnesses

Each harness's own limits on an MCP tool call, and what the adapter sets for
`ap`'s own server, are these:

| Harness | Its own limits on an MCP tool call | What the adapter sets |
|---|---|---|
| `claude` | About 28 hours in all, 60 seconds to the first byte of an HTTP server's answer, and 5 minutes in which an HTTP server sends neither its answer nor a progress notification | 24 hours for each, the time limit of a run, as the server's `timeout` |
| `codex` | 300 seconds | 24 hours, the time limit of a run, as the server's `tool_timeout_sec` |
| `antigravity` | 180 seconds | 24 hours, the time limit of a run, as the server's `timeoutSeconds` |
| `opencode` | 12 hours | 24 hours, the time limit of a run, as the server's `timeout.execution` |

### Claude Code

#### Run under Claude Code

<!-- waived: vendor -->
Claude Code keys session history by its working directory's path.

The Claude Code adapter marks `/` as trusted
(`projects["/"].hasTrustDialogAccepted` in `~/.claude.json`), so an
interactive run whose working directory isn't in a git repository doesn't ask
whether to trust it. Each run also marks its working directory and every
directory above it as trusted, so an interactive run whose working directory
is in a git repository doesn't ask whether to trust it. The adapter also sets
`CLAUDE_CODE_SANDBOXED`, so an interactive run whose working directory goes
through a symlink doesn't ask whether to trust it. Each run also marks the
directory its working directory resolves to, and every directory above it, as
trusted, so Claude Code loads the MCP servers and hooks that a project's
agent definitions in `.claude/agents` declare even when the working directory
goes through a symlink.

#### ap trace under Claude Code

- Each prompt that Claude Code takes starts a turn, even one that it takes
  while it works. A turn that such a prompt cuts short, or that you interrupt,
  has stop reason `cancelled`.
- A `!` command that you give Claude Code starts a turn. What the command
  prints, a slash command that Claude Code runs itself, such as `/compact`, and
  a notice that Claude Code writes itself start none.
- A turn that leaves Claude Code's agents running in the background goes on
  until they end or the next prompt comes, and holds what Claude Code answers
  until then.
- What Claude Code answers when no turn is open, as when a command that it left
  in the background ends, is part of no turn. No total counts its tokens, and
  `ap trace` says on standard error that the transcript leaves something out.
- A conversation that Claude Code copies into a new session, as `/branch`
  does, isn't in the transcript a second time.
- A turn that an API error ends in Claude Code has that error as its answer,
  with ACP's code for a missing sign-in when Claude Code couldn't sign in.
- A turn that a hook or a tool ends in Claude Code, with no answer from the
  model after it, has stop reason `end_turn`.
- A turn that Claude Code stops at the limit that its `--max-turns` sets has
  stop reason `max_turn_requests`.
- A turn that fills the context window of Claude Code's model has stop reason
  `max_tokens`, and one that Claude Code gives a stop reason that ACP lacks has
  `end_turn`.
- When you resume a session in an interactive Claude Code run, the run's
  transcript holds only the turns that the run added, even when another run
  started the session after this run started. Where `ap` can't tell which turns
  the run added, the transcript can leave out some of them, and `ap trace` says
  so on standard error. When the host is too busy for `ap` to look between the
  harness's read of the session and its first write there, the transcript can
  also hold turns that another run added. In the session that `ap run --resume`
  resumes, turns that another run adds can be in the transcript too.
- When a prompt to Claude Code holds more than text, `ap trace` says on standard
  error that the transcript leaves something out.
- Where Claude Code's session file holds half of a surrogate pair, the
  transcript has U+FFFD in its place. Where that makes two names in one object
  the same, the transcript leaves the entry out, and `ap trace` says so on
  standard error.
- When Claude Code moves its session file to another directory's folder, as it
  does when it enters or leaves a worktree and on `/cd`, the transcript goes on
  with the turns that come after.

#### ap acp under Claude Code

- For Claude Code, `ap acp` runs `claude -p` with `stream-json` for its input
  and its output.
- Claude Code reports a subagent's tool calls, and not its text or its
  reasoning.
- A prompt that Claude Code gets during a turn waits for that turn to end, so
  each `session/prompt` answers for its own turn.
- Claude Code starts turns of its own, such as when a command that it left in
  the background ends. Such a turn answers no `session/prompt`, except one that
  Claude Code lets join it, which ends with it.
- A `session/cancel` for a prompt that waits behind such a turn stops both.
- A `session/cancel` stops such a turn when no `session/prompt` is open, too.
- A `session/cancel` that stops a turn leaves running the agents that Claude
  Code left in the background, except with a version that can't spare them, such
  as 2.1.217.
- While Claude Code runs no turn and no `session/prompt` is open, a
  `session/cancel` stops nothing, neither the agents that Claude Code left in
  the background nor the next `session/prompt`.
- A run's cost includes such a turn, even when no `session/prompt` follows it.
- With a version of Claude Code that doesn't say when it starts a prompt, such
  as 2.1.190, the end of such a turn answers the `session/prompt` that waits.
- Where the line in which Claude Code ends a turn is longer than 4 MiB, the
  context window keeps the size that it had, and an error leaves out each text
  that is longer than 4 KiB. If that leaves none, it holds Claude Code's name
  for the error, such as `error_max_turns`. The same goes for such a line
  that nests more than 64 arrays and objects deep.

#### OS under Claude Code

**Planned.** After v0.1.0, the Claude Code adapter will connect Claude in
Chrome to the guest's Chromium. The extension is Anthropic's, so it is
downloaded on your machine like the harness. It works only with a
subscription sign-in, and it needs the host `bridge.claudeusercontent.com`.

#### MODE under Claude Code

- A project's Claude Code settings can still turn a mode off:
  `disableAutoMode` makes `auto` start in manual mode, and
  `permissions.disableBypassPermissionsMode` makes Claude Code reject `full`.
  With `full` on Claude Code, the adapter also sets the user-level key that
  skips the first-run warning (`skipDangerousModePermissionPrompt`).
  <!-- waived: vendor -->
- With Claude Code, `MODE auto` needs a recent model, an administrator can
  turn it off, and its classifier calls count toward token use on the API and
  Enterprise plans. When `auto` isn't available, Claude Code starts in its
  manual mode instead, so the run behaves like `ask`.
- With Claude Code, the tools that a command or skill allows
  (`allowed-tools`) run without asking while it is active.

#### PLUGIN under Claude Code

- A plugin rendered for Claude Code gets `.claude-plugin/plugin.json`.
- Under `AGENT claude`, a plugin's command or subagent may share its name
  with one from another plugin or from `SKILL`, because Claude Code shows
  each as `<plugin>:<name>`.
- Under `AGENT claude`, a command or subagent whose file is over 1 MiB, in a
  plugin in Claude Code's own format, gets a build warning that names it,
  because Claude Code never loads it.
- `ap` leaves a subagent out of a plugin that it renders for Claude Code, with a
  build warning that names it, when the rendered file would be over 1 MiB.
- Under `AGENT claude`, a plugin's MCP server may share its name with one
  from another plugin or from `MCP`, because Claude Code shows it as
  `plugin:<plugin>:<name>`.
- Under `AGENT claude`, a plugin's MCP server named `ap` is installed,
  because Claude Code shows it as `plugin:<plugin>:ap`.
- A plugin rendered for Claude Code whose name `.claude-plugin/plugin.json`
  can't have, such as one with a space, is an error that names it.

#### SKILL under Claude Code

- Under `AGENT claude`, a skill named `synced` produces a build warning that
  names it, because Claude Code skips it, and is still installed.
- Under `AGENT claude`, a skill named `anthropic-skills` gets that warning too,
  and is still installed.
- Under `AGENT claude`, a skill from `SKILL` whose `SKILL.md` is over 1,000,000
  bytes, or one from `PLUGIN` whose `SKILL.md` is over 1 MiB, gets a build
  warning that names it, because Claude Code never loads it, and is still
  installed.
- Under `AGENT claude`, a skill that breaks the Agent Skills specification gets
  a build warning, which names the skill and what is wrong, and `ap` installs
  the skill, because Claude Code loads it.
- `ap` installs such a skill under its folder's name as written, because Claude
  Code names it that.
- Such a skill stays an error when Claude Code loads none from a folder with its
  name, which is one with a character that you can't see but a space, with a
  space at either end or two in a row, or that Claude Code keeps for skills from
  claude.ai, such as `Synced` and `anthropic-skills`.

#### MCP under Claude Code

- Claude Code ignores a `cwd` in its configuration, so the adapter starts a
  stdio server with a `cwd` through `/bin/sh`, which changes to the directory
  first.
- When `--mcp-config` gives Claude Code no server, the adapter sets
  `CLAUDE_CODE_MCP_STARTUP_WAIT_MS` to `15000` in a headless run and in a
  session, so the first prompt waits for the servers that Claude Code finds on
  its own, such as a plugin's. When it gives one, Claude Code waits longer than
  that for every server, so the adapter leaves the variable out.
- Unlike the other variables that the adapter sets,
  `CLAUDE_CODE_MCP_STARTUP_WAIT_MS` can be an `ENV` key, and then its value
  stands.

#### ENV under Claude Code

- Claude Code's `ANTHROPIC_CUSTOM_HEADERS` is a name the harness reads for
  sign-in, because an `Authorization` or `x-api-key` header in it signs
  Claude Code in.

#### AUTH under Claude Code

- With `AUTH login` under Claude Code, the adapter sets `CLAUDE_CONFIG_DIR`,
  so `.claude.json`, the record that you finished first-launch setup, is kept
  too. It can list MCP servers, so code that ran once can add one that starts
  on later runs (see [MCP](#mcp)).
- With `AUTH key` under Claude Code, the run's `~/.claude.json` approves the
  placeholder, so an interactive run doesn't ask whether to use the key.
- **`AUTH token`** uses a subscription token you created, such as one from
  `claude setup-token`. On your host, `ap` reads `CLAUDE_CODE_OAUTH_TOKEN`
  like any secret and passes it through untouched, so the agent can read it.
  With any harness but Claude Code, it is a build error.
- With Claude Code, `AUTH token` works in CI too.
  <!-- waived: vendor -->
- Whether `AUTH login` and `AUTH token` fit Anthropic's terms is an open
  question.

#### PERSIST under Claude Code

- With `AUTH login`, Claude Code writes its sign-in, first-launch, and
  conversation history files in the directory that the adapter names in
  `CLAUDE_CONFIG_DIR` (see [AUTH under Claude Code](#auth-under-claude-code)),
  in place of `~/.claude` and `~`. `PERSIST home` then keeps the rest of that
  directory too.
- With `AUTH login`, Claude Code's locks for saving `.claude.json` and for
  refreshing the sign-in are kept beside those files, so while one run of an
  agent holds either, no other run of the agent does what it guards.
- Claude Code's `.claude.json` isn't a credential file, and the adapter
  prepares it only when it is absent. When the agent keeps a `.claude.json`
  already, a run marks its working directory, the directory it resolves to,
  and every directory above each, as trusted there, as
  [Run under Claude Code](#run-under-claude-code) says. With `AUTH key`, it
  also approves the run's placeholder there, beside the keys the file approves
  already, as [AUTH under Claude Code](#auth-under-claude-code) says. It
  changes nothing else the file holds. It writes the file in the layout Claude
  Code writes, and can escape a character in a string another way, such as a
  newline as `\u000a`. It leaves alone a kept `.claude.json` that isn't a
  regular file holding a JSON object that `ap` can read, or whose `projects`,
  if it has one, or a record there, isn't an object. With `AUTH key`, it also
  leaves alone one whose `customApiKeyResponses`, if it has one, isn't an
  object, or whose `approved` there, if it has one, isn't an array.
- With `AUTH login`, a run that has something to add to a kept `.claude.json`
  takes Claude Code's lock for saving it first, so it never undoes what
  another run just saved. It breaks a lock that hasn't been renewed for 10
  seconds, as Claude Code does, because a killed run can leave one. When
  another run holds the lock for 30 seconds, the run starts, and leaves the
  file as it is.

#### Guest environment under Claude Code

| Path | Content |
|---|---|
| `~/.claude.json` | Claude Code's first-launch state, generated by the adapter |

| Variable | Set in |
|---|---|
| `CLAUDE_CODE_SANDBOXED` and `DISABLE_AUTOUPDATER` | Every run of `claude` |
| `CLAUDE_CONFIG_DIR` | A run of `claude` with `AUTH login` (see [AUTH under Claude Code](#auth-under-claude-code)) |
| `CLAUDE_CODE_EFFORT_LEVEL` | A run of `claude` 2.0.46 to 2.1.37 with `EFFORT` |
| `CLAUDE_CODE_MCP_STARTUP_WAIT_MS` | A headless run or a session of `claude` with no server from `--mcp-config` (see [MCP under Claude Code](#mcp-under-claude-code)) |
| `ANTHROPIC_API_KEY` | A run of `claude` with `AUTH key` (see [AUTH](#auth)) |
| `CLAUDE_CODE_OAUTH_TOKEN` | A run of `claude` with `AUTH token` |

### Codex

#### Run under Codex

The Codex adapter marks every share as trusted (`trust_level = "trusted"`),
so Codex loads a repository's own configuration, hooks, and rules. When
Codex's working directory isn't in a linked git worktree, Codex loads none of
them from a trusted share that doesn't hold that directory. When Codex's
working directory is in a linked git worktree whose `.git` file points into a
share's main checkout, Codex takes the hooks for each `.codex` directory it
loads from the worktree from the main checkout's `.codex` at the same relative
path, and none from the worktree's own. Codex loads the worktree's own
configuration and rules, and none of the main checkout's. When the worktree's
`.git` file points nowhere in the guest, as when only the worktree is shared,
Codex treats it as a checkout that isn't linked. So it loads the worktree's
own configuration, hooks, and rules, and none of the main checkout's.

The Codex adapter also passes `--dangerously-bypass-hook-trust`, so in a
headless and an interactive run, Codex runs a hook from a share that is its
working directory without asking you to review it. Such a hook runs outside
Codex's sandbox. A hook that Codex takes from a linked worktree's main
checkout also runs without asking you to review it, in a headless and an
interactive run, and outside Codex's sandbox. In a headless run, Codex warns
that the flag is on. In a session, where `codex app-server` takes no such
flag, the session's driver turns on the same setting (`bypass_hook_trust`) as
Codex's thread starts, so Codex runs such a hook without asking you to review
it there too.

#### ap trace under Codex

- Each message that Codex takes starts a turn, even one that it takes while it
  works. A turn that such a message cuts short, or that you interrupt, has
  stop reason `cancelled`.
- A turn that you interrupt in Codex reports no tokens, because Codex keeps
  none for a response that it cut short, and doesn't say whether it cut one.
- A `!` command that you give Codex starts no turn, and is a tool call that is
  part of none. Neither does a slash command that Codex runs itself, such as
  `/compact`.
- When Codex goes on by itself towards a goal that you gave it with `/goal`,
  what it says and does is in the transcript, but is part of no turn.
- No total counts the tokens that Codex uses when no turn is open, as it does
  for `/compact` and for a goal, and `ap trace` says on standard error that
  the transcript leaves something out. It says so too when an error ends what
  Codex does then.
- A tool call of Codex's comes once it ends, so one of a command that Codex
  left running can come in a later turn, or after the last one.
- A call that starts, messages, or interrupts a subagent of Codex's is a tool
  call. With Codex's newer tools for subagents, one that fails isn't in the
  transcript.
- The transcript leaves out an image that Codex makes, a pause that it takes,
  and what a hook tells it.
- A turn that an error ends in Codex has that error as its answer, with ACP's
  code for a missing sign-in when Codex isn't signed in.
- A `/review` in Codex is a turn that reports no tokens and no model, because
  a subagent does the review.
- A session that Codex starts for itself, and not for you, isn't in the
  transcript.
- When a message to Codex holds more than text, when Codex moves its session
  file elsewhere, or when it resumes a session that an older version kept in
  another format, `ap trace` says on standard error that the transcript leaves
  something out.
- Codex keeps a session in a directory for the day. When another run that
  shares the sessions made that directory after this run started, the session
  is still in the transcript. The other run's sessions aren't. Until the run
  ends, `ap trace` can leave out turns of the run's session there.
- When you resume a session in an interactive Codex run, the run's transcript
  holds only the turns that the run added, even when another run started the
  session after this run started. Where `ap` can't tell which turns the run
  added, the transcript can leave out some of them, and `ap trace` says so on
  standard error. When the host is too busy for `ap` to look between the
  harness's read of the session and its first write there, the transcript can
  also hold turns that another run added. In the session that `ap run --resume`
  resumes, turns that another run adds can be in the transcript too.

#### ap acp under Codex

- For Codex, `ap acp` runs `codex app-server`.
- Codex reports a call that starts a subagent as a tool call, and none of
  the subagent's own text, reasoning, or tool calls. A question that the
  subagent asks still goes to the client.
- A call that messages or interrupts a subagent of Codex's is a tool call in a
  session too.
- When Codex asks about a patch, and names a directory that it also asks to
  write in for the rest of the session, the question's `rawInput` holds that
  directory as `grantRoot`.
- While a Codex command runs, its tool call shows at most the last 4 KiB of
  what the command has written so far, cut where a character starts.
- A prompt that Codex gets during a turn waits for that turn to end, because
  Codex would add it to that turn.

#### AGENT under Codex

A Codex release that publishes a code-mode host, which Codex runs its tools
through, has it installed beside Codex, and the lockfile records its digest.
A lockfile from before `ap` recorded the host resolves the Codex version it
locks again.

A Codex release that publishes bubblewrap, which Codex's sandbox runs
commands in, has it installed where Codex looks for its own, and the lockfile
records its digest. A lockfile from before `ap` recorded bubblewrap resolves
the Codex version it locks again.

#### EFFORT under Codex

- With Codex, the adapter also sets the effort of plan mode
  (`plan_mode_reasoning_effort`), so plan mode uses the same level, and a
  project's settings can't pick another.
- With Codex 0.145.0 and later, the adapter also sets the effort a subagent
  starts with (`agents.default_subagent_reasoning_effort`), so a project
  can't use that key to pick another. Codex then refuses to start a subagent
  at a level that the model's metadata doesn't list, and a model Codex
  doesn't know lists none.
- With Codex, a subagent can still run at another effort when the model asks
  for one as it starts the subagent, or, when the working directory is a
  share, when an agent role that its `.codex` defines sets one.

#### MODE under Codex

- With `read` and `ask`, Codex's `read-only` sandbox lets it read every
  file, so the Codex adapter adds no directory with `--add-dir`, which an
  interactive Codex refuses with that sandbox.
  <!-- waived: vendor -->
- Codex's `workspace-write` sandbox keeps network access off by default.
  With `auto`, the adapter turns it on
  (`sandbox_workspace_write.network_access`), because `NETWORK` already
  decides what the agent can reach. With `edit`, it stays off, so Codex asks
  before commands that need the network.
- With `edit` and `auto`, the Codex adapter also empties
  `sandbox_workspace_write.writable_roots`, so a project's settings can't add
  directories the sandbox lets the agent write.
- With `auto`, the Codex adapter also keeps `features.guardian_approval`
  on, and blanks the instructions a project can give the reviewer in
  `[auto_review]`, such as `policy`, so a project can't turn the reviewer
  off or give it instructions with those keys.
- With `auto`, the Codex adapter also keeps `features.guardianv2` off, as
  it is by default, so a project can't use that key to turn on the
  classifier that lets Codex approve an action without asking the reviewer.
- With `read`, `ask`, `edit`, or `auto`, when the working directory is a
  share, a rule in its `.codex/rules` that allows a command lets Codex run
  that command outside its sandbox without asking.
- With `auto`, when the working directory is a share, its
  `.codex/config.toml` can still name a model catalog (`model_catalog_json`)
  that gives Codex's reviewer its own policy, policy template, and model,
  and turns guardian v2's classifier on with its own threshold and
  instructions.
- Every Codex mode except `full` relies on Codex's own sandbox, so the
  guest kernel has to support that sandbox.
- In a headless Codex run, `MODE auto` uses `codex exec --approve-for-me`,
  which selects the same sandbox, approval policy, and reviewer.
- In a session, `codex app-server` takes only `-c` overrides. So `full` is
  the `danger-full-access` sandbox and approval `never`, which
  `--dangerously-bypass-approvals-and-sandbox` sets. With `edit` and `auto`,
  the Codex adapter sets `sandbox_workspace_write.writable_roots` to the
  workspace, in place of `--add-dir` and of the empty list.

#### PLUGIN under Codex

- A plugin rendered for Codex gets a root `plugin.json` in the Agent Plugins
  1.0 format, unless the plugin has a hook on an event Codex fires, or an MCP
  server that names a variable by a key, as
  [PLUGIN across harnesses](#plugin-across-harnesses) says. A plugin with such a
  hook gets `.codex-plugin/plugin.json` for Codex instead, because Codex loads
  no hooks from a root `plugin.json`. One with such a server gets it too,
  because the `mcp.json` beside a root `plugin.json` has no such keys.
- In a plugin rendered with `.codex-plugin/plugin.json`, each `SKILL.md`
  inside a skill, no more than 6 folders below `skills/` and in no hidden
  folder, is checked as a skill of its own, because Codex lists it as one:
  an invalid one fails the build, and its name joins the check for two
  components with one name.
- In a plugin rendered for Codex, a hook handler whose `type` names a type
  Codex doesn't have, such as Claude Code's `http`, is left out with a build
  warning that names it, because Codex loads no hooks from a hooks file that
  has one. One whose `type` is `prompt` or `agent` is left out with a build
  warning that names it too, because Codex reads such a handler and never
  runs it. A handler with text in its `if`, such as `Bash(git push *)`, is
  left out with a build warning that names it too, because Codex ignores an
  `if` and would run the handler on every call. A handler that lacks a field
  Codex needs, such as its `type`, or has one Codex can't parse, such as a
  `null` in the `input` of an `mcp_tool` handler, is left out with a build
  warning that names the field, because that fails the whole file too. A hook
  left with no handlers is left out too, and doesn't count as a hook on an
  event Codex fires.
- In a plugin rendered for Codex, a fraction of a second in a hook handler's
  `timeout` is rounded up, because Codex can parse only a whole number.
- In a Codex agent, a plugin's hook runs without asking you to review it,
  in a headless and an interactive run, because the Codex adapter passes
  `--dangerously-bypass-hook-trust`, as [Run under Codex](#run-under-codex)
  says. Such a hook runs outside Codex's sandbox.
- Under `AGENT codex`, a plugin's MCP server sharing its name with one from
  another plugin or from `MCP` is an error, because Codex shows it by its
  name alone.
- Under `AGENT codex`, a plugin's MCP server named `ap` fails the build in
  every tier, and the error names the server, its plugin, and its line,
  because `ap`'s own server has that name.
- A plugin rendered for Codex whose name a root `plugin.json` can't have is
  an error that names it.
- Codex expands no `${VAR}` in the `.mcp.json` of a plugin with
  `.codex-plugin/plugin.json`, so there `ap` writes, in a stdio server's
  `args` and `env`, the plugin's directory in the guest in place of
  `${PLUGIN_ROOT}`, and in place of `${PLUGIN_DATA}` the data directory that
  Codex gives the plugin's hooks, `~/.codex/plugins/data/<plugin>-ap`.
- `ap build` makes the data directory of a plugin with
  `.codex-plugin/plugin.json`, empty, in the image, and the agent owns it,
  because Codex makes one only for a plugin with a root `plugin.json`. A run
  with `AUTH login` has it too.
- Under `AGENT codex`, `PERSIST home` keeps what a plugin's hooks and MCP
  servers write in the plugin's data directory, in `~/.codex/plugins/data`,
  through a rebuild too, and the plugin itself comes from the image on every
  run.
- Codex starts a plugin's stdio server only by a bare command or a path in
  the plugin. A server rendered for Codex with another command produces a
  build warning that names it, and isn't installed. One with a `${VAR}`
  that Codex doesn't set, any but `${PLUGIN_ROOT}` and `${PLUGIN_DATA}`,
  produces a build warning that names it, and gets the text as it is.

#### SKILL under Codex

- Under `AGENT codex`, each `SKILL.md` inside a skill, no more than 6
  folders below the skills directory and in no hidden folder, is checked as
  a skill of its own, because Codex lists it as one: an invalid one fails
  the build, and its name joins the check for two skills with one name.
  From a remote source, each such `SKILL.md` counts toward the 256 skills
  it may install.

#### MCP under Codex

- On Codex, a server whose name the locked version won't start fails the
  build, and the error names the server. Codex 0.152.0 and later start a
  name made of ASCII letters, digits, and `_-:@/.`, and older versions
  start one made of ASCII letters, digits, and `_-`.
- On Codex, which expands no `${VAR}` in its configuration, the adapter
  gives Codex the variable's name where Codex reads one from the guest
  environment: a stdio server's `env` entry `X` whose value is `${X}`, a
  header whose value is `${VAR}`, and a server's one `Authorization` header
  when its value is `Bearer ${VAR}`, where the name is a letter or `_`, then
  letters, digits, and `_`.
  A server with any other `${VAR}` produces a build warning that names it,
  and gets the text as it is. `ap build --strict` makes that an error.
- From Codex 0.151.0, which otherwise holds the first prompt for 1 second, the
  adapter sets `mcp_optional_startup_grace_ms` to `15000` in
  `/etc/codex/config.toml` in a headless run and in a session. Codex reads that
  file first, so a value in a project's `.codex/config.toml` wins.

#### WORKDIR under Codex

- A headless Codex run can start in a directory that isn't a git repository,
  such as `/home/agent`, because the adapter passes
  `codex exec --skip-git-repo-check`.

#### AUTH under Codex

With `AUTH key`, each run holds the placeholder in `~/.codex/auth.json`,
because an interactive Codex and `codex app-server` don't read
`CODEX_API_KEY`.

#### PERSIST under Codex

<!-- waived: vendor -->
- OpenAI says not to share one `auth.json` across concurrent jobs, and a lost
  race to refresh it can sign Codex out until you sign in
  again. <!-- waived: advice -->For parallel Codex runs, use `AUTH key`.
- With `PERSIST sessions` and no `PERSIST home`, the Codex adapter gives each
  run its own `CODEX_SQLITE_HOME`, because that database's write-ahead log
  can't be shared between VMs. That database is discarded when the run ends,
  so Codex's goals, memory state, and conversation index don't carry over to
  later runs.

#### Guest environment under Codex

| Variable | Set in |
|---|---|
| `CODEX_HOME` | Every run of `codex` |
| `CODEX_SQLITE_HOME` | A run of `codex` with `PERSIST sessions` and no `PERSIST home` (see [PERSIST under Codex](#persist-under-codex)) |
| `CODEX_API_KEY` | A run of `codex` with `AUTH key` |

### OpenCode

#### Grants under OpenCode

- With `AUTH key` under OpenCode, a `MODEL` whose provider's key is in another
  variable widens a grant.
- With `AUTH key` under OpenCode, the grants name the provider that `MODEL`
  names, beside the harness.

#### Run under OpenCode

OpenCode asks to trust no directory, so the OpenCode adapter marks none.
OpenCode loads a project's configuration, agents, commands, and skills from
its working directory and every directory above it.

**Starting OpenCode.** An interactive run starts `opencode --standalone`, and
a headless run starts `opencode run --standalone`, with its standard input
closed, so each run has a private OpenCode server, which ends with the run. A
session starts `opencode acp` (see
[ap acp under OpenCode](#ap-acp-under-opencode)). The adapter prepares no
first-launch state for OpenCode (see
[PERSIST across harnesses](#persist-across-harnesses)).

**Shell commands.** In a headless run and in a session, OpenCode starts each
shell command itself, and not through its `opencode-pty` helper, because
OpenCode fails a command when that helper takes 5 seconds to answer, as it can
on a busy machine. An interactive run keeps the helper, because OpenCode opens
your terminals through it. There, OpenCode starts each shell command itself
too, and the helper only once you open a terminal.

**Sending your prompt.** An interactive run sends its prompt once OpenCode has a
model, which can be after you sign in, even a prompt that opens a menu in
OpenCode's own input, such as a slash command, or one that ends OpenCode there,
such as `exit`. A new run sends no prompt that is only white space. As in a
resumed run, a slash command that OpenCode's server knows runs as a command, and
any other prompt that starts with `/`, such as `/exit`, is sent as it is. In any
other prompt of a new interactive run, each carriage return and each `\r\n`
becomes `\n`, and a prompt whose last word starts with `@` gets a space at its
end.

#### ap trace under OpenCode

- OpenCode doesn't replay whether you interrupted a turn, its run's end cut it
  short, or an error ended it. So, even then, the turn has stop reason
  `end_turn`, if the agent sent an update in it and left no tool call
  unfinished.
- A `!` command that you give OpenCode isn't in the transcript, because
  OpenCode doesn't replay it.
- The `session_info_update` with which OpenCode marks a compaction isn't in
  the transcript, because it is none of a turn's updates.
- A conversation that OpenCode copies into a new session, as `/fork` does,
  isn't in the transcript a second time. A turn that only such a copy still
  has, as after you undo it in the first session, isn't in the transcript
  either.
- When OpenCode answers in such a session before you prompt it there, the
  transcript leaves that answer out. `ap trace` says so on standard error,
  unless the answer has only tool calls, because OpenCode replays those with
  no ID.
- Where OpenCode replays half of a surrogate pair, the transcript has U+FFFD in
  its place. Where that makes two names in one object the same, the transcript
  leaves the update out, and `ap trace` says so on standard error.

#### ap acp under OpenCode

- For OpenCode, `ap acp` runs `opencode acp`, which speaks ACP itself, and
  starts a private OpenCode server for the session.

#### Sessions under OpenCode

- OpenCode answers a prompt whose provider refuses the credentials with
  ACP's `auth_required` error, and goes on, so the OpenCode adapter ends
  the run then.
- When no provider has credentials and OpenCode's free models are off,
  `opencode acp` refuses `session/new` with `CatalogNotReady`
  (`Internal error: No models are available`); the OpenCode adapter treats
  any `CatalogNotReady` on `session/new` when free models are off as
  `auth_required` so the session still reports that the agent isn't signed
  in.

#### AGENT under OpenCode

OpenCode publishes one channel, `latest`.

OpenCode is open source, under the MIT license, so it ships inside images
as-is.

#### MODEL under OpenCode

Under OpenCode, `<model>` names a provider and a model, as
`<provider>/<model>`, such as `anthropic/claude-haiku-5-5`. The provider is
the part before the first `/`, so `openrouter/anthropic/claude-haiku-5-5`
names the `openrouter` provider. A `MODEL` with no `/`, or with nothing
before its first `/`, or between that `/` and a `#` or the end, is a build
error under OpenCode, and the error names the line. So is one with a `#`
before its first `/`, with nothing after a `#`, or with a second `#`, because
OpenCode would leave it out and use its default model.

`MODEL` wins over the model that a project's `opencode.json` names, at its top
level or for `build`, the agent that OpenCode starts with. With `MODE read`,
OpenCode starts with `plan`, so `MODEL` wins for `plan` too. With a `MODEL`, a
project can't turn `build` off. Any other agent that a project gives a model
keeps it, but a headless run always starts with `MODEL`.

With a `MODEL` of any provider but `opencode` and `opencode-go`, the adapter
turns OpenCode's free models off, because an interactive OpenCode could
otherwise send its first prompt to one of them, when the provider that `MODEL`
names loads late.

The prompt that `ap run` gives a new interactive OpenCode goes to `MODEL`, even
if OpenCode lists another provider's models first. OpenCode picks the model for
a slash command, and for a prompt that you type.

In a headless run, a `MODEL` that OpenCode doesn't offer is OpenCode's error,
at run time. An interactive OpenCode shows no error for it, and uses another
model.

Under OpenCode, with no `MODEL` and no provider signed in, the default is a
free model of OpenCode's own `opencode` provider, at `opencode.ai`, which
needs no sign-in. That is no harness host, so under `NETWORK -`, unless a
rule allows it, OpenCode retries each turn for up to an hour, and then the
turn fails, and the run goes on. But a headless run has only one turn, so it
ends then, with status 1.

#### EFFORT under OpenCode

- Under OpenCode, `EFFORT` becomes the variant of the model that `MODEL`
  names, as `<provider>/<model>#<level>`. A variant belongs to a model, so
  `EFFORT` with no `MODEL` is a build error under OpenCode, and the error
  says that `EFFORT` needs `MODEL`. `EFFORT` with a `MODEL` that already
  names a variant, after a `#`, is a build error under OpenCode too, and
  the error names both lines.
- OpenCode takes every level as the name of a variant, so no level is a
  build warning under OpenCode. A variant that the model doesn't have is
  OpenCode's error, at run time. An interactive OpenCode shows no error for
  it, and uses the model with no variant.

#### MODE under OpenCode

- The OpenCode adapter adds the harness's workspace as rules in its file, in
  the same way as [MODE](#mode) says for the command line. In a git
  repository, OpenCode takes the whole repository as its workspace, and not
  only the working directory.
- With `read`, `ask`, and `edit`, OpenCode reads a `.env` file in its
  workspace without asking. With those modes, the adapter turns off OpenCode's
  own tools for creating a git worktree and for moving a session to another
  directory, because OpenCode can use them without asking. OpenCode doesn't ask
  before it changes only its own state, such as a session's title, or asks
  another model.
- With `edit`, OpenCode asks before it edits its own configuration, such as an
  `opencode.json` or a file in `.opencode`, and before it edits `.git` or a
  file in it, because it runs the commands and the plugins that those name. It
  doesn't ask before it edits another file in its workspace that its
  configuration names, such as a formatter's script.
- In the path of a `SHARE` or a `REPO`, OpenCode takes a `*` or a `?` for any
  one character.
- The OpenCode adapter sets the mode in its file,
  `/etc/opencode/opencode.json`, which wins over a project's configuration,
  every time it starts OpenCode. It writes the mode's permission rules at the
  top level and for each of OpenCode's own agents, `build`, `plan`, `general`,
  and `explore`, and picks the agent with `default_agent`. A policy denies
  what no rule can allow, so with `read`, no project's rule allows an edit.
- A project can't turn off or hide any of OpenCode's own agents `build`,
  `plan`, `general`, and `explore`, or change which of them are subagents. One
  that it turned off comes back without OpenCode's own prompt and description
  for it. In every mode, the edit tools of `plan` change nothing but its plans
  in `~/.opencode/plan`, `explore` has no edit tools, and neither `general`
  nor `explore` starts a subagent.
- A project's own agent, which its `opencode.json` or `.opencode/agents`
  defines, carries permission rules of its own, and OpenCode applies them
  after the adapter's. So a subagent that a project defines can run with a
  looser mode than the agent's. With `read`, `ask`, and `edit`, starting a
  subagent asks first.
- Under OpenCode, a command that you approve with `read`, `ask`, or `edit`
  runs with everything that the agent can reach, because OpenCode has no
  sandbox.
- OpenCode saves a rule in its database when you answer a request with
  `allow_always`. `AUTH login` keeps that database, so with it, the rule
  holds in later runs too.
- In a headless OpenCode run, the adapter passes `--auto` only with `full`.
  With any other mode, OpenCode refuses a request that asks, tells the model
  so, and goes on.
- In a session, OpenCode takes its mode from the adapter's file, and never
  from its own session modes.

#### PLUGIN under OpenCode

- OpenCode has no format for a plugin of the components that
  [PLUGIN](#plugin) names, so for OpenCode, each component is written where
  OpenCode reads that kind of file.
- Under `AGENT opencode`, a plugin's skill can't share its name with another
  skill, because OpenCode shows a skill by its name alone. A command shows
  as `/<plugin>/<name>`, and a subagent as `<plugin>/<name>`, so each may
  share its name with one from another plugin.
- Under `AGENT opencode`, a `SKILL` with the name of a plugin that has
  skills is an error, because its folder would hide that plugin's skills
  from OpenCode.
- Under `AGENT opencode`, a plugin's skill named `venv` produces a build
  warning that names it and its plugin, because OpenCode never looks in a
  folder with that name, and is still installed. Its fields get no warning,
  because OpenCode reads none of them.
- A plugin whose folder OpenCode wouldn't read, such as one named `.tools`
  or `node_modules`, is an error that names it. A command or a subagent whose
  name can't be a file's, such as one with a `/`, gets a build warning that
  names it, and is left out.
- Under `AGENT opencode`, a plugin's MCP server sharing its name with one
  from another plugin or from `MCP` is an error, because OpenCode shows it by
  its name alone.
- Under `AGENT opencode`, a plugin's MCP server named `ap` fails the build
  in every tier, and the error names the server, its plugin, and its line,
  because `ap`'s own server has that name.
- Under OpenCode, a plugin keeps its other files in a directory of its own,
  and its MCP servers get its directory in the guest in place of
  `${CLAUDE_PLUGIN_ROOT}` and `${PLUGIN_ROOT}`, and a data directory of its
  own, `~/.local/share/ap/plugins/<plugin>`, in place of
  `${CLAUDE_PLUGIN_DATA}` and `${PLUGIN_DATA}`. `ap build` makes that
  directory, empty, in the image, as it does for `MCP`.
- Under OpenCode, `ap` writes the plugin's directory in the guest in place of
  `${CLAUDE_PLUGIN_ROOT}`, and its data directory in place of
  `${CLAUDE_PLUGIN_DATA}`, in a plugin's commands, its subagents, and each
  skill's `SKILL.md`, because OpenCode gives the model each of them as written,
  and sets no such variable for a command's shell. In each `SKILL.md`, it writes
  the path of the skill's folder in the plugin's directory in place of
  `${CLAUDE_SKILL_DIR}`, so a path from there, such as
  `${CLAUDE_SKILL_DIR}/../../scripts/x.sh`, finds the plugin's own files. Every
  other variable stays as written there, such as `${PLUGIN_ROOT}`, or
  `$CLAUDE_PLUGIN_ROOT` with no braces, and so does every variable in a skill's
  other files.
- Under OpenCode, a symlink in a plugin's skill whose target leaves the skill's
  folder but not the plugin, such as `scripts -> ../../scripts`, leads to the
  same place in the plugin's directory in the guest, because OpenCode reads a
  copy of the folder. For the same reason, in the skill's `SKILL.md`, a path
  that starts with `../` and names a file or a folder of the plugin, or goes
  through a symlink in it, becomes its path in the guest. Such a path holds only
  letters, digits, and `/._-+@%~`, so in `../../scripts/*.sh`, it is
  `../../scripts/`. A path of only `..` parts, such as `../..`, stays as
  written, because it can be about your project instead. Any other relative path
  stays as written, and so does each one in a skill's other files, in a command,
  and in a subagent. Nothing else in a skill's folder changes.
- Under OpenCode, every hook is a component with no equivalent, because
  OpenCode runs no hooks of this kind.
- Under OpenCode, a field that OpenCode can't take, such as a `model` with
  no provider, or the tools that a command allows, gets a build warning
  that names the component's file and the field, and is left out.
- Under OpenCode, `ap` keeps a command's `description` and `model`, and a
  subagent's `description`, `model`, `tools`, and `disallowedTools`. A `model`
  of `inherit` gets no warning, because OpenCode gives a command or a subagent
  with no `model` the conversation's. Each field of a skill's `SKILL.md` that
  Claude Code acts on and OpenCode ignores, such as the tools that it allows,
  gets a build warning.
- OpenCode runs each shell command in a plugin's command, `!` and then text in
  backticks, without asking in any mode, so with `read`, `ask`, and `edit`, such
  a command gets a build warning.
- A subagent's `tools` and `disallowedTools` become permission rules for it in
  the adapter's file, which the adapter writes with the mode's at each start.
  So a tool that the plugin allows still asks, or is refused, as the mode
  says, and a project's configuration can't loosen either. A tool in `tools`
  that OpenCode doesn't have gets a build warning, and is left out. In either
  field, `mcp__*` and a tool of another plugin's MCP server get one too, and are
  left out, because `ap` can't tell which tools OpenCode has for them.
- OpenCode has one permission for every tool that edits files, so a subagent
  that may use one of them may use each, and one that may not use one of them
  may use none. A subagent written for Antigravity that names its `tools` keeps
  those of its plugin's MCP servers, because Antigravity gives every subagent
  each server's.

#### SKILL under OpenCode

- Under OpenCode, the harness's skills directory is
  `~/.config/opencode/skills`. OpenCode reads it after `~/.claude/skills` and
  `~/.agents/skills`, so a skill there wins over one with the same name in
  those. A skill with that name in a project's `.opencode/skills` still wins
  over it.
- Under `AGENT opencode`, a skill named `venv` produces a build warning that
  names it, because OpenCode never looks in a folder with that name, and is
  still installed. `ap build --strict` makes that an error.
- Under `AGENT opencode`, `${CLAUDE_SKILL_DIR}` in the `SKILL.md` of a skill
  from `SKILL` becomes the path of the skill's folder in the guest,
  `/home/agent/.config/opencode/skills/<skill>`, because OpenCode gives the
  model the text as written, and stays as written in the skill's other files.

#### MCP under OpenCode

- Under OpenCode, the file that the adapter writes the servers into is
  `/etc/opencode/opencode.json`, and the servers go under its `mcp.servers`. A
  stdio server becomes a `local` server, and an HTTP server a `remote` one,
  with OAuth off.
- The OpenCode adapter sets `codemode` to false for each server in its
  file, a plugin's included, so OpenCode offers the server's tools to the
  model as tools of their own, as Claude Code does, and not through
  OpenCode's `execute` tool.
- OpenCode also loads the servers in a project's `opencode.json` and
  `.opencode` directory. Where one has the name of a server in the adapter's
  file, OpenCode takes the adapter's, because it reads that file last.
- In a headless OpenCode run, and in an OpenCode session, the first prompt sees
  each server that starts within 15 seconds of OpenCode opening the working
  directory, a project's own included, because the adapter's plugin holds the
  prompt while a server is starting. A server that neither starts nor fails
  holds the first prompt until those 15 seconds have passed.
- Under OpenCode, `${CLAUDE_PLUGIN_ROOT}`, `${PLUGIN_ROOT}`,
  `${PLUGIN_DATA}`, and a relative `cwd` name the directories that
  [MCP](#mcp) says, because `ap` writes each directory's path in the guest in
  their place.
- OpenCode has neither `sse` nor `ws`, so under OpenCode, a server with
  either transport gets the build warning that [MCP](#mcp) gives for a
  transport the harness doesn't have, and isn't registered.
- Under OpenCode, the adapter expands each `${VAR}` and `${VAR:-default}` in
  its file at every run's start, as
  [MCP under Antigravity](#mcp-under-antigravity) says.
- When `ap` replays an OpenCode run into its [transcript](#ap-trace), it starts
  no MCP server, and loads no OpenCode plugin, such as one in
  `~/.opencode/plugins`.
- OpenCode replaces each `{env:VAR}` and `{file:path}` in the text of that
  file, and escapes what it puts there only when the text isn't JSON without
  that, so the adapter escapes each one. A server under OpenCode gets such
  text as it is written, as in `"args": ["{file:/etc/hostname}"]`, and gets a
  variable's value exactly, with its quotes and backslashes.

#### ENV under OpenCode

- Under OpenCode, the name the harness reads for sign-in is the variable of
  the provider that `MODEL` names, from the table under
  [AUTH under OpenCode](#auth-under-opencode). The key of any other provider
  is a name it reads only to reach a model through another provider.

#### SECRET under OpenCode

- Under OpenCode, a key for a provider other than the one that `MODEL` names
  is a name the harness reads only to reach a model through another provider.
  So it is a `SECRET` bound to that provider's host, as in
  `SECRET OPENROUTER_API_KEY @openrouter.ai`.

#### AUTH under OpenCode

Under OpenCode, the sign-in lives in OpenCode's database,
`~/.local/share/opencode/opencode.db`, which holds the conversation history
too, so `AUTH login` keeps that history (see
[PERSIST under OpenCode](#persist-under-opencode)). You choose the provider to
sign in to inside OpenCode, and `ap` never learns it.

For `AUTH key` under OpenCode, `ap` reads the variable of `MODEL`'s provider on
your host, from the table below.

Under OpenCode, each provider that `AUTH key` knows has a row in this
table. The key is bound to the provider's host, and its sign-in hosts are
the other hosts that OpenCode's own sign-in to that provider needs.

| Provider in `MODEL` | Variable | Bound host | Sign-in hosts |
|---|---|---|---|
| `anthropic` | `ANTHROPIC_API_KEY` | `api.anthropic.com` | none |
| `openai` | `OPENAI_API_KEY` | `api.openai.com` | `auth.openai.com` and `chatgpt.com` |
| `openrouter` | `OPENROUTER_API_KEY` | `openrouter.ai` | none |
| `opencode` | `OPENCODE_API_KEY` | `opencode.ai` | none |
| `opencode-go` | `OPENCODE_API_KEY` | `opencode.ai` | none |

- Under OpenCode, `AUTH key` with no `MODEL` is a build error, and the error
  says that `AUTH key` needs `MODEL` to know the provider.
- Under OpenCode, `AUTH key` with a provider outside the table is a build
  error. The error says to write a `SECRET` line for the provider's key,
  bound to its host, and a `NETWORK` rule for that host, in its place.
  <!-- waived: vendor -->
- The `opencode` and `opencode-go` providers send the key for a model in
  Google's format, such as a Gemini model, only in `x-goog-api-key`. That
  header is on the adapter's allowlist (see [SECRET](#secret)), so `AUTH key`
  works for such a model too.

#### PERSIST under OpenCode

- The OpenCode adapter maps each `PERSIST` name to OpenCode's own files. Under
  OpenCode, `PERSIST sessions` or `PERSIST home` without `AUTH login` is a
  build error, and the error says to add `AUTH login`. One database holds
  OpenCode's sign-in and its history, so only `AUTH login` keeps a sign-in,
  as [PERSIST](#persist) says.
- Under OpenCode, one database holds the history of every directory, so two
  host directories that both appear as `~/<name>` in the guest share it.
- Under OpenCode, only one run of the agent can be active at a time with
  `AUTH login` too, as [PERSIST](#persist) says for `PERSIST home`, because
  OpenCode's database keeps a write-ahead log, which can't be shared between
  VMs.
- Under OpenCode, the latest session for `ap run --resume` is the one that
  OpenCode's own session list shows first for the run's working directory,
  which is the session that OpenCode updated last. Under OpenCode,
  `ap run --resume` passes over an archived session, as OpenCode's own
  `--continue` does.
- Under OpenCode, `ap run --resume` also finds a session from when the same host
  directory had another path in the guest, such as before you renamed it and ran
  `ap build --replace`, and moves that session to the new path. Of the latest
  sessions at the new path and at each earlier one, it takes the one that
  OpenCode updated last. It passes over an earlier path at which a run started
  in another host directory too, because OpenCode's database doesn't say which
  of the two a session ran in.
- Under OpenCode, `ap run --resume` sets the session to the agent's `MODEL` and
  `EFFORT`, and to the OpenCode agent that its `MODE` starts with. With no
  `MODEL`, the session keeps the model it had.
- Under OpenCode, an interactive `ap run --resume -p <prompt>` sends `<prompt>`
  through OpenCode's server once its plugins and models have loaded, so the
  prompt reaches the session's model even when OpenCode lists it after the
  session opens. A slash command that OpenCode's server knows runs as a
  command, and an interface-only command such as `/exit` is sent as a prompt.

#### NETWORK under OpenCode

Under OpenCode, the harness hosts follow from `AGENT` and from the provider
that `MODEL` names, so the grants you approve name the harness and the
provider, not their hosts.

- OpenCode's hosts are the bound host and the sign-in hosts of that
  provider's row in the table under
  [AUTH under OpenCode](#auth-under-opencode).
- With no `MODEL`, or with a provider outside that table, OpenCode has no
  harness host, so under `NETWORK -`, the agent can lose its own model.
- A build that changes `MODEL`'s provider under `NETWORK -` asks again, and
  names the hosts the new provider adds, as a change of harness does.
- OpenCode's other calls, such as to `models.opencode.ai` for its catalog
  of models, get no harness host, and a turn works without them.

#### Guest environment under OpenCode

| Variable | Set in |
|---|---|
| `OPENCODE_DISABLE_AUTOUPDATE` | Every run of `opencode` |
| `OPENCODE_DISABLE_FREE_MODELS` | A run of `opencode` with a `MODEL` of any provider but `opencode` and `opencode-go` |
| `OPENCODE_PTY_BIN` | A headless run or a session of `opencode` |
| `AP_REPLAY_POLICIES` | A replay of an `opencode` run for its [transcript](#ap-trace) |
| The variable of `MODEL`'s provider (see [AUTH under OpenCode](#auth-under-opencode)) | A run of `opencode` with `AUTH key` |

`~/.config/opencode` and `~/.local/share/opencode`, the directories of
OpenCode's configuration and data, are reserved under every harness (see
[Paths](#paths)).

### Antigravity

#### Run under Antigravity

Under Antigravity, a project's `.agents/hooks.json` hooks and its
`.agents/mcp_config.json` MCP servers run without a trust question.

When a headless Antigravity run exits 0 before it has printed all that the
model answered, as it can on a busy machine, `ap run` prints the rest, from
the transcript that Antigravity keeps of the conversation. It prints nothing
more when that transcript doesn't start with what was printed, or when
another conversation in the guest got a prompt during the run, such as from
an `agy -p` that the agent ran. When `ap` can't read that transcript, or
another that the run added to, such as when a `-read` rule covers it (see
[PERMISSIONS](#permissions)), `ap run` prints nothing more, and says on
standard error that the answer may be cut short, even if it is whole.
Antigravity's warning that the run ended with no output can still be on
standard error.

#### ap trace under Antigravity

- Antigravity replays a prompt with no ID and no time. So the turns that a
  resumed run added are those from the first one that Antigravity didn't
  replay the same before the run, also after you rewind the conversation with
  `/rewind`.
- When you rewind the conversation and a turn comes out exactly as the one it
  replaced, the transcript leaves that turn out. If the run added no other
  turn, `ap trace` then says on standard error that the transcript leaves
  something out.
- An image that you add to a prompt isn't in the transcript, and `ap trace`
  doesn't say that it's missing, because Antigravity replays only the prompt's
  text.

#### ap acp under Antigravity

- For Antigravity, `ap acp` runs `agy acp`, which speaks ACP itself.
- Antigravity writes the question of its `ask_question` tool as text in the
  turn, which then ends, and the next prompt answers it.

#### Questions under Antigravity

- In a session of an `antigravity` agent under `MODE read`, `ap` answers
  each request by the harness with `reject_once` itself, and none reaches
  the client (see [MODE](#mode)).

#### AGENT under Antigravity

The only channel for `antigravity` is `latest`.

#### EFFORT under Antigravity

- Under Antigravity, some model names end in a hyphen and a level, in any
  case, such as `gemini-3.8-flash-medium`. `EFFORT` with such a `MODEL` and a
  different level is a build error under Antigravity, and the error names both
  lines. When the two levels are the same, every run and session uses that
  level, if the model has it.

#### MODE under Antigravity

- In a headless Antigravity run, a tool call that needs approval is denied,
  and the run exits 0 with no answer.
- Antigravity's `read`, `edit`, and `auto` modes rely on Antigravity's own
  sandbox, so the guest kernel has to support that sandbox.

#### PLUGIN under Antigravity

- A plugin rendered for Antigravity gets `.antigravity-plugin/plugin.json`,
  which Antigravity reads before a root `plugin.json` that the plugin keeps
  among its other files.
- Under `AGENT antigravity`, a plugin's MCP server may share its name with
  one from another plugin or from `MCP`, because Antigravity shows it as
  `<plugin>_<name>`, and a plugin's MCP server named `ap` is installed.
  Antigravity writes `<plugin>` there with a `_` for each character of the
  plugin's name but an ASCII letter or digit, `_`, and `-`, so the server `x`
  of a plugin `a.b` is `a_b_x`.
- In a plugin rendered for Antigravity, `.antigravity-plugin/plugin.json`
  gets the `version` that the plugin's manifest sets, when it is text.
- In a plugin rendered for Antigravity, each subagent's file goes directly
  in `agents/`, because Antigravity reads no folder below it. Of two
  subagents whose files have one name, the second is left out with a build
  warning that names it.
- In a plugin rendered for Antigravity, a subagent's front matter holds its
  name, its description, and its tools, and nothing else, because
  Antigravity loads none with a Claude Code `model` or with `tools` as text.
  `ap` reads it as Claude Code does, so a subagent with no name of its own is
  named after its file, and one with no description gets
  `Agent from <plugin> plugin`. A subagent whose name Antigravity keeps for
  one of its own, which are `self`, `deepagent`, `review-agent`, and
  `teamwork`, is left out with a build warning that names it, and so is the
  second of two with one name in different folders, because Antigravity loads
  neither.
- Under `AGENT antigravity`, two plugins that each have a subagent of one
  name, even in different folders, are an error, because Antigravity shows a
  subagent by its own name, without its plugin or its folder. A subagent that
  `ap` leaves out, or whose name Antigravity keeps for one of its own, doesn't
  count.
- In a plugin rendered for Antigravity, a subagent's `Read`, `Glob`, and
  `Grep` become `read_file`, its `Edit` and `MultiEdit` `edit_file`, its
  `Write` `write_file`, its `Bash` `run_command` and `manage_task`, and its
  `WebSearch` and `WebFetch` `search_web`, as Antigravity's own guide maps
  them. A subagent that sets no `tools` gets all of those, and none keeps one
  that its `disallowedTools` maps to. `tools` and `disallowedTools` count a
  tool without what follows it in parentheses, so `Bash(git:*)` is `Bash`, as
  in Claude Code. Any other tool is left out with a build warning that names
  it, because Antigravity doesn't start a subagent that names a tool it
  doesn't have. A tool of an MCP server gets no such warning, because
  Antigravity gives each subagent the tools of every server, whatever its
  `tools` says. One that `disallowedTools` names gets a build warning that the
  subagent keeps it.
- In a plugin rendered for Antigravity, the hooks go under one hook named
  after the plugin, in `hooks.json`. A hook on an event that takes no
  matcher, such as `SessionStart` or `Stop`, gets the handlers of each
  group it keeps. A hook on `PreToolUse` or `PostToolUse` gets Antigravity's
  names for the tools that its matcher names in Claude Code: `run_command` for
  `Bash`, `view_file|read_file` for `Read`, `write_to_file|write_file` for
  `Write`, `replace_file_content|edit_file` for `Edit`,
  `multi_replace_file_content|edit_file` for `MultiEdit`, `notebook_edit` for
  `NotebookEdit`, `find_by_name` for `Glob`, `grep_search` for `Grep`,
  `list_dir` for `LS`, `read_url_content` for `WebFetch`, `search_web` for
  `WebSearch`, and `invoke_subagent` for `Agent` and `Task`. A matcher that is
  empty, `*`, or `.*` stays as written, and so does each name of a tool of
  Antigravity's own.
- In a plugin rendered for Antigravity, `ap` reads a matcher as Claude Code
  does. One with nothing but letters, digits, `_`, `-`, spaces, `|`, and `,` is
  a list of whole names. Any other is a regular expression, which also matches a
  part of one of Claude Code's names, so `Edit|mcp__.*` covers `NotebookEdit`
  too. In one, each part between two `|` is a name or a group of such parts,
  with a `^`, `$`, or `.*` at its ends, and groups go up to 8 deep. A part that
  matches every MCP tool, such as `mcp__.*`, becomes `call_mcp_tool|mcp_.*`,
  because Antigravity offers the model an MCP server's tools through
  `call_mcp_tool`, or under names of their own, `mcp_<server>_<tool>`. One that
  matches only some of them, such as `.*Search.*`, covers none of them. A
  matcher with a part that is nothing but `.*`, such as `Bash|.*`, becomes `*`.
  Each other part that `ap` knows no tool for, such as `Skill`,
  `mcp__github__.*`, or `Web(Fetch|Search)`, is left out with a build warning
  that names it, and a group whose matcher has no other part is left out too.
- In a plugin rendered for Antigravity, a `SessionStart` group whose
  matcher, read the same way, doesn't match `startup` is left out with a
  build warning that names it, because Antigravity runs a `SessionStart` hook
  only when a conversation starts. A matcher that is empty, `*`,
  `startup,resume`, `^startup$`, or `start.*` matches it, and `start(up)?`,
  which has a group inside a part, doesn't. The other parts of a matcher that
  matches it, such as `resume` in `startup,resume`, get no warning.
- In a plugin rendered for Antigravity, a hook handler whose `type` isn't
  `command` is left out with a build warning that names it, because
  Antigravity runs only `command` handlers. One with text in its `if`, such
  as `Bash(git push *)`, is left out with a build warning that names it too,
  because Antigravity ignores an `if` and would run the handler on every
  call. A hook left with no handlers is left out too.
- A plugin rendered for Antigravity that keeps a hook on `PreToolUse` or
  `PostToolUse` gets a build warning that names the event, because a script
  written only for Claude Code can't read the call, which Antigravity gives it
  in `toolCall` and not in `tool_name` and `tool_input`, and can't deny it
  with a `permissionDecision` or with exit code 2. `ap` doesn't translate the
  call or the answer, and keeps the hook, because one that needs neither, such
  as one that formats the whole project, still works.
- A plugin rendered for Antigravity that keeps a `SessionStart` hook gets a
  build warning that names the event, because only an answer in Antigravity's
  own form, `injectSteps`, reaches the model, and not the plain output or the
  `additionalContext` that Claude Code gives it. `ap` doesn't translate that
  output, and keeps the hook, because one that only prepares the machine still
  works.
- In a plugin rendered for Antigravity, a hook handler whose `timeout` is
  missing or isn't a number above 0 gets 60 seconds, as Antigravity's own import
  of a Claude Code plugin writes, and not the 30 that Antigravity gives one
  without. A fraction of a second is rounded up, and a `timeout` above
  2147483647 becomes that, because Antigravity loads no hooks from a file that
  has either.
- In a plugin rendered for Antigravity, `${CLAUDE_PLUGIN_ROOT}` and
  `${CLAUDE_PLUGIN_DATA}` become `${PLUGIN_ROOT}` and `${PLUGIN_DATA}` in its
  MCP servers. In a hook's command, which Antigravity runs in the plugin's
  folder, `${CLAUDE_PLUGIN_ROOT}` and `$CLAUDE_PLUGIN_ROOT` become `.`, as
  Antigravity's own import of a Claude Code plugin writes them, and
  `${CLAUDE_PLUGIN_DATA}` and `$CLAUDE_PLUGIN_DATA` become `${PLUGIN_DATA}`.
  A stdio server's command that names a file in the plugin becomes the
  file's path in the guest, below `~/.gemini/config/plugins/<plugin>/`,
  because Antigravity expands no variable in a command. An Agent Plugins
  1.0 stdio server with no `cwd` starts in the plugin on Antigravity too,
  and the `cwd` of an Agent Plugins 1.0 or Codex stdio server that starts
  with `./` becomes a path below `${PLUGIN_ROOT}`.
- In a plugin rendered for Antigravity, `${CLAUDE_PLUGIN_ROOT}` in a
  subagent's file or a skill's `SKILL.md` becomes the plugin's path in the
  guest, `/home/agent/.gemini/config/plugins/<plugin>`, because Antigravity
  gives the model each of them as written, and sets no such variable for the
  model's commands. `$CLAUDE_PLUGIN_ROOT`, with no braces, stays as written
  there, as under Claude Code, and so does every variable in a skill's other
  files.
- In a plugin rendered for Antigravity, `${CLAUDE_PLUGIN_DATA}` in a subagent's
  file or a skill's `SKILL.md` becomes the plugin's data directory in the guest,
  `/home/agent/.gemini/antigravity-cli/plugin_data/<plugin>`, which Antigravity
  makes when it starts.
- In a plugin rendered for Antigravity, `${CLAUDE_SKILL_DIR}` in a skill's
  `SKILL.md` becomes the path of the skill's folder in the guest.
- In a plugin rendered for Antigravity, `skills/`, `agents/`, and `rules/` keep
  each file that Antigravity reads no component from, such as
  `skills/shared/guide.md` or `rules/style.md`, so a text that names one by its
  path still finds it. `ap` takes out only each `SKILL.md`, with `SKILL` in any
  case, in `skills/` and directly in its folders, each `.md` file directly in
  `agents/`, each `agent.md`, with `agent` in any case, directly in a folder of
  `agents/`, and, directly in `rules/`, `AGENTS.md`, `GEMINI.md`, and each `.md`
  file whose front matter has a `trigger` or a merge key, or takes more than 64
  KiB. A symlink at one of the three folders, directly in one, or in place of
  one of those files goes too. The files of a skill that moves, such as from
  `skills/group/a/` to `skills/a/`, also stay where they were.
- In the `mcp_config.json` of each plugin from `PLUGIN`, Antigravity expands
  only `${PLUGIN_ROOT}` and `${PLUGIN_DATA}`, so the adapter leaves those two
  as written, and expands any other `${VAR}` and `${VAR:-default}` at every
  run's start, as [MCP under Antigravity](#mcp-under-antigravity) says.
- A plugin's MCP server rendered for Antigravity with `${PLUGIN_ROOT}` or
  `${PLUGIN_DATA}` in its `command`, `url`, or `headers`, where Antigravity
  expands neither, or with any other `${` that isn't `${VAR}` or
  `${VAR:-default}`, such as `${user_config.key}`, produces a build warning
  that names it, and gets the text as it is.

#### SKILL under Antigravity

- Under `AGENT antigravity`, the harness's skills directory is
  `~/.gemini/config/skills`. Antigravity loads no nested `SKILL.md` inside a
  skill and skips no skill named `synced`.
- Under `AGENT antigravity`, `${CLAUDE_SKILL_DIR}` in the `SKILL.md` of a skill
  from `SKILL` becomes the path of the skill's folder in the guest,
  `/home/agent/.gemini/config/skills/<skill>`, because Claude Code replaces it
  and Antigravity gives the model the text as written. It stays as written in
  the skill's other files.

#### MCP under Antigravity

- Under `AGENT antigravity`, the file that the adapter writes the servers into
  is `~/.gemini/config/mcp_config.json`, with `command` for a stdio server and
  `serverUrl` for an HTTP server. Because Antigravity reads that file in every
  run and expands no `${VAR}` there, the adapter expands `${VAR}` and
  `${VAR:-default}` against the guest environment and places the file at every
  run's start, over any persisted home, for interactive, headless, and session
  runs, and passes no servers in `session/new`.
- Under `AGENT antigravity`, a `${VAR}` whose variable isn't set expands to
  nothing, `${VAR:-default}` expands to the default when the variable isn't
  set or is empty, any other `${` stays as written, and what a variable
  expands to isn't expanded again. There, a variable whose value isn't UTF-8
  counts as one that isn't set.
- A headless Antigravity run holds the first prompt for longer than those 15
  seconds, because Antigravity does so by itself.
- When Antigravity still holds that prompt 30 seconds after it starts, `ap`
  ends the start of each MCP server that hasn't started, and the run goes on
  without it. This covers the servers of plugins, of the project, and of any
  other `SHARE` or `REPO` directory too. When Antigravity first starts a server
  less than 15 seconds before that limit, or after it, the limit moves to 15
  seconds after that start. `ap` kills the processes of a stdio server, and
  closes Antigravity's connections to the host and port of an HTTP server. It
  kills no process that can be one of a server that has started, such as when
  the scripts of two servers each replace themselves with another program. It
  ends nothing when a `-read` rule covers Antigravity's transcripts (see
  [PERMISSIONS](#permissions)), because it can't tell when Antigravity sends the
  prompt.
- In an Antigravity session, the first prompt sees every server in that file
  that starts within 15 seconds of Antigravity opening its session, because `ap`
  holds the prompt until Antigravity lists each server's tools in
  `~/.gemini/antigravity-cli/mcp`. A server that doesn't start holds the first
  prompt until those 15 seconds have passed.
- In an Antigravity session, `ap` holds the first prompt too for each server in
  the `mcp_config.json` of a plugin in `~/.gemini/config/plugins`, so the
  prompt sees each one that starts within those 15 seconds. A plugin that is
  turned off, as `agy plugin disable` does, doesn't hold the prompt, because
  Antigravity starts none of its servers.
- In an Antigravity session, a server whose `disabled` is true in each file
  that names it, as `agy mcp disable` sets it, doesn't hold the first prompt,
  because Antigravity starts that server but offers the model none of its tools.
- In an Antigravity session, the first prompt sees the project's servers in the
  same way: those in `.agents/mcp_config.json`, and those of each plugin in
  `.agents/plugins`, in each directory of the harness's workspace (see
  [MODE](#mode)), and in each directory above one of those up to the one that
  holds `.git`, if one does. Antigravity starts these only once it takes a
  prompt, so `ap` lists them in `~/.gemini/config/mcp_config.json` while
  Antigravity starts, and takes them out before the first prompt. Antigravity
  reads `.agent`, `_agent`, and `_agents` as it reads `.agents`, and so does
  `ap`.
- In an Antigravity session, a `.git` directory that has no `HEAD`, and a `.git`
  symlink that leads nowhere, count as no `.git`, as they do for Antigravity.
- In an Antigravity session, `ap` follows a symlink to a project's `.agents`, to
  its `mcp_config.json`, to its `plugins`, to a plugin, or to a plugin's
  manifest only when the file that it reads there is in a directory of the
  workspace, or in the repository that holds one, because Antigravity follows no
  other. A plugin's own `mcp_config.json` can be a symlink to any file that the
  agent can read, because Antigravity follows that one anywhere.
- In an Antigravity session, where several of these have a server of the same
  name, the one in `~/.gemini/config` runs. Without one there, an
  `.agents/mcp_config.json` comes before a plugin, and then the `.agents`
  whose path sorts first comes first. Antigravity sorts these paths as a
  `file` URL has them, with `%20` for a space, so `/srv/a b/.agents` comes
  before `/srv/a-b/.agents`, which comes before `/srv/a/.agents`.
- Where several of the project's files have a server of the same name, the
  `disabled` of the last in that order says whether the first prompt waits for
  it, because that one decides whether Antigravity offers the model its tools.
  There, an entry that isn't an object, or whose `disabled` is neither a
  boolean nor `null`, doesn't count, because Antigravity doesn't read it.
- Of the project's plugins whose manifests give the same name, Antigravity
  loads only the first in that order, so `ap` lists no server of the others.
- In an Antigravity session, the manifest of a project's plugin is the first
  that is there of `.antigravity-plugin/plugin.json`,
  `.gemini-plugin/plugin.json`, and `plugin.json`. When Antigravity can't read
  that one, it loads no other, so `ap` lists none of the plugin's servers. The
  same goes for one with the `$schema` of an Agent Plugins version other than
  1.0.0, and a `$schema` of any other kind changes nothing. A plugin with the
  `$schema` of Agent Plugins 1.0.0 loads, but Antigravity takes its servers from
  another file, so `ap` lists none from its `mcp_config.json`.
- In an Antigravity session, `ap` lists the servers of an Agent Plugins 1.0.0
  plugin from the `mcp.json` at its root, which can be a symlink to any file
  that the agent can read. It lists none from one whose `$schema` is neither a
  string nor `null`, or is any Agent Plugins schema but that of an `mcp.json` in
  1.0.0. It lists no server there that Antigravity wouldn't start, such as one
  whose `type` is neither `stdio` nor `streamable-http`, a `stdio` one whose
  `command` is neither a name nor a path that starts with `./` and stays in the
  plugin, a `streamable-http` one with no `url`, or one with a value of the
  wrong type in a key that Antigravity reads. A server's `disabled` counts for
  nothing there, because Antigravity doesn't read it.
- In an Antigravity session, `ap` reads the servers of an MCP file with `//` or
  `/* */` comments, with a comma after the last entry of an object or an array,
  or with a byte order mark, and reads such a manifest of a project's plugin,
  because Antigravity does. It lists none from a file that ends in a `//`
  comment with no newline, or from an `mcp.json` with a byte order mark, because
  Antigravity starts none of those.
- In an Antigravity session, a key of an MCP file counts in any case, such as
  `Command`, and of a server or a key given twice, the last counts. Where both
  values of the key are objects, such as two of `mcpServers` or `env`, the
  members of both count.
- In an Antigravity session, `ap` lists no server of an `mcp_config.json` whose
  `command`, `args`, `env`, `cwd`, `url`, `serverUrl`, `headers`, `disabled`,
  `enabledTools`, `disabledTools`, or `timeoutSeconds` has a value of the wrong
  type, because Antigravity doesn't start it.
- In an Antigravity session, `ap` reads no more than 64 KiB of each of the
  project's files, and lists none of the project's servers if they would make
  `mcp_config.json` larger than that, so the first prompt may not see them.
- In an Antigravity session, `ap` reads the project's files as the user `agent`,
  so it lists no server from a file that only root can read, even through a
  symlink in the project. It lists none from a file that isn't a regular one,
  such as a FIFO.
- When `ap` replays an Antigravity run into its [transcript](#ap-trace), it
  starts none of the agent's MCP servers.
- Antigravity has neither `sse` nor `ws`, so under `AGENT antigravity`, a
  server with either transport gets the build warning that [MCP](#mcp) gives
  for a transport the harness doesn't have, and isn't registered.

#### AUTH under Antigravity

Under Antigravity, `AUTH login` keeps Antigravity's three credential
files under `~/.gemini/antigravity-cli` and `~/.config/antigravity`,
without keeping `settings.json` unless `PERSIST home` is set (see
[PERSIST](#persist)).

<!-- waived: vendor -->
- Google's [terms for Antigravity](https://antigravity.google/terms), read
  on 2026-12-12, permit running the unmodified harness through its supported
  interfaces, such as ACP and its headless mode, and forbid using its
  sign-in in other software, changing or bypassing the harness, using it as
  a raw model proxy, or sharing a sign-in with other people.

#### PERSIST under Antigravity

- Under `AGENT antigravity`, with or without `AUTH login`, `PERSIST home`
  leaves out `~/.gemini/antigravity-cli/mcp`, because Antigravity lists there
  the tools of each MCP server it starts, and a list from an earlier run would
  pass for a server that has started.
- Under Antigravity, only one run of the agent can be active in a session
  history at a time, because Antigravity opens the SQLite databases in
  `~/.gemini/antigravity-cli/conversations/` with write-ahead logs, which
  can't be shared between VMs; a second run in the same history fails.
- Under Antigravity, the latest session for `ap run --resume` is the `<id>.db`
  SQLite database in the run's history that changed last, counting its `-wal`
  file when it holds a change. `ap` reads no conversation's directory, so
  `ap run --resume` resumes the latest conversation in that history, whatever
  directory in it the conversation ran in, and passes `--resume <id>` to
  `agy`.

#### NETWORK under Antigravity

Under Antigravity, the harness hosts are `aicode.googleapis.com`,
`businessaicode.googleapis.com`, `daily-cloudcode-pa.googleapis.com`,
`generativelanguage.googleapis.com`, `oauth2.googleapis.com`, and
`www.googleapis.com`; telemetry (`play.googleapis.com`), plugin marketplace
manifests (`www.gstatic.com`), and profile avatars
(`lh3.googleusercontent.com`) get no harness host.

With `AUTH key`, the proxy also refuses a request to the key's host whose query
has a parameter named `access_token`, `bearer_token`, `oauth_token`, `key`,
`$key`, `$ct`, `$httpHeaders`, or `$req`, because each can bring a credential to
Google. It refuses one whose name is percent-encoded, or comes after a byte
order mark, too.

With `AUTH key`, the proxy also refuses a request to the key's host whose path
is `/batch`, `/upload/batch`, or `/resumable/upload/batch`, because each request
in a batch can bring a credential of its own. It refuses such a path that is
percent-encoded, has a backslash in place of a slash, or has extra slashes, too.

With `AUTH key`, the proxy also refuses a request to the key's host when a
header's value contains `application/x-www-form-urlencoded`, in any case,
because Google reads a key from a form in the body.

With `AUTH key`, the proxy also refuses a request to the key's host that has an
`X-Goog-Upload-Header-Authorization` or `X-Goog-Upload-Header-X-Goog-Api-Key`
header, because Google reads a credential from each in an upload. It refuses one
with a header whose value contains `multipart/`, in any case, too, because a
part of a multipart upload can be a form.

#### Guest environment under Antigravity

| Variable | Set in |
|---|---|
| `GEMINI_API_KEY` | A run of `antigravity` with `AUTH key` |
| `AGY_CLI_DISABLE_AUTO_UPDATE` | Every run of `antigravity` |

`~/.config/antigravity`, the directory of Antigravity's sign-in scope, is
reserved under every harness (see [Paths](#paths)).

#### Agents calling agents under Antigravity

- Under `antigravity`, the adapter adds no allow rule for `ap`'s own MCP
  server in any mode, so its tools ask in `read`, `ask`, and `edit` (and
  are refused in headless runs and `read` sessions), stay under
  Antigravity's reviewer in `auto` (or ask, as in `edit`, when `auto` falls
  back), and run without asking in `full`.

## Example

````
AGENT claude:2.1.319
OS standard

SYSTEM
```
You are a helpful assistant that can do many things.

You are particularly good at developing Rust applications that are simple
to use, even when they are very complex underneath.
```

MODEL opus
EFFORT high
AUTH login

# A grant. The GitHub MCP server below sends the placeholder, and the proxy
# swaps in the real token on connections to api.githubcopilot.com.
SECRET GITHUB_PERSONAL_ACCESS_TOKEN @api.githubcopilot.com
ENV LOG_LEVEL debug

REPO jgabor/agent-plus
PLUGIN https://github.com/anthropics/claude-plugins-official/tree/main/external_plugins/context7
SKILL https://github.com/anthropics/skills/tree/main/skills/algorithmic-art
MCP https://github.com/anthropics/claude-plugins-official/tree/main/external_plugins/github
ADD ./fixtures/database.sqlite
SHARE ./references
# A grant, for write access and for a path outside the build context.
SHARE /var/log/output.log rw
# Without this, the agent would start in /home/agent, because the REPO and
# `SHARE ./references` are two directories.
WORKDIR ~/git/agent-plus

# The rules are grants too, with the hosts that Claude Code needs for its model
# and sign-in.
NETWORK -
NETWORK +kagi.com
NETWORK +github.com
NETWORK +mcp.context7.com
NETWORK +api.githubcopilot.com
NETWORK +https://codeberg.org/forgejo/forgejo
# A grant, which says that it may call no agent.
POLICY -
PORT 5173

COMPRESSION 3
````

## Host requirements

| Host | Status | Requirement |
|---|---|---|
| Linux x86_64 | v0.1.0 | Read and write access to `/dev/kvm` |
| macOS 15 or newer on Apple Silicon | v0.1.0 | Hypervisor.framework, and an `ap` signed with its entitlement |

**Planned.** After v0.1.0, `ap` will run on Linux arm64, which will need read
and write access to `/dev/kvm`, and on Windows x86_64, which will need Windows
Hypervisor Platform enabled.

<!-- waived: policy -->
Support for macOS on Intel isn't planned.

<!-- waived: why -->
macOS 15 is the first with an interrupt controller for arm64 guests in
Hypervisor.framework.

<!-- waived: vendor -->
macOS lets `ap` start a VM only when its code signature, which can be an ad hoc
one, has the `com.apple.security.hypervisor` entitlement. Without it, a command
that starts a VM fails, and the error names the entitlement, and `codesign` as
the program that adds it.

On macOS, a command that starts a VM fails inside another sandbox, such as one
that `sandbox-exec` starts, because `ap` can't confine itself there.

On Linux, a run with a share or persisted state needs Linux 5.19 or newer
with Landlock on. Without it, the run fails before the harness starts, and the
error says what it needs.

<!-- waived: pointer -->
[Run](#run) says what `--gui` needs.

On every host, `ap apply` needs `git` to import a branch (see
[SHARE](#share)).

With no `git` on your host, a build with a remote source (see
[Sources](#sources)) fails and says that it needs `git`.

The guest's CPU architecture always matches the host's. <!-- waived: vendor -->
Debian builds the same packages for both.

The TLS backend, graviola, needs these CPU features:

- **x86_64:** AES-NI, SSSE3, AVX, AVX2, ADX, BMI2, and
  PCLMULQDQ. <!-- waived: example -->In practice, Intel Broadwell or AMD Zen and
  newer.
- **arm64:** AES, SHA2, PMULL, and NEON (the ARMv8 crypto
  extensions). <!-- waived: example -->Apple M1 and newer
  qualify. <!-- waived: example -->A Raspberry Pi 4 does not.

## Compatibility

<!-- waived: intro -->
This section defines the compatibility contract of the open Agentfile
specification apart from the contract of the `ap` implementation.

### Agentfile specification

<!-- waived: intro -->
The Agentfile and lockfile contracts belong to the specification and apply to
every implementation.

<!-- waived: policy -->
- **Editions.** An unversioned Agentfile permanently belongs to edition 1, the
  original language edition, including every backward-compatible addition to
  that edition. <!-- waived: policy -->Edition 1 has no `SPEC` line.
  <!-- waived: policy -->
- **Additive changes.** A change within edition 1 preserves the meaning of
  every Agentfile the edition already accepts. <!-- waived: policy -->New
  behavior arrives only as a new instruction or an unquoted `--` argument in a
  position the previous grammar already rejected.
  <!-- waived: policy -->
- **Future editions.** When an incompatible semantic change becomes
  unavoidable, a future `SPEC 2` line introduces a new language edition while
  unversioned files keep edition-1 semantics.
  <!-- waived: term -->
- **Lockfile format.** The `Agentfile.lock` format header is an integer
  version (`LOCK <n>`), independent of Agentfile editions and implementation
  release versions. <!-- waived: term -->`LOCK 1` is the initial lockfile
  format. <!-- waived: policy -->Incompatible schema changes bump `LOCK` so
  readers can detect an unsupported format without rewriting it. A `LOCK 1`
  lockfile has `LOCK 1` as its first record, and a reader refuses an
  unsupported `LOCK <n>`, an unknown record, or a malformed record before
  rewriting the file.
  <!-- waived: policy -->
- **Security corrections.** A security correction may refuse previously
  accepted input, and never authorizes wider host access without approval.

### `ap` implementation

<!-- waived: intro -->
These rules govern releases of the `ap` binary and its CLI and control API.

<!-- waived: policy -->
- **Release contract.** SPEC.md at a release tag is that release's contract,
  and `main` describes the next release.
  <!-- waived: policy -->
- **Pre-1.0 releases.** Before 1.0, a patch release, which changes only `z` in
  `0.y.z`, breaks nothing covered. <!-- waived: policy -->A new `0.y` release
  may withdraw or change covered behavior. <!-- waived: policy -->For syntax
  or input-detectable changes, it provides actionable refusals and documented
  migration. <!-- waived: policy -->For behavior changes that input cannot
  identify, such as defaults, exit statuses, or API fields, it provides
  documented migration notes.
  <!-- waived: policy -->
- **1.0 and later.** From 1.0 onward, nothing covered breaks.
  <!-- waived: term -->
- **Covered surfaces.** Covered surfaces are documented CLI flags, exit
  statuses, documented machine-readable output, and
  `ap api`. <!-- waived: policy -->ACP protocol versioning, advertised
  capabilities, and `_ap/agents` and `_ap/runs` extensions evolve
  independently of Agentfile editions, and stay covered as part of
  `ap api`. <!-- waived: policy -->Ordinary human-facing diagnostic prose and
  internal store layouts are not covered unless SPEC.md specifies them.
  <!-- waived: policy -->
- **Exceptions.** Exceptions to this contract are security fixes,
  spec-conformance bug fixes (not changed preferences), errors in SPEC.md,
  upstream harness changes outside `ap`'s control, and features marked
  experimental.
- **Compatibility diagnostics.** When `ap` refuses an unknown instruction, an
  unquoted `--` argument (including an `ENV` key), or an unknown lockfile
  format or record, the error names `ap`'s version as `ap --version` prints it
  and says that a later `ap` may support it. This holds across `ap build`,
  `ap update`, `ap fmt`, `ap lint`, `ap check`, and running sessions that read
  `Agentfile.lock`; a running session still reports the error on standard error
  and continues without modifying the lockfile.
- **Lockfile writes.** `ap build`, `ap update`, and running sessions that
  record `MODEL` write `LOCK 1` as the first line of `Agentfile.lock`,
  convert headerless legacy lockfiles on a successful write without
  discarding valid pins, and refuse an unsupported `LOCK <n>`, unknown
  record, or malformed record before any resolution or replacement.
