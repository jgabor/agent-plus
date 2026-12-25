---
title: Network policy
description: The destinations an agent may reach, which NETWORK decides.
weight: 8
params:
  spec: [grants, build, run, ap-inspect, ap-logs, agent, secret, network,
    policy, harnesses]
---

Every connection that the agent makes goes through `ap`, which runs the
VM's only DNS resolver and an egress proxy on your host. `NETWORK` decides
which destinations they let the agent reach. The network policy is a
grant, and so is its default when an Agentfile has no `NETWORK` line.

## What asks for it

`NETWORK` lines, or their absence:

```
NETWORK -
NETWORK +github.com
NETWORK -gist.github.com
NETWORK +https://codeberg.org/forgejo/forgejo
```

A bare `NETWORK -` denies every destination that no rule allows, and a
bare `NETWORK +` allows every destination that no rule denies. Without a
bare rule, the default is `-`. A rule names a host and its subdomains, an
IP address or a CIDR block, or a URL prefix. The most specific rule that
matches decides, but when a host or URL rule and an IP rule both match a
connection and disagree, it is denied.

The [Agentfile reference](../reference/agentfile/_index.md) will have an
entry for `NETWORK`, with every kind of rule.

## What it lets through

Under the default `-`, the agent may reach only what a `+` rule allows,
and the hosts that its harness needs for its model and sign-in. Those
follow from `AGENT`, and stay allowed unless a `-` rule names one. So with
no `NETWORK` line at all, it reaches only its harness's hosts.

OpenCode's hosts follow from the provider that `MODEL` names too. With no
`MODEL`, or with a provider that `ap` doesn't know, it has none, so its model
needs a `+` rule. See
[Harness hosts](../reference/agentfile/network.md#harness-hosts).

Under a bare `NETWORK +`, the agent may reach anything, including your
local network, services on your host's network addresses, and cloud
metadata endpoints when your host runs in a cloud.

Under either default:

- A service on your host's loopback interface is reachable only as
  `host.ap.internal`, and only when a `+` rule names it.
- A host or URL rule, or a harness's host, never allows a connection to a
  cloud metadata address. Only an IP rule, or the default, can.
- A secret's real value goes only to its bound hosts, as
  [Secrets](secrets.md#a-hidden-secret) explains.

What `NETWORK` can't stop:

- **The harness's hosts.** Code in the agent can send data to them, with
  a key that it brought itself. With `AUTH key`, the proxy allows only
  requests that carry the key's placeholder on the key's hosts, but the
  harness's other hosts stay open.
- **Other names on a server you allow.** On a TLS connection that the
  proxy doesn't decrypt, it sees the server's name, but not the requests.
  So a server you allow can be asked for the other names it serves, such
  as other sites behind the same CDN, even names that the policy denies.
- **TLS after a text start.** On a host without URL rules, TLS that
  starts after the text that opens a connection, as PostgreSQL's does, is
  neither checked nor decrypted. A client can end that text on purpose,
  with a control character that its server ignores.
- **Deny rules under `+`.** Under a bare `NETWORK +`, a `-` rule for a name
  is best effort, because a client can connect to an IP address without a
  name, and then only IP rules apply.
- **Connections the agent doesn't make itself.** The agent can ask an
  agent it may call to connect for it, and a harness's hosted tools, such
  as web search, run on the vendor's servers. Either can carry data out,
  even under `NETWORK -`.

## What `ap build` shows

The list shows the default and each rule. For the harness's hosts, it
names the harness, and with OpenCode the provider, not the hosts.

A later build asks again for any change to the network but removing a `+`
rule or adding a `-` rule. Removing a `+` rule asks too when it makes the
proxy check less of what goes to a host that stays allowed: when it was the
host's last URL rule, or when it had a narrower `-` rule under it. Under
`NETWORK -`, a build also asks about a change of harness, and with OpenCode,
of `MODEL`'s provider. The build then names the hosts that the new one adds,
except ones that the rules you approved already allow on every connection.
When those rules allow all of them, it doesn't ask.

`ap build` also lists the hosts that plugins and MCP servers declare. For
each one the policy would deny, it suggests a rule for that exact host,
such as `NETWORK +mcp.context7.com`. It never adds a rule itself.

## Keeping it narrow

- Start from `NETWORK -`, as `ap init` writes, and allow what the agent
  needs.
- Allow the narrowest destination that works. A host rule covers the
  host's subdomains, and a URL rule covers only paths under its prefix,
  on that exact host.
- Use URL rules where a server's other names matter. They make the proxy
  decrypt that host's traffic, so it sees each request. The proxy never
  decrypts the harness's hosts for a rule, so a URL rule for one of them
  is a build error.
- When a run ends, `ap run` lists the hosts that the policy blocked, and
  the rule that would allow each one. `ap logs <run>` shows every network
  decision, and the rule that made it.
- Ask whether an agent may reach a destination before you run it:

  ```sh
  ap inspect myagent --network=https://gist.github.com/x
  ```

- Add a rule for one run with `ap run --network=<rule>`, rather than in
  the Agentfile.

## See also

- [`NETWORK` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#network),
  with every rule, how they match, and how `ap` enforces them.
- [Agents it may call](agent-calls.md), for how an agent it may call
  reaches what this one can't.
