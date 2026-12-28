//! Lists what an Agentfile asks of the host, by the table under SPEC.md's
//! Grants section, and prints and reads that list as text.
//!
//! The text form is what `ap inspect --grants` prints and what
//! `--approve=<file>` reads. It uses the Agentfile's line rules and argument
//! reader, one grant per line:
//!
//! ```text
//! AGENT opencode anthropic
//! PATH /home/me/notes
//! PATH /home/me/project/out rw
//! VARIABLE USER
//! SECRET GITHUB_TOKEN @api.github.com @github.com
//! SEAL NPM_TOKEN @registry.npmjs.org visible
//! AUTH key
//! CREDENTIALS https://github.com/me/private
//! NETWORK -
//! NETWORK +github.com
//! POLICY -
//! POLICY +reviewer
//! ```
//!
//! In each argument, `\\` is a backslash, and `\u{<hex>}` is the character
//! with that code. Printing uses `\u{<hex>}` for control characters,
//! bidirectional controls, and characters that you can't see but a space, so
//! a grant shows as it is.
//!
//! `AGENT` names the harness, whose hosts stay allowed under `NETWORK -`, and
//! whose key `AUTH key` reads. It is the Agentfile's own line, without the
//! version, and with the provider that `MODEL` names when that decides the
//! hosts and the key. The adapter knows both, so they aren't listed.
//!
//! `CREDENTIALS` names the repository of a source that needs your git
//! credentials. Only a fetch finds that, so [`Grants::read`] lists none, and
//! the caller adds each with [`Grants::credential`].

use std::fmt;
use std::str::FromStr;

use crate::network::{self, Line};
use crate::secrets::{self, is_variable_name};
use crate::{
    Auth, Destination, Error, Files, Harness, Instruction, Mcp, Network, NetworkRule, Policy,
    Reserved, Scheme, Secret, Secrets, Settings, ShareMode, Sign, Source, Sources, Text,
    read_argument, settings,
};

/// Where a host path from an Agentfile really is, as the caller resolved it
/// by SPEC.md's Paths section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    /// The canonical path.
    pub path: String,
    /// Whether the canonical path is outside the build context.
    pub outside: bool,
}

/// A host path that is outside the build context, or that the agent may
/// write to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathGrant {
    /// The canonical path.
    pub path: String,
    /// Whether a `SHARE` with `rw` lets the agent change it.
    pub write: bool,
}

/// What an Agentfile asks of the host. Each list is sorted and holds no
/// duplicates, so two lists with the same grants are equal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grants {
    /// The harness, under `NETWORK -`, where its hosts stay allowed, and with
    /// `AUTH key`, which reads its key. Otherwise no grant follows from it, so
    /// it is `None`.
    pub harness: Option<Harness>,
    /// The provider that decides the hosts and the key of `harness`, as
    /// [`Settings::provider`] gives it.
    pub provider: Option<String>,
    pub paths: Vec<PathGrant>,
    /// The host environment variables that `ENV` values read.
    pub variables: Vec<String>,
    pub secrets: Vec<Secret>,
    pub seals: Vec<Secret>,
    /// `AUTH key` or `AUTH token`. `AUTH login` isn't a grant.
    pub auth: Option<Auth>,
    /// The repositories of the sources that need your git credentials.
    pub credentials: Vec<String>,
    pub network: Network,
    pub policy: Policy,
}

