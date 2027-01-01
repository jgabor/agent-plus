---
title: NETWORK
description: Allow or deny the network destinations the agent can reach.
weight: 26
params:
  spec: [grants, build, run, ap-init, ap-inspect, network, harnesses]
---

```
NETWORK + | -
NETWORK +<rule> | -<rule>
```

`NETWORK` decides which destinations the agent can reach. `+` allows, and
`-` denies.

| Phase | Repeatable |
|---|---|
| run | yes |

## Example

```
AGENT claude
NETWORK -
NETWORK +github.com
NETWORK -gist.github.com
NETWORK +https://codeberg.org/forgejo/forgejo
```

| Request | Result | Deciding rule |
|---|---|---|
| `https://github.com/torvalds/linux` | allow | `+github.com` |
| `https://gist.github.com/x` | deny | `-gist.github.com` |
| `https://codeberg.org/forgejo/forgejo/issues` | allow | the URL rule |
| `https://codeberg.org/other/repo` | deny | the default, `-` |
| `https://api.anthropic.com/v1/messages` | allow | a harness host |
| `https://api.openai.com/v1/responses` | deny | the default, `-`, because it is no harness host for `claude` |

## The default

A bare `NETWORK +` allows every destination that no rule denies. A bare
`NETWORK -` denies every destination that no rule allows.

- `true`, `yes`, and `1` mean `+`, and `false`, `no`, and `0` mean `-`.
- `ap init` writes `NETWORK -` into the Agentfiles it creates.

A bare `NETWORK +` really does allow everything: your local network,
services on your host's network addresses, and a cloud's metadata
service when your host runs in a cloud. Without it, a `+` rule allows only
what it names.

## Rules

| Kind | Example | Matches |
|---|---|---|
| Host | `+kagi.com`, `+github.com:22` | `kagi.com` and its subdomains, on any port, or on the port given |
| IP or CIDR | `-1.1.1.1`, `+10.1.0.0/16`, `-[2606:4700::]/32:443` | Connections to those addresses, on any port, or on the port given |
| URL prefix | `+https://github.com/jgabor/agent-plus` | That scheme and that exact host, and paths under that prefix |

Rules match at boundaries:

- `kagi.com` matches `api.kagi.com`, and never `kagi.com.evil.net` or
  `notkagi.com`.
- `https://github.com/jgabor/agent-plus` matches
  `https://github.com/jgabor/agent-plus/issues`, and never
  `https://github.com/jgabor/agent-plus-evil`.
- A URL rule matches its exact host, not its subdomains, and only its own
  paths. The rule above doesn't allow
  `git clone https://github.com/jgabor/agent-plus.git`, because
  `agent-plus.git` is another path segment. A download that redirects to
  another host, as GitHub's release assets do, needs a rule for that host
  too.
- A port limits a host or IP rule to that port. An IPv6 address goes in
  brackets.
- Names match in any case, with or without a final dot. An IPv4-mapped
  IPv6 address, such as `::ffff:1.1.1.1`, meets the rules for its IPv4
  address as well as its own.

Under a host with URL rules, `ap` normalizes each request's path before
it matches it, and denies requests that a server could read another way:
a path with an encoded slash (`%2F`), a dot segment, or an empty segment
before its end, one that doesn't start with `/`, one with a `%` that two
hex digits don't follow, one with a backslash or a `;`, even escaped, and
a request target with a `#`.

## How a connection is decided

The most specific rule that matches wins, so the order of the lines
never matters. For each connection:

1. **Name.** Among the URL and host rules that match the connection's
   name, take the most specific. A URL rule beats a host rule, a longer
   path beats a shorter one, and a host with more labels beats one with
   fewer. A rule with a port beats the same rule without one.
2. **Address.** Among the IP rules that match the destination address,
   take the one with the longest prefix. A rule with a port beats the
   same rule without one.
3. If both decide and disagree, deny. If only one decides, it wins. If
   neither does, the default decides.
4. Two rules as specific as each other, with opposite signs, resolve to
   deny.

`ap inspect <agent> --network=<destination>` says whether an agent may
reach a destination, and which rule decides, without a run (see the
[`ap` commands](../cli/_index.md)).

## Harness hosts

The hosts the harness needs for its model and sign-in stay allowed under
`NETWORK -`, so an agent never loses its own model. An explicit `-` rule
for such a host still wins. The hosts follow from `AGENT`, so the grants
you approve name the harness, not its hosts.

With OpenCode, the hosts follow from the provider that `MODEL` names too, so
the grants name the harness and the provider:

