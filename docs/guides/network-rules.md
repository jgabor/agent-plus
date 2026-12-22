---
title: Write network rules
description: Start an agent closed, and allow only what it needs.
weight: 3
params:
  spec: [grants, build, run, ap-inspect, ap-logs, network, policy, harnesses]
---

`NETWORK` decides which destinations an agent can reach. This guide starts
an agent with the network closed, finds out what it reaches for, and allows
only what it needs.

You need an agent to work with, such as the `coder` agent from
[Run Claude Code, Codex, Antigravity, or OpenCode on a
repository](run-on-a-repository.md).

## Start closed

`ap init` writes `NETWORK -` into each Agentfile it makes, which reads:

```
AGENT claude:latest
AUTH login
NETWORK -
POLICY -
```

`NETWORK -` denies every destination that no rule allows. The hosts the
harness needs for its model and sign-in stay allowed, so the agent never
loses its own model.

OpenCode works with many providers, so for it, those hosts follow from the
provider that `MODEL` names, as in `MODEL anthropic/claude-haiku-5-5`. With no
`MODEL`, or with a provider that
[`AUTH key`](../reference/agentfile/auth.md#opencodes-providers) doesn't
know, none stay allowed, so add a rule for each host that its model needs.

Without any `NETWORK` line, the default is `-` too. A bare `NETWORK +`
allows every destination: your local network, services on your host's
network addresses, and a cloud's metadata service when your host runs in
one. Read the `NETWORK` lines of any Agentfile you didn't write.

## See what it reaches for

Run the agent, and let it do its work. When the run ends, `ap` prints the
hosts that `NETWORK` blocked on standard error, each with the rule that
would allow it. It never asks during the run, and it never adds a rule
itself.

For every decision, allowed ones too, find the run's name, and read its
log:

```sh
ap ps -a
ap logs k3x9q2mf
```

After the run's output, `ap logs` prints one line for each network
decision: the time, `allow` or `deny`, the destination, and the rule that
decided.

`ap build` helps before a run, too. It lists the hosts that the agent's
plugins and MCP servers declare, and for each one the policy would deny, it
suggests a rule for that exact host.

## Allow a host

A host rule allows a host and its subdomains, on any port:

```
NETWORK +registry.npmjs.org
```

Add a port to allow only that port, as for git over SSH:

```
NETWORK +github.com:22
```

Matching follows the dots: `+kagi.com` matches `api.kagi.com`, but never
`notkagi.com` or `kagi.com.evil.net`. Names match in any case.

## Allow part of a site

A URL rule allows a scheme, one exact host, and the paths under a prefix:

```
NETWORK +https://github.com/jgabor/agent-plus
```

- It matches `https://github.com/jgabor/agent-plus/issues`, but never
  `https://github.com/jgabor/agent-plus-evil`, because paths match whole
  segments.
- It doesn't cover subdomains. It doesn't cover
  `https://github.com/jgabor/agent-plus.git` either, which `git clone`
  uses, because `agent-plus.git` is another segment.
- A download that redirects to another host, as GitHub's release assets do,
  needs a rule for that host too.

To read the path, the proxy decrypts the agent's TLS to that host, with a
certificate authority made for each run, which the guest trusts. On a host
with URL rules, a request whose path is unusual, such as one with an
encoded slash or a dot segment, is denied, and so is traffic that isn't
HTTP.

## Deny part of an allowed site

```
NETWORK +github.com
NETWORK -gist.github.com
```

The most specific rule wins, so the order of the lines never matters. A
URL rule beats a host rule, a longer path beats a shorter one, and a host
with more labels beats one with fewer. Two rules that are as specific as
each other, with opposite signs, deny. With these two rules and
`NETWORK -`:

| Request | Result | Deciding rule |
|---|---|---|
| `https://github.com/torvalds/linux` | allow | `+github.com` |
| `https://gist.github.com/x` | deny | `-gist.github.com` |
| `https://api.anthropic.com/v1/messages` | allow | a harness host, for `claude` |
| `https://codeberg.org/forgejo/forgejo` | deny | the default, `-` |

Because one connection can carry requests for several names, a narrower
`-` rule under a `+` rule makes the proxy decrypt every TLS connection that
the `+` rule allows.

## Check a destination without a run

```sh
ap inspect coder --network=https://gist.github.com/x
```

`ap inspect` prints one line: `+` or `-`, the destination, and the rule
that decides. It exits 0 for `+` and 1 for `-`. It decides from the rules
you approved, so build the agent first. It starts no VM, and connects
nowhere.

A destination is written as a rule writes it, without the sign: a URL, a
host, a host with a port, or an address. When a name gets `+`, `ap inspect`
also says on standard error that a run can still deny the connection, such
as by an IP rule for the address the name resolves to.

## Try a rule for one run

```sh
ap run coder --network=+docs.rs
```

`--network` adds a rule for this run only, and needs no approval, because
you typed it. A bare rule, `--network=+` or `--network=-`, replaces the
Agentfile's default, and a rule on the command line wins a tie with one in
the Agentfile.

## Keep the rule

To keep a rule, add it to the Agentfile, and build again:

```sh
ap build ~/agents/coder
```

A wider network policy is a grant, so the build shows what changed, and
asks you to approve it. Any change to the rules widens the policy, apart
from removing a `+` rule or adding a `-` rule, and a build that only
narrows it doesn't ask. Removing a `+` rule asks too when it makes the
proxy check less of what goes to a host that stays allowed: when it was the
host's last URL rule, or when it had a narrower `-` rule under it.

## Reach a service on your host

Services that listen on your host's loopback interface are reachable only
as `host.ap.internal`, and only when a `+` rule names it:

```
NETWORK +host.ap.internal:5432
```

The agent then connects to `host.ap.internal` on port 5432. Any other
connection to a loopback address is refused, and an IP rule can't allow
one.

## Allow addresses

An IP rule matches the address a connection really goes to, as one
address or a CIDR block, with an optional port:

```
NETWORK +10.1.0.0/16
NETWORK -1.1.1.1
```

When a name rule and an IP rule both match a connection, and they disagree,
the connection is denied. Under `NETWORK -` with only IP rules, no name
resolves except the harness's hosts, so only connections to literal
addresses work.

## Know what rules can't do

- Under `NETWORK +`, a `-` rule for a name is best effort. A client that
  connects to a literal address, with no name, meets only the IP rules.
- On TLS that the proxy doesn't decrypt, it sees the server's name, but not
  the requests. A server you allow can be asked for other names it serves,
  such as other sites behind the same CDN. URL rules turn decryption on.
- The harness's hosts stay allowed, and code in the agent can send data to
  them with a key it brought itself.
- A harness's hosted tools, such as web search, run on the vendor's
  servers, so a query can carry data out even under `NETWORK -`.
- `NETWORK` covers the agent's own connections. An agent it may call
  connects with its own rules, so keep `POLICY -` unless it needs to call
  one.
- `ping` gets no reply, because ICMP isn't carried.

## Next steps

- The [Manuals](../manuals/_index.md) cover the network in depth, and the
  [Security](../security/_index.md) section covers the network policy as a
  grant.
- The [Agentfile reference](../reference/agentfile/_index.md) has the
  `NETWORK` entry, and the [`ap` commands](../reference/cli/_index.md) have
  `ap inspect` and `ap logs`.
- SPEC.md's
  [`NETWORK`](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#network)
  section says how the proxy enforces each rule.