impl Grants {
    /// Lists the grants of the instructions that [`crate::parse`] returned.
    /// `resolve` takes a host path as written and says where it really is.
    /// Its error becomes an error on the line that names the path.
    pub fn read(
        instructions: &[Instruction],
        mut resolve: impl FnMut(&str) -> Result<Location, String>,
    ) -> Result<Grants, Vec<Error>> {
        let sources = Sources::read(instructions)?;
        let files = Files::read(instructions)?;
        let secrets = Secrets::read(instructions)?;
        let network = Network::read(instructions)?;
        let policy = Policy::read(instructions)?;
        // Each host path, as written, its line, and whether it is written to.
        let mut written: Vec<(&str, usize, bool)> = Vec::new();
        for instruction in instructions {
            if let Some(Text::Path(path)) = &instruction.text {
                written.push((path, instruction.line, false));
            }
        }
        written.extend(
            sources
                .add
                .iter()
                .map(|add| (add.source.as_str(), add.line, false)),
        );
        for (source, line) in sources
            .repo
            .iter()
            .map(|repo| (&repo.source, repo.line))
            .chain(
                sources
                    .plugin
                    .iter()
                    .map(|plugin| (&plugin.source, plugin.line)),
            )
            .chain(
                sources
                    .skill
                    .iter()
                    .map(|skill| (&skill.source, skill.line)),
            )
            .chain(sources.mcp.iter().filter_map(|mcp| match mcp {
                Mcp::Declared { line, source } => Some((source, *line)),
                Mcp::Remote { .. } => None,
            }))
        {
            if let Source::Local(path) = source {
                written.push((path, line, false));
            }
        }
        written.extend(files.share.iter().map(|share| {
            let write = share.mode == ShareMode::ReadWrite;
            (share.source.as_str(), share.line, write)
        }));
        let mut errors = Vec::new();
        let mut paths = Vec::new();
        for (text, line, write) in written {
            match resolve(text) {
                Err(message) => errors.push(Error::new(line, message)),
                Ok(location) if location.outside || write => paths.push(PathGrant {
                    path: location.path,
                    write,
                }),
                Ok(_) => {}
            }
        }
        if !errors.is_empty() {
            errors.sort_by_key(|error| error.line);
            return Err(errors);
        }
        let variables = secrets
            .env
            .iter()
            .flat_map(|env| &env.value)
            .filter_map(|part| match part {
                secrets::Part::Variable { name, .. } => Some(name.clone()),
                secrets::Part::Literal(_) => None,
            })
            .collect();
        let auth = secrets.auth.filter(|auth| *auth != Auth::Login);
        let (harness, provider) = match (network.default, auth) {
            (Sign::Deny, _) | (_, Some(Auth::Key)) => {
                let settings = Settings::read(instructions)?;
                let provider = settings.provider().map(str::to_owned);
                (Some(settings.agent.harness), provider)
            }
            (Sign::Allow, _) => (None, None),
        };
        Ok(Grants {
            harness,
            provider,
            paths,
            variables,
            secrets: secrets.secrets,
            seals: secrets.seals,
            auth,
            credentials: Vec::new(),
            network,
            policy,
        }
        .sorted())
    }

    /// Adds the grant of your git credentials for the source whose
    /// repository is `repository`, and says whether it is new.
    pub fn credential(&mut self, repository: &str) -> bool {
        match self
            .credentials
            .binary_search_by(|it| it.as_str().cmp(repository))
        {
            Ok(_) => false,
            Err(at) => {
                self.credentials.insert(at, repository.to_string());
                true
            }
        }
    }

    /// Sorts each list, and merges what names one grant twice, keeping the
    /// widest access.
    fn sorted(mut self) -> Grants {
        self.paths.sort_by(|a, b| a.path.cmp(&b.path));
        self.paths.dedup_by(|later, kept| {
            let same = later.path == kept.path;
            kept.write |= same && later.write;
            same
        });
        self.variables.sort();
        self.variables.dedup();
        self.credentials.sort();
        self.credentials.dedup();
        for list in [&mut self.secrets, &mut self.seals] {
            list.sort_by(|a, b| a.name.cmp(&b.name));
            list.dedup_by(|later, kept| {
                let same = later.name == kept.name;
                if same {
                    kept.hosts.append(&mut later.hosts);
                    kept.visible |= later.visible;
                }
                same
            });
            for secret in list.iter_mut() {
                secret.hosts.sort();
                secret.hosts.dedup();
            }
        }
        self.network.rules.sort_by_cached_key(rule_text);
        self.network.rules.dedup();
        self.policy.rules.sort_by_cached_key(agent_text);
        self.policy.rules.dedup();
        self
    }
}

