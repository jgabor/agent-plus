//! `ap inspect [--grants | --network=<destination>] <agent>`, from SPEC.md's
//! `ap inspect` section. It shows the agent's layers, in order, each with
//! its digest and the instruction that made it, and the grants you approved
//! for its Agentfile. `--grants` prints only the grants, in the text form
//! that `--approve=<file>` reads. `--network` says whether the agent may
//! reach a destination, and which rule decides, as [`ap::network::answer`]
//! decides it.
//!
//! The harness's own hosts aren't shown yet, because nothing resolves a
//! harness.

use std::ffi::OsString;
use std::path::Path;

use agentfile::{Secrets, Settings};
use ap::network::{Asked, Hidden, Injection, NoUdp};
use ap::output;

/// The arguments of `ap inspect`.
pub struct Args {
    grants: bool,
    /// The destination that `--network` asks about.
    network: Option<String>,
    name: String,
}

/// Reads `ap inspect`'s arguments: one agent's name, and `--grants` or
/// `--network=<destination>` at most once, in either order. Anything else
/// is bad usage.
pub fn parse(args: &[OsString]) -> Option<Args> {
    let mut grants = false;
    let mut network = None;
    let mut name = None;
    for arg in args {
        let flagged = arg.to_str().and_then(|arg| arg.strip_prefix("--network="));
        if arg == "--grants" && !grants && network.is_none() {
            grants = true;
        } else if let Some(destination) = flagged
            && !grants
            && network.is_none()
        {
            network = Some(destination.to_owned());
        } else if arg.as_encoded_bytes().starts_with(b"-") || name.is_some() {
            return None;
        } else {
            name = Some(arg.to_str()?.to_string());
        }
    }
    Some(Args {
        grants,
        network,
        name: name?,
    })
}

/// Prints what the agent is made of, or answers `--network`, and returns
/// the exit status.
pub fn run(args: &Args) -> u8 {
    if let Some(destination) = &args.network {
        return ask(&args.name, destination);
    }
    let printed =
        inspect(args).and_then(|text| output::write(text).map_err(|error| format!("ap: {error}")));
    match printed {
        Ok(()) => 0,
        Err(message) => {
            output::eprintln(message);
            1
        }
    }
}

/// Says whether the agent `name` may reach `destination`, and returns 0 if
/// it may, 1 if it may not, 2 if `destination` can't be read, and 125 if
/// `ap` can't answer.
fn ask(name: &str, destination: &str) -> u8 {
    let asked = match Asked::read(destination) {
        Ok(asked) => asked,
        Err(message) => {
            output::eprintln(format_args!("ap: {message}"));
            return 2;
        }
    };
    let answer = approved(name).and_then(|(agent, _)| {
        // A run with no `--network` flag decides by these rules too.
        let instructions = ap::store::declared(&agent).map_err(|error| format!("ap: {error}"))?;
        let unread = || format!("ap: agent {name}'s rules can't be read");
        let settings = Settings::read(&instructions).map_err(|_| unread())?;
        let reserved = ap::adapter::reserved(settings.agent.harness, settings.provider());
        let args = ap::network::arguments(reserved.hosts, &instructions);
        let secrets = Secrets::read(&instructions).map_err(|_| unread())?;
        let injection = bound(&secrets, &settings);
        ap::network::answer(&args, &injection, &asked).ok_or_else(unread)
    });
    let answer = match answer {
        Ok(answer) => answer,
        Err(message) => {
            output::eprintln(message);
            return 125;
        }
    };
    let sign = if answer.allows { '+' } else { '-' };
    // The destination was read, so it holds only visible ASCII.
    let rule = output::chosen(&answer.rule);
    if let Err(error) = output::write(format!("{sign} {destination}  {rule}\n")) {
        output::eprintln(format_args!("ap: {error}"));
        return 125;
    }
    if let (true, Asked::Name { name, .. }) = (answer.allows, &asked) {
        let last = match answer.no_udp {
            None => "or by the name check",
            Some(NoUdp::UrlRules) => {
                "by the name check, by a `-` URL rule or the request path, or by the host's URL rules, for traffic that isn't HTTP"
            }
            Some(NoUdp::Decryption) => {
                "by the name check, or by the host's decryption, for UDP such as QUIC"
            }
        };
        output::eprintln(format_args!(
            "ap: a run can still deny a connection to {name}: when your host's resolver gives the name no address, by an IP rule, your host's loopback, cloud metadata, or a local address, for the address it resolves to, {last}"
        ));
    }
    if answer.allows { 0 } else { 1 }
}

/// The hosts that a run puts the hidden secrets of `secrets` in requests to,
/// with no secret's value, which only a run reads.
fn bound(secrets: &Secrets, settings: &Settings) -> Injection {
    let hidden = |hosts, required| Hidden {
        hosts,
        required,
        ..Hidden::default()
    };
    let key = (secrets.auth)
        .and_then(|auth| ap::adapter::sign_in(settings.agent.harness, settings.provider(), auth))
        // A token has none, and the guest gets its value.
        .filter(|sign_in| !sign_in.hosts.is_empty())
        .map(|sign_in| {
            hidden(
                sign_in.hosts.iter().map(|host| host.to_string()).collect(),
                true,
            )
        });
    Injection {
        secrets: (secrets.secrets.iter())
            .filter(|secret| !secret.visible)
            .map(|secret| hidden(secret.hosts.clone(), false))
            .chain(key)
            .collect(),
        ..Injection::default()
    }
}

/// The agent named `name`, and the grants approved for its Agentfile.
fn approved(name: &str) -> Result<(::store::Agent, agentfile::Grants), String> {
    let home = std::env::var_os("HOME");
    let root = ap::store::default_root(
        std::env::var_os("XDG_DATA_HOME").as_deref(),
        home.as_deref(),
    )
    .ok_or("ap: HOME isn't an absolute path, so there's no place for the store")?;
    // An error of the store can name the Agentfile by its path.
    let store = |error: std::io::Error| format!("ap: {}", agentfile::printable(&error.to_string()));
    let unknown = || {
        let shown = agentfile::print_argument(name);
        format!("ap: no agent named {shown}")
    };
    if !::store::valid_name(name) {
        return Err(unknown());
    }
    let agent = ::store::Agents::new(&root)
        .get(name)
        .map_err(store)?
        .ok_or_else(unknown)?;
    // The approval is kept with the Agentfile's canonical path, as the build
    // resolved it, so where the path leads now doesn't matter.
    let Some(grants) = ::store::Approvals::new(&root)
        .get(Path::new(&agent.agentfile))
        .map_err(store)?
    else {
        let shown = agentfile::print_argument(&agent.agentfile);
        return Err(format!("ap: no grants are approved for {shown}"));
    };
    Ok((agent, grants))
}

fn inspect(args: &Args) -> Result<String, String> {
    let (agent, grants) = approved(&args.name)?;
    if args.grants {
        return Ok(grants.to_string());
    }
    let mut text = "layers:\n".to_string();
    for layer in &agent.layers {
        text.push_str(&format!("  {} {}\n", layer.digest, layer.instruction));
    }
    text.push_str("grants:\n");
    for line in grants.to_string().lines() {
        text.push_str(&format!("  {line}\n"));
    }
    Ok(text)
}