- The hosts are the bound host and the sign-in hosts of that provider, from
  [`AUTH`'s table](auth.md#opencodes-providers).
- With no `MODEL`, or with a provider that isn't in the table, OpenCode has no
  harness host. So under `NETWORK -`, it can lose its own model, unless a rule
  allows the model's host.
- OpenCode's other calls, such as to `models.opencode.ai` for its catalog of
  models, get no harness host. A turn works without them.

These hosts are a way out for data: code in the agent can send data to
them with a key it brought itself. With `AUTH key`, the proxy allows on
the key's hosts only requests that carry the key's placeholder. The
harness's other hosts stay a way out.

## Your host

Services on your host's loopback interface are reachable only as
`host.ap.internal`, and only when a `+` rule names it:

```
NETWORK +host.ap.internal:8080
```

Any other connection to a loopback or unspecified address is refused, and
an IP rule can't allow one.

## Cloud metadata

A host or URL rule, or a harness host, never allows a connection to a
cloud metadata address, IPv4-mapped forms included. IP rules decide such
a connection, or else the default, and a `-` host or URL rule still
denies it. So under `NETWORK -`, a name you allow reaches your cloud's
metadata service only when an IP rule allows its address.

The metadata addresses are the link-local blocks, `169.254.0.0/16` and
`fe80::/10`, and `100.100.100.200`, `168.63.129.16`, `fd00:ec2::254`,
`fd00:ec2::23`, `fd20:ce::254`, `fd00:c1::a9fe:a9fe`,
`fd00:a9fe:a9fe::1`, and `fd00:42::42`.

## On the command line

`ap run --network=<rule>` adds a rule for one run. A bare rule there
replaces the Agentfile's default, and a rule there wins a tie with the
Agentfile's. The checks that `ap build` runs on `NETWORK` and `SECRET`
run again on the merged rules.

## Blocked hosts

`ap` never asks for a host during a run, and never adds a rule itself.

- `ap build` lists the hosts that plugins and MCP servers declare, and for
  each one the policy would deny, it suggests a rule for that exact host,
  such as `NETWORK +mcp.context7.com`.
- When a run ends, `ap` prints the hosts that `NETWORK` blocked, and the
  rule that would allow each one, on standard error.

## How ap enforces it

The guest's only resolver is in `ap`, and `ap`'s proxy checks each
connection against the rules.

- The resolver answers a name only when a rule, or the default, could
  allow a connection to it, and gives each name an address of its own, so
  `ap` knows which name every connection is for. That is how host rules
  apply to traffic without a server name, such as SSH.
- When a host or URL rule decides a connection, the name must agree with
  what the protocol shows without decrypting: the TLS server name, or the
  `Host` header of plain HTTP.
- The proxy decrypts TLS only where it must: on hosts with URL rules, on
  connections a `+` rule allows under which a narrower `-` rule applies,
  and on a hidden secret's bound hosts and `AUTH key`'s hosts, to put in
  the value. It never decrypts a harness host for a rule.
- `ap` looks each name up as your host is set up at that moment. On Linux,
  it reads `/etc/hosts` and asks the servers in `/etc/resolv.conf`, so a
  name that your host gets another way, such as a `.local` name through
  mDNS, has no address in a run. On a Mac, a name gets the addresses that
  other programs there get. A `.local` name works too, if macOS lets `ap`
  use the local network. When you start `ap` from an app other than
  Terminal, that app may need the permission, under **Local Network** in
  **Privacy & Security** in System Settings. `ap logs` says when a name got
  none.
- UDP follows the same rules, but a host that the proxy decrypts gets no UDP
  on any port. ICMP isn't carried, so `ping` gets no reply.

For enforcement in depth, see the [Manuals](../../manuals/_index.md).

## Limits

- Under `NETWORK +`, a `-` rule for a name is best effort, because a
  client that connects to an IP address without a name meets only the IP
  rules.
- On TLS that the proxy doesn't decrypt, it sees the server name but not
  the requests. A server you allow can then be asked for other names it
  serves, such as other names on its certificate, or other sites behind
  the same CDN. URL rules turn on decryption, so use them where that
  matters.
- `NETWORK` covers only the agent's own connections. The agent can ask an
  agent it may call to connect for it (see [`POLICY`](policy.md)), and a
  harness's hosted tools, such as web search, run on the vendor's servers,
  so a query can carry data out even under `NETWORK -`.

## Defaults

Without a bare rule, the default is `-`: every destination that no rule
allows is denied. So an agent whose Agentfile has no `NETWORK` line reaches
only its harness's hosts, if it has any.

## Errors

- two bare rules that disagree
- a URL rule whose path has an encoded slash (`%2F`), a `.` or `..`
  segment, even one written with `%2e`, an empty segment before its end, a
  `%` that two hex digits don't follow, a backslash or a `;`, even escaped,
  or a `#`
- a rule set that would decrypt a harness host's traffic, such as a URL
  rule for a harness host, or `-console.anthropic.com` under
  `+anthropic.com`, because those connections can carry your sign-in
- rules from `ap run --network` that fail the build's checks once merged,
  which fail the run

A `SECRET` whose bound host `NETWORK` denies is an error too (see
[`SECRET`](secret.md#errors)).

## Grant

The network policy is a [grant](../../get-started/concepts.md#grants), and
so is its default. A build asks again for any change but removing a `+` rule
or adding a `-` rule. Removing a `+` rule asks too when it makes the proxy
check less of what goes to a host that stays allowed: when it was the host's
last URL rule, or when it had a narrower `-` rule under it. Under
`NETWORK -`, a build also asks about a new harness that adds hosts. The
build names those hosts, and leaves out a host that your approved rules
already allow on every connection, so with `+api.openai.com` approved, a
change to `AGENT codex` names only `auth.openai.com` and `chatgpt.com`. When
your approved rules allow every host the new harness adds, the build doesn't
ask. With OpenCode, a `MODEL` of another provider asks again in the same
way.