/// One way that an Agentfile's grants are wider than the grants you
/// approved, by the list under SPEC.md's Grants section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Widening {
    /// A harness whose hosts stay allowed under `NETWORK -`, with the
    /// provider that decides them, if one does, and the hosts that the
    /// approved grants didn't allow on every connection.
    Harness {
        harness: Harness,
        provider: Option<String>,
        hosts: Vec<String>,
    },
    /// A host path you haven't approved, including an approved path whose
    /// canonical location changed.
    Path(PathGrant),
    /// An approved path that the agent may now write to.
    Write(String),
    /// A new host environment variable.
    Variable(String),
    /// A new secret, from `SEAL` when `sealed` is true and `SECRET`
    /// otherwise.
    Secret { secret: Secret, sealed: bool },
    /// A new bound host of an approved secret.
    Host { secret: String, host: String },
    /// An approved secret that becomes `visible`.
    Visible(String),
    /// An approved secret that moves from `SECRET` to `SEAL`.
    Sealed(String),
    /// `AUTH key` or `AUTH token`, added or changed from the other one.
    Auth(Auth),
    /// The variable that `AUTH key` now reads and didn't before, where the
    /// provider that `MODEL` names decides it, or did.
    Key(String),
    /// An approved `AUTH key` that is gone, so the proxy no longer refuses
    /// another key on its hosts.
    Keyless,
    /// The repository of a source that newly needs your git credentials.
    Credentials(String),
    /// A new `NETWORK +` rule.
    Allow(NetworkRule),
    /// An approved `NETWORK -` rule that is gone.
    Unblock(NetworkRule),
    /// An approved `NETWORK +` rule that is gone, which made the proxy deny
    /// some of the traffic to a host that stays allowed.
    Uncheck(NetworkRule),
    /// The network default moves from `-` to `+`.
    Open,
    /// The `POLICY` default moves from `-` to `+`, so the agent may call
    /// every agent that no rule names.
    CallAny,
    /// An agent that the agent may now call.
    Call(String),
}

impl Grants {
    /// Lists how these grants are wider than `approved`, in the order the
    /// text form prints them. It is empty when they only narrow, or are the
    /// same. `adapter` says what the adapter keeps for a harness and a
    /// provider, as [`crate::parse_for`] gives them, which gives its hosts and
    /// its key.
    pub fn widening<'a>(
        &self,
        approved: &Grants,
        adapter: impl Fn(Harness, Option<&str>) -> Reserved<'a>,
    ) -> Vec<Widening> {
        let mut wider = Vec::new();
        let kept = |grants: &Grants| {
            (grants.harness).map(|harness| adapter(harness, grants.provider.as_deref()))
        };
        let (now_kept, old_kept) = (kept(self), kept(approved));
        // Under an approved `NETWORK +`, every harness host was allowed.
        if let (Some(harness), Some(kept)) = (self.harness, &now_kept)
            && self.network.default == Sign::Deny
            && approved.network.default == Sign::Deny
        {
            let old = old_kept.as_ref().map_or(&[][..], |old| old.hosts);
            // A host that the approved grants allow on every connection
            // stays allowed whatever the harness is. The proxy reads what
            // goes to a secret's bound host, and denies some of it.
            let bound = |host: &str| {
                (approved.secrets.iter().chain(&approved.seals))
                    .any(|secret| (secret.hosts.iter()).any(|it| network::normal(it) == host))
            };
            let allowed = |host: &str| approved.network.allows(host) && !bound(host);
            let hosts: Vec<String> = (kept.hosts.iter())
                .filter(|host| !old.contains(host) && !allowed(host))
                .map(|host| host.to_string())
                .collect();
            if !hosts.is_empty() {
                wider.push(Widening::Harness {
                    harness,
                    provider: self.provider.clone(),
                    hosts,
                });
            }
        }
        for path in &self.paths {
            match approved.paths.iter().find(|old| old.path == path.path) {
                None => wider.push(Widening::Path(path.clone())),
                Some(old) if path.write && !old.write => {
                    wider.push(Widening::Write(path.path.clone()));
                }
                Some(_) => {}
            }
        }
        wider.extend(
            self.variables
                .iter()
                .filter(|name| !approved.variables.contains(name))
                .map(|name| Widening::Variable(name.clone())),
        );
        for (sealed, list) in [(false, &self.secrets), (true, &self.seals)] {
            for secret in list {
                let old_secret = approved.secrets.iter().find(|old| old.name == secret.name);
                let old_seal = approved.seals.iter().find(|old| old.name == secret.name);
                let Some(old) = old_secret.or(old_seal) else {
                    wider.push(Widening::Secret {
                        secret: secret.clone(),
                        sealed,
                    });
                    continue;
                };
                if sealed && old_secret.is_some() {
                    wider.push(Widening::Sealed(secret.name.clone()));
                }
                if secret.visible && !old.visible {
                    wider.push(Widening::Visible(secret.name.clone()));
                }
                wider.extend(
                    secret
                        .hosts
                        .iter()
                        .filter(|host| {
                            let host = network::normal(host);
                            !(old.hosts.iter()).any(|old| network::normal(old) == host)
                        })
                        .map(|host| Widening::Host {
                            secret: secret.name.clone(),
                            host: host.clone(),
                        }),
                );
            }
        }
        if let Some(auth) = self.auth {
            // Under OpenCode, before or now, `MODEL` decides which key
            // `AUTH key` reads, so the method alone doesn't say.
            let decided = [self, approved]
                .iter()
                .any(|grants| grants.harness == Some(Harness::OpenCode));
            let key = |grants: &Grants, kept: &Option<Reserved<'a>>| {
                let kept = kept.as_ref().filter(|_| grants.auth == Some(Auth::Key));
                kept.filter(|_| decided).map(|kept| kept.key)
            };
            match key(self, &now_kept) {
                Some(now) if key(approved, &old_kept) != Some(now) => {
                    wider.push(Widening::Key(now.to_owned()));
                }
                _ if approved.auth != Some(auth) => wider.push(Widening::Auth(auth)),
                _ => {}
            }
        } else if approved.auth == Some(Auth::Key) {
            wider.push(Widening::Keyless);
        }
        wider.extend(
            (self.credentials.iter())
                .filter(|repository| !approved.credentials.contains(repository))
                .map(|repository| Widening::Credentials(repository.clone())),
        );
        if self.network.default == Sign::Allow && approved.network.default == Sign::Deny {
            wider.push(Widening::Open);
        }
        let (now, old) = (&self.network.rules, &approved.network.rules);
        wider.extend(
            now.iter()
                .filter(|rule| rule.sign == Sign::Allow && !old.contains(rule))
                .map(|rule| Widening::Allow(rule.clone())),
        );
        wider.extend(
            old.iter()
                .filter(|rule| rule.sign == Sign::Deny && !now.contains(rule))
                .map(|rule| Widening::Unblock(rule.clone())),
        );
        let own = now_kept.as_ref().map_or(&[][..], |kept| kept.hosts);
        wider.extend(
            old.iter()
                .filter(|rule| rule.sign == Sign::Allow && !now.contains(rule))
                .filter(|rule| self.network.unchecks(&approved.network, rule, own))
                .map(|rule| Widening::Uncheck(rule.clone())),
        );
        // Agents that no rule names follow the default, so only the default
        // and the named agents can change.
        if self.policy.default == Sign::Allow && approved.policy.default == Sign::Deny {
            wider.push(Widening::CallAny);
        }
        let mut names: Vec<&String> = (self.policy.rules.iter())
            .chain(&approved.policy.rules)
            .map(|(_, name)| name)
            .collect();
        names.sort();
        names.dedup();
        wider.extend(
            names
                .into_iter()
                .filter(|name| self.policy.allows(name) && !approved.policy.allows(name))
                .map(|name| Widening::Call(name.clone())),
        );
        wider
    }
}

/// One line that shows what widened, with its paths, names, and hosts
/// printed as the text form prints them, so each shows as it is.
impl fmt::Display for Widening {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Widening::Harness {
                harness,
                provider,
                hosts,
            } => {
                let hosts: Vec<String> = hosts.iter().map(|host| printed(host)).collect();
                let list = match hosts.as_slice() {
                    [one] => one.clone(),
                    [first, second] => format!("{first} and {second}"),
                    [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
                    [] => String::new(),
                };
                write!(f, "AGENT {}", harness.name())?;
                if let Some(provider) = provider {
                    write!(f, " {}", printed(provider))?;
                }
                write!(f, ", which may reach {list}")
            }
            Widening::Path(path) if path.write => write!(f, "PATH {} rw", printed(&path.path)),
            Widening::Path(path) => write!(f, "PATH {}", printed(&path.path)),
            Widening::Write(path) => write!(f, "PATH {} rw, which was read-only", printed(path)),
            Widening::Variable(name) => write!(f, "VARIABLE {}", printed(name)),
            Widening::Secret { secret, sealed } => {
                write!(
                    f,
                    "{} {}",
                    if *sealed { "SEAL" } else { "SECRET" },
                    printed(&secret.name)
                )?;
                for host in &secret.hosts {
                    write!(f, " {}", printed(&format!("@{host}")))?;
                }
                if secret.visible {
                    write!(f, " visible")?;
                }
                Ok(())
            }
            Widening::Host { secret, host } => write!(
                f,
                "{} may go to {}",
                printed(secret),
                printed(&format!("@{host}"))
            ),
            Widening::Visible(name) => write!(f, "{} becomes visible", printed(name)),
            Widening::Sealed(name) => write!(f, "{} moves from SECRET to SEAL", printed(name)),
            Widening::Auth(auth) => write!(f, "AUTH {}", auth.name()),
            Widening::Key(variable) => write!(
                f,
                "AUTH {}, which reads {}",
                Auth::Key.name(),
                printed(variable)
            ),
            Widening::Keyless => write!(
                f,
                "AUTH {} is gone, so the agent may use a key of its own",
                Auth::Key.name()
            ),
            Widening::Credentials(repository) => write!(f, "CREDENTIALS {}", printed(repository)),
            Widening::Allow(rule) => write!(f, "NETWORK {}", printed(&rule_text(rule))),
            Widening::Unblock(rule) => {
                write!(f, "NETWORK {} is gone", printed(&rule_text(rule)))
            }
            Widening::Uncheck(rule) => {
                let (host, under) = match &rule.destination {
                    Destination::Host { name, .. } => (name, " or its subdomains"),
                    Destination::Url { host, .. } => (host, ""),
                    // An IP rule makes the proxy check nothing.
                    Destination::Address { .. } => return Ok(()),
                };
                write!(
                    f,
                    "NETWORK {} is gone, so the proxy checks less of what goes to {}{under}",
                    printed(&rule_text(rule)),
                    printed(host)
                )
            }
            Widening::Open => write!(f, "NETWORK + replaces NETWORK -"),
            Widening::CallAny => write!(f, "POLICY + replaces POLICY -"),
            Widening::Call(name) => write!(f, "may call {}", printed(name)),
        }
    }
}

impl fmt::Display for Grants {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut line = |name: &str, arguments: &[&str]| {
            write!(f, "{name}")?;
            for argument in arguments {
                write!(f, " {}", printed(argument))?;
            }
            writeln!(f)
        };
        if let Some(harness) = self.harness {
            let mut arguments = vec![harness.name()];
            arguments.extend(self.provider.as_deref());
            line("AGENT", &arguments)?;
        }
        for path in &self.paths {
            match path.write {
                true => line("PATH", &[&path.path, "rw"])?,
                false => line("PATH", &[&path.path])?,
            }
        }
        for name in &self.variables {
            line("VARIABLE", &[name])?;
        }
        for (name, list) in [("SECRET", &self.secrets), ("SEAL", &self.seals)] {
            for secret in list {
                let hosts: Vec<String> =
                    secret.hosts.iter().map(|host| format!("@{host}")).collect();
                let mut arguments = vec![secret.name.as_str()];
                arguments.extend(hosts.iter().map(String::as_str));
                if secret.visible {
                    arguments.push("visible");
                }
                line(name, &arguments)?;
            }
        }
        match self.auth {
            Some(auth @ (Auth::Key | Auth::Token)) => line("AUTH", &[auth.name()])?,
            Some(Auth::Login) | None => {}
        }
        for repository in &self.credentials {
            line("CREDENTIALS", &[repository])?;
        }
        line("NETWORK", &[sign(self.network.default)])?;
        for rule in &self.network.rules {
            line("NETWORK", &[&rule_text(rule)])?;
        }
        line("POLICY", &[sign(self.policy.default)])?;
        for rule in &self.policy.rules {
            line("POLICY", &[&agent_text(rule)])?;
        }
        Ok(())
    }
}

impl FromStr for Grants {
    type Err = Vec<Error>;

    /// Reads the text form. It returns every error it finds, in line order.
    fn from_str(text: &str) -> Result<Grants, Vec<Error>> {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let mut errors = Vec::new();
        let mut grants = Grants {
            harness: None,
            provider: None,
            paths: Vec::new(),
            variables: Vec::new(),
            secrets: Vec::new(),
            seals: Vec::new(),
            auth: None,
            credentials: Vec::new(),
            network: Network {
                default: Sign::Allow,
                rules: Vec::new(),
            },
            policy: Policy {
                default: Sign::Allow,
                rules: Vec::new(),
            },
        };
        let mut network_default = None;
        let mut policy_default = None;
        let mut last = 1;
        for (index, content) in text.split('\n').enumerate() {
            let line = index + 1;
            last = line;
            let content = content.trim();
            if content.is_empty() || content.starts_with('#') {
                continue;
            }
            let (word, rest) = content
                .split_once(char::is_whitespace)
                .unwrap_or((content, ""));
            let name = word.to_ascii_uppercase();
            let read = arguments(rest).and_then(|arguments| {
                let instruction = Instruction {
                    line,
                    name,
                    arguments,
                    text: None,
                };
                grants.read_line(&instruction, &mut network_default, &mut policy_default)
            });
            if let Err(message) = read {
                errors.push(Error::new(line, message));
            }
        }
        for (name, default) in [("NETWORK", network_default), ("POLICY", policy_default)] {
            if default.is_none() {
                errors.push(Error::new(
                    last,
                    format!("the grants need a bare `{name} +` or `{name} -`"),
                ));
            }
        }
        if !errors.is_empty() {
            errors.sort_by_key(|error| error.line);
            return Err(errors);
        }
        grants.network.default = network_default.unwrap_or(Sign::Allow);
        grants.policy.default = policy_default.unwrap_or(Sign::Allow);
        Ok(grants.sorted())
    }
}

impl Grants {
    /// Adds the grant on one line of the text form.
    fn read_line(
        &mut self,
        instruction: &Instruction,
        network_default: &mut Option<Sign>,
        policy_default: &mut Option<Sign>,
    ) -> Result<(), String> {
        let arguments = instruction.arguments.as_slice();
        match instruction.name.as_str() {
            "AGENT" => {
                if self.harness.is_some() {
                    return Err("the grants already have an `AGENT` line".to_string());
                }
                let Some((agent, provider)) = arguments.split_first() else {
                    return Err("`AGENT` needs a harness".to_string());
                };
                let harness = settings::agent(agent)?.harness;
                self.provider = match provider {
                    [] => None,
                    [provider] if harness == Harness::OpenCode && !provider.is_empty() => {
                        Some(provider.clone())
                    }
                    _ => {
                        return Err(format!(
                            "`AGENT` takes one harness, and for `{}`, the provider that `MODEL` names",
                            Harness::OpenCode.name()
                        ));
                    }
                };
                self.harness = Some(harness);
            }
            "PATH" => {
                let (path, write) = match arguments {
                    [path] => (path, false),
                    [path, mode] if mode == "rw" => (path, true),
                    _ => return Err("`PATH` takes a path and an optional `rw`".to_string()),
                };
                if !path.starts_with('/') {
                    return Err(format!("`PATH` takes a canonical path, but found `{path}`"));
                }
                self.paths.push(PathGrant {
                    path: path.clone(),
                    write,
                });
            }
            "VARIABLE" => match arguments {
                [name] if is_variable_name(name) => {
                    self.variables.push(name.clone());
                }
                _ => return Err("`VARIABLE` takes one variable name".to_string()),
            },
            "SECRET" => self.secrets.push(secrets::secret("SECRET", arguments)?),
            "SEAL" => self.seals.push(secrets::secret("SEAL", arguments)?),
            "AUTH" => {
                if self.auth.is_some() {
                    return Err("the grants already have an `AUTH` line".to_string());
                }
                match secrets::auth(arguments)? {
                    Auth::Login => {
                        return Err(format!("`AUTH {}` isn't a grant", Auth::Login.name()));
                    }
                    auth => self.auth = Some(auth),
                }
            }
            "CREDENTIALS" => match arguments {
                [repository] if !repository.is_empty() => {
                    self.credentials.push(repository.clone());
                }
                _ => return Err("`CREDENTIALS` takes one repository".to_string()),
            },
            "NETWORK" => match network::line(instruction, network::rule)? {
                Line::Bare(sign) => set_default("NETWORK", network_default, sign)?,
                Line::Rule(rule) => self.network.rules.push(rule),
            },
            "POLICY" => match network::line(instruction, network::agent_rule)? {
                Line::Bare(sign) => set_default("POLICY", policy_default, sign)?,
                Line::Rule(rule) => self.policy.rules.push(rule),
            },
            other => return Err(format!("unknown grant `{other}`")),
        }
        Ok(())
    }
}

fn set_default(name: &str, default: &mut Option<Sign>, sign: Sign) -> Result<(), String> {
    if default.is_some() {
        return Err(format!("the grants already have a bare `{name}` rule"));
    }
    *default = Some(sign);
    Ok(())
}

/// Reads the arguments on a line, and decodes the escapes in each.
pub fn arguments(text: &str) -> Result<Vec<String>, String> {
    let mut arguments = Vec::new();
    let mut rest = text.trim_start();
    while !rest.is_empty() {
        let (value, after) = read_argument(rest)?;
        arguments.push(unescape(&value)?);
        rest = after.trim_start();
    }
    Ok(arguments)
}

fn sign(sign: Sign) -> &'static str {
    match sign {
        Sign::Allow => "+",
        Sign::Deny => "-",
    }
}

/// A `NETWORK` rule as the Agentfile writes it, such as `+github.com:22`.
fn rule_text(rule: &NetworkRule) -> String {
    let port = |port: &Option<u16>| port.map(|port| format!(":{port}")).unwrap_or_default();
    let destination = match &rule.destination {
        Destination::Host { name, port: p } => format!("{name}{}", port(p)),
        Destination::Address {
            network,
            prefix,
            port: p,
        } => {
            let (address, full) = match network {
                std::net::IpAddr::V4(v4) => (v4.to_string(), 32),
                std::net::IpAddr::V6(v6) => (format!("[{v6}]"), 128),
            };
            let prefix = if *prefix == full {
                String::new()
            } else {
                format!("/{prefix}")
            };
            format!("{address}{prefix}{}", port(p))
        }
        Destination::Url {
            scheme,
            host,
            port: p,
            path,
        } => {
            let scheme = match scheme {
                Scheme::Http => "http",
                Scheme::Https => "https",
            };
            format!("{scheme}://{host}{}{path}", port(p))
        }
    };
    format!("{}{destination}", sign(rule.sign))
}

/// A `POLICY` rule as the Agentfile writes it, such as `+reviewer`.
fn agent_text((rule, name): &(Sign, String)) -> String {
    format!("{}{name}", sign(*rule))
}

/// Whether prose shows `c` as an escape: control characters, bidirectional
/// controls, and whitespace other than a space.
fn disruptive(c: char) -> bool {
    c.is_control() || (c.is_whitespace() && c != ' ') || changes_direction(c)
}

/// Whether a name shows `c` as an escape: what prose does, and each character
/// that a terminal shows as nothing or as a blank, which are the blank braille
/// pattern, and Unicode's format characters and `Default_Ignorable_Code_Point`s.
fn hidden(c: char) -> bool {
    disruptive(c)
        || ignorable(c)
        || matches!(
            c,
            '\u{0600}'..='\u{0605}'
                | '\u{06dd}'
                | '\u{070f}'
                | '\u{0890}'..='\u{0891}'
                | '\u{08e2}'
                | '\u{2800}'
                | '\u{fff9}'..='\u{fffb}'
                | '\u{110bd}'
                | '\u{110cd}'
                | '\u{13430}'..='\u{1343f}'
        )
}

/// Whether `c` is one of Unicode's `Default_Ignorable_Code_Point`s, which show
/// as nothing where a font has no glyph for them.
pub fn ignorable(c: char) -> bool {
    matches!(
        c,
        '\u{00ad}'
            | '\u{034f}'
            | '\u{061c}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff0}'..='\u{fff8}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

/// Whether `c` changes the direction text is shown in: the Arabic letter
/// mark, the left-to-right and right-to-left marks, and the bidirectional
/// embeddings, overrides, and isolates.
pub fn changes_direction(c: char) -> bool {
    matches!(
        c,
        '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// `text`, which names something, with each control character, bidirectional
/// control, and character that you can't see but a space as `\u{<hex>}`, as
/// [`printed`] shows them, so that nothing a remote or an agent named can
/// drive your terminal, change how the text around it shows, or look like
/// another name, when it is printed.
pub fn printable(text: &str) -> String {
    escape(text, hidden)
}

/// `text`, which is prose, as [`printable`] shows it, but with the characters
/// that only show as nothing or as a blank left as they are, because emoji
/// and some scripts need them.
pub fn printable_prose(text: &str) -> String {
    escape(text, disruptive)
}

/// `text` with each character that `escapes` picks as `\u{<hex>}`.
fn escape(text: &str, escapes: fn(char) -> bool) -> String {
    let mut escaped = String::new();
    for c in text.chars() {
        match escapes(c) {
            true => escaped.push_str(&format!("\\u{{{:x}}}", u32::from(c))),
            false => escaped.push(c),
        }
    }
    escaped
}

/// One argument as printed: escaped, and quoted when the argument reader
/// needs it.
pub fn printed(value: &str) -> String {
    let escaped = printable(&value.replace('\\', "\\\\"));
    if !escaped.is_empty() && !escaped.contains([' ', '"']) {
        return escaped;
    }
    let inner = escaped.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{inner}\"")
}

/// Decodes `\\` and `\u{<hex>}` in one argument.
fn unescape(value: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = value;
    while let Some(at) = rest.find('\\') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        if let Some(after) = after.strip_prefix('\\') {
            out.push('\\');
            rest = after;
            continue;
        }
        let code = after
            .strip_prefix("u{")
            .and_then(|inner| inner.split_once('}'))
            .filter(|(hex, _)| {
                (1..=6).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit())
            })
            .and_then(|(hex, after)| {
                let c = u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)?;
                Some((c, after))
            });
        let Some((c, after)) = code else {
            return Err(format!(
                "a backslash starts `\\\\` or `\\u{{<hex>}}`, but found `{value}`"
            ));
        };
        out.push(c);
        rest = after;
    }
    out.push_str(rest);
    Ok(out)
}
