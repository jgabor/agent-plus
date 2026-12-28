//! The grants of an Agentfile, and the text form that `ap inspect --grants`
//! prints and `--approve=<file>` reads.

use agentfile::{
    Auth, Destination, Error, Grants, Harness, Location, Network, NetworkRule, PathGrant, Policy,
    Reserved, Secret, Sign, Widening, parse,
};
use regex_syntax::hir::{Class, HirKind};

/// Resolves a host path the way a build in `/ctx` with home `/home/u` would,
/// without symlinks: relative paths land inside the build context.
fn resolve(text: &str) -> Result<Location, String> {
    let (path, outside) = if text == "." {
        ("/ctx".to_string(), false)
    } else if let Some(rest) = text.strip_prefix("./") {
        (format!("/ctx/{rest}"), false)
    } else if let Some(rest) = text.strip_prefix("~/") {
        (format!("/home/u/{rest}"), true)
    } else if text.starts_with('/') {
        (text.to_string(), true)
    } else {
        return Err(format!("{text} doesn't exist"));
    };
    Ok(Location { path, outside })
}

/// Parses `lines` after an `AGENT claude` line, and returns their grants.
fn grants_of(lines: &str) -> Grants {
    let instructions = parse(&format!("AGENT claude\n{lines}")).unwrap();
    Grants::read(&instructions, resolve).unwrap()
}

fn path(path: &str, write: bool) -> PathGrant {
    PathGrant {
        path: path.to_string(),
        write,
    }
}

fn secret(name: &str, hosts: &[&str], visible: bool) -> Secret {
    Secret {
        name: name.to_string(),
        hosts: hosts.iter().map(|host| host.to_string()).collect(),
        visible,
    }
}

/// Prints `grants`, reads the text back, and checks that nothing changed.
fn round_trip(grants: &Grants) -> String {
    let text = grants.to_string();
    let read: Grants = text
        .parse()
        .unwrap_or_else(|errors| panic!("{text}\n{errors:?}"));
    assert_eq!(&read, grants, "{text}");
    text
}

fn errors_of(text: &str) -> Vec<Error> {
    text.parse::<Grants>().unwrap_err()
}

// spec(Grants): | Host paths outside the build context | Text paths, `ADD`, local sources, `SHARE` |
#[test]
fn host_paths_outside_the_context_are_grants() {
    let grants = grants_of(
        "SYSTEM ~/prompts/system.md\n\
         SYSTEM \"~/a literal, not a path\"\n\
         PROMPT /etc/prompt.md\n\
         ADD ~/notes\n\
         ADD ./fixtures\n\
         REPO /src/linux\n\
         REPO jgabor/agent-plus\n\
         PLUGIN ~/plugins/review\n\
         SKILL /skills\n\
         MCP ~/servers\n\
         MCP docs https://docs.example.com/mcp\n\
         SHARE ~/data ~/data\n\
         SHARE ./out",
    );
    assert_eq!(
        grants.paths,
        vec![
            path("/etc/prompt.md", false),
            path("/home/u/data", false),
            path("/home/u/notes", false),
            path("/home/u/plugins/review", false),
            path("/home/u/prompts/system.md", false),
            path("/home/u/servers", false),
            path("/skills", false),
            path("/src/linux", false),
        ],
    );
}

// spec(Grants): | Host paths outside the build context | Text paths, `ADD`, local sources, `SHARE` |
#[test]
fn a_symlink_that_leaves_the_context_is_a_grant() {
    let instructions = parse("AGENT claude\nADD ./link\nADD ./data").unwrap();
    let grants = Grants::read(&instructions, |text| {
        if text == "./link" {
            Ok(Location {
                path: "/home/u/.ssh".to_string(),
                outside: true,
            })
        } else {
            resolve(text)
        }
    })
    .unwrap();
    assert_eq!(grants.paths, vec![path("/home/u/.ssh", false)]);
}

#[test]
fn the_caller_reports_paths_that_fail_to_resolve() {
    let instructions = parse("AGENT claude\nADD ./data\nSHARE missing\nADD gone").unwrap();
    let errors = Grants::read(&instructions, resolve).unwrap_err();
    let lines: Vec<usize> = errors.iter().map(|error| error.line).collect();
    assert_eq!(lines, vec![3, 4], "{errors:?}");
    assert!(
        errors[0].message.contains("missing doesn't exist"),
        "{errors:?}"
    );
}

// spec(Grants): | Write access to host files | `SHARE` with `rw` |
#[test]
fn a_read_write_share_is_a_write_grant() {
    let grants = grants_of(
        "SHARE ./out ~/out rw\n\
         SHARE ~/logs ~/logs rw\n\
         SHARE ./cow ~/cow\n\
         SHARE ./ro ~/ro ro\n\
         SHARE ~/notes ~/notes ro",
    );
    assert_eq!(
        grants.paths,
        vec![
            path("/ctx/out", true),
            path("/home/u/logs", true),
            path("/home/u/notes", false),
        ],
    );
}

// spec(Grants): | Write access to host files | `SHARE` with `rw` |
#[test]
fn a_path_named_twice_is_one_grant_with_the_widest_access() {
    let grants = grants_of("ADD ~/data ~/copy\nSHARE ~/data ~/data rw\nSHARE ~/data ~/again");
    assert_eq!(grants.paths, vec![path("/home/u/data", true)]);
    let grants = grants_of("ADD ~/data ~/copy\nSHARE ~/data ~/again\nSHARE ~/more ~/more rw");
    assert_eq!(
        grants.paths,
        vec![path("/home/u/data", false), path("/home/u/more", true)]
    );
}

// spec(Grants): | Secrets, their bound hosts, and their visibility | `SECRET`, `SEAL`, `AUTH key`, `AUTH token` |
#[test]
fn a_secret_named_twice_is_one_grant_with_the_widest_access() {
    let grants: Grants = "NETWORK -\nPOLICY -\nSECRET T @a.com\nSECRET T @b.com visible\n\
                          SEAL S @s.com visible\nSEAL S @s.com\n"
        .parse()
        .unwrap();
    assert_eq!(grants.secrets, vec![secret("T", &["a.com", "b.com"], true)]);
    assert_eq!(grants.seals, vec![secret("S", &["s.com"], true)]);
}

// spec(Grants): | Host environment variables | `$NAME` in `ENV` values |
#[test]
fn variables_in_env_values_are_grants() {
    let grants = grants_of(
        "ENV GREETING \"Hello, $USER\"\n\
         ENV PATHS ${HOME}/bin:${EXTRA:-/opt}\n\
         ENV AGAIN $USER\n\
         ENV PRICE \\$5\n\
         ENV PLAIN text",
    );
    assert_eq!(grants.variables, vec!["EXTRA", "HOME", "USER"]);
}

// spec(Grants): | Secrets, their bound hosts, and their visibility | `SECRET`, `SEAL`, `AUTH key`, `AUTH token` |
#[test]
fn secrets_seals_and_their_hosts_are_grants() {
    let grants = grants_of(
        "NETWORK +\n\
         SECRET STRIPE_KEY @api.stripe.com @stripe.com\n\
         SECRET GITHUB_TOKEN\n\
         SECRET NOTE visible\n\
         SEAL NPM_TOKEN @registry.npmjs.org visible",
    );
    assert_eq!(
        grants.secrets,
        vec![
            secret("GITHUB_TOKEN", &["api.github.com", "github.com"], false),
            secret("NOTE", &[], true),
            secret("STRIPE_KEY", &["api.stripe.com", "stripe.com"], false),
        ],
    );
    assert_eq!(
        grants.seals,
        vec![secret("NPM_TOKEN", &["registry.npmjs.org"], true)],
    );
    assert_eq!(grants.auth, None);
}

// spec(Grants): | Secrets, their bound hosts, and their visibility | `SECRET`, `SEAL`, `AUTH key`, `AUTH token` |
#[test]
fn auth_key_and_token_are_grants_and_login_is_not() {
    assert_eq!(grants_of("AUTH key").auth, Some(Auth::Key));
    assert_eq!(grants_of("AUTH token").auth, Some(Auth::Token));
    assert_eq!(grants_of("AUTH login").auth, None);
    assert_eq!(grants_of("").auth, None);
}

// spec(Grants): | Network policy | `NETWORK`, including the default |
#[test]
fn the_network_policy_is_a_grant_with_its_default() {
    assert_eq!(
        grants_of("").network,
        Network {
            default: Sign::Deny,
            rules: Vec::new(),
        },
    );
    let grants = grants_of("NETWORK -\nNETWORK +github.com:22");
    assert_eq!(grants.network.default, Sign::Deny);
    assert_eq!(
        grants.network.rules,
        vec![NetworkRule {
            sign: Sign::Allow,
            destination: Destination::Host {
                name: "github.com".to_string(),
                port: Some(22),
            },
        }],
    );
    assert!(round_trip(&grants_of("")).contains("NETWORK -\n"));
    assert!(round_trip(&grants_of("NETWORK +")).contains("NETWORK +\n"));
}

// spec(Grants): | Other agents it may call | `POLICY`, including the default |
#[test]
fn the_agents_it_may_call_are_a_grant_with_the_default() {
    assert_eq!(
        grants_of("").policy,
        Policy {
            default: Sign::Deny,
            rules: Vec::new(),
        },
    );
    assert_eq!(grants_of("POLICY +").policy.default, Sign::Allow);
    assert_eq!(
        grants_of("POLICY +reviewer").policy,
        Policy {
            default: Sign::Deny,
            rules: vec![(Sign::Allow, "reviewer".to_string())],
        },
    );
    let text = round_trip(&grants_of("POLICY +reviewer"));
    assert!(text.contains("POLICY -\n"), "{text}");
    assert!(text.contains("POLICY +reviewer\n"), "{text}");
}

/// Only a fetch finds that a source needs your git credentials, so the
/// instructions alone ask for none.
#[test]
fn git_credentials_are_left_out() {
    let grants = grants_of("REPO jgabor/private\nPLUGIN https://github.com/jgabor/plugins.git");
    assert_eq!(grants, grants_of(""));
}

// spec(Grants): | Your git credentials, for sources that need them | `REPO`, `PLUGIN`, `SKILL`, `MCP` |
#[test]
fn a_source_that_needs_your_git_credentials_is_a_grant() {
    let mut grants = grants_of("REPO https://git.test/me/private\nREPO https://git.test/me/other");
    assert!(grants.credential("https://git.test/me/private"));
    assert!(grants.credential("https://git.test/me/other"));
    assert!(!grants.credential("https://git.test/me/private"));
    assert_eq!(
        grants.credentials,
        ["https://git.test/me/other", "https://git.test/me/private"]
    );
    let text = round_trip(&grants);
    assert!(
        text.ends_with(
            "CREDENTIALS https://git.test/me/other\n\
             CREDENTIALS https://git.test/me/private\n\
             NETWORK -\nPOLICY -\n"
        ),
        "{text}"
    );
    let errors = errors_of("CREDENTIALS\nCREDENTIALS a b\nCREDENTIALS \"\"\nNETWORK +\nPOLICY +");
    let lines: Vec<usize> = errors.iter().map(|error| error.line).collect();
    assert_eq!(lines, vec![1, 2, 3], "{errors:?}");
}

// spec(Grants): A grant widens when the Agentfile asks for anything in the table, other than network policy, that the approval doesn't hold, such as a new path, write access to an approved one, or a secret that becomes `visible`.
#[test]
fn a_source_that_newly_needs_your_git_credentials_widens() {
    let adapter = |_, _: Option<&str>| Reserved::default();
    let approved = grants_of("REPO https://git.test/a\nREPO https://git.test/b");
    let mut now = approved.clone();
    now.credential("https://git.test/a");
    let wider = now.widening(&approved, adapter);
    assert_eq!(
        wider,
        [Widening::Credentials("https://git.test/a".to_string())]
    );
    assert_eq!(wider[0].to_string(), "CREDENTIALS https://git.test/a");
    // A source that no longer needs them narrows.
    assert!(approved.widening(&now, adapter).is_empty());
    let mut approved = now.clone();
    now.credential("https://git.test/b");
    approved.credential("https://git.test/c");
    assert_eq!(
        now.widening(&approved, adapter),
        [Widening::Credentials("https://git.test/b".to_string())]
    );
}

// spec(Grants): With `AUTH key`, the grants name the harness under `NETWORK +` too, because the harness decides which key `ap` reads.
#[test]
fn the_harness_is_a_grant_under_network_deny_and_with_auth_key() {
    assert_eq!(grants_of("NETWORK +").harness, None);
    assert_eq!(grants_of("NETWORK +\nAUTH token").harness, None);
    assert_eq!(
        round_trip(&grants_of("NETWORK +\nAUTH key")),
        "AGENT claude\nAUTH key\nNETWORK +\nPOLICY -\n"
    );
    assert_eq!(grants_of("NETWORK -").harness, Some(Harness::Claude));
    assert_eq!(grants_of("").harness, Some(Harness::Claude));
    let instructions = parse("AGENT codex:0.169.0\nNETWORK -").unwrap();
    let grants = Grants::read(&instructions, resolve).unwrap();
    assert_eq!(grants.harness, Some(Harness::Codex));
    assert_eq!(round_trip(&grants), "AGENT codex\nNETWORK -\nPOLICY -\n");
    let instructions = parse("AGENT antigravity:1.5.30\nNETWORK -").unwrap();
    let grants = Grants::read(&instructions, resolve).unwrap();
    assert_eq!(grants.harness, Some(Harness::Antigravity));
    assert_eq!(
        round_trip(&grants),
        "AGENT antigravity\nNETWORK -\nPOLICY -\n"
    );
    let instructions = parse("AGENT opencode:2.5.1\nNETWORK -").unwrap();
    let grants = Grants::read(&instructions, resolve).unwrap();
    assert_eq!(grants.harness, Some(Harness::OpenCode));
    assert_eq!(round_trip(&grants), "AGENT opencode\nNETWORK -\nPOLICY -\n");
}

// spec(NETWORK under OpenCode): Under OpenCode, the harness hosts follow from `AGENT` and from the provider that `MODEL` names, so the grants you approve name the harness and the provider, not their hosts.
// spec(Grants under OpenCode): With `AUTH key` under OpenCode, the grants name the provider that `MODEL` names, beside the harness.
#[test]
fn the_grants_name_opencode_s_provider_and_not_its_hosts() {
    let opencode = |lines: &str| {
        let instructions = parse(&format!("AGENT opencode\n{lines}")).unwrap();
        round_trip(&Grants::read(&instructions, resolve).unwrap())
    };
    assert_eq!(
        opencode("MODEL openrouter/z-ai/glm-5#high\nNETWORK -"),
        "AGENT opencode openrouter\nNETWORK -\nPOLICY -\n"
    );
    assert_eq!(
        opencode("MODEL anthropic/claude-haiku-5-5\nNETWORK +\nAUTH key"),
        "AGENT opencode anthropic\nAUTH key\nNETWORK +\nPOLICY -\n"
    );
    // Without either, nothing that you approve follows from the provider.
    assert_eq!(
        opencode("MODEL anthropic/claude-haiku-5-5\nNETWORK +"),
        "NETWORK +\nPOLICY -\n"
    );
    // Another harness's `MODEL` names no provider.
    let claude = grants_of("MODEL anthropic/claude-haiku-5-5\nNETWORK -");
    assert_eq!(claude.provider, None);
}

#[test]
fn an_agent_line_takes_the_agentfile_s_argument_once() {
    let grants: Grants = "AGENT codex:latest\nNETWORK -\nPOLICY +\n".parse().unwrap();
    assert_eq!(grants.harness, Some(Harness::Codex));
    assert_eq!(
        errors_of("AGENT\nAGENT gemini\nAGENT claude\nAGENT codex\nNETWORK -\nPOLICY +\n"),
        [
            Error::new(1, "`AGENT` needs a harness".to_string()),
            Error::new(
                2,
                "`AGENT` takes `claude`, `codex`, `antigravity`, or `opencode`, but found `gemini`"
                    .to_string(),
            ),
            Error::new(4, "the grants already have an `AGENT` line".to_string()),
        ],
    );
}

#[test]
fn only_an_opencode_agent_line_takes_a_provider() {
    let wrong = "`AGENT` takes one harness, and for `opencode`, the provider that `MODEL` names";
    for line in [
        "AGENT claude anthropic",
        "AGENT opencode \"\"",
        "AGENT opencode anthropic openai",
    ] {
        assert_eq!(
            errors_of(&format!("{line}\nNETWORK -\nPOLICY +\n")),
            [Error::new(1, wrong.to_string())],
            "{line}"
        );
    }
}

#[test]
fn the_text_form_uses_agentfile_lines() {
    let grants = grants_of(
        "SHARE ./out ~/out rw\n\
         ADD ~/notes\n\
         ENV GREETING \"Hello, $USER\"\n\
         SECRET STRIPE_KEY @stripe.com @api.stripe.com\n\
         SEAL NPM_TOKEN @registry.npmjs.org visible\n\
         AUTH key\n\
         NETWORK -\n\
         NETWORK +github.com:22\n\
         NETWORK -10.1.0.0/16\n\
         NETWORK +[2606:4700::]/32:443\n\
         NETWORK +https://codeberg.org/forgejo\n\
         NETWORK +stripe.com\n\
         NETWORK +registry.npmjs.org\n\
         POLICY +reviewer",
    );
    assert_eq!(
        round_trip(&grants),
        "AGENT claude\n\
         PATH /ctx/out rw\n\
         PATH /home/u/notes\n\
         VARIABLE USER\n\
         SECRET STRIPE_KEY @api.stripe.com @stripe.com\n\
         SEAL NPM_TOKEN @registry.npmjs.org visible\n\
         AUTH key\n\
         NETWORK -\n\
         NETWORK +[2606:4700::]/32:443\n\
         NETWORK +github.com:22\n\
         NETWORK +https://codeberg.org/forgejo\n\
         NETWORK +registry.npmjs.org\n\
         NETWORK +stripe.com\n\
         NETWORK -10.1.0.0/16\n\
         POLICY -\n\
         POLICY +reviewer\n",
    );
}

#[test]
fn the_order_of_lines_does_not_change_the_list() {
    let one = grants_of("ADD ~/b\nADD ~/a\nNETWORK +b.com\nNETWORK +a.com\nPOLICY -x\nPOLICY -w");
    let other = grants_of("ADD ~/a\nADD ~/b\nNETWORK +a.com\nNETWORK +b.com\nPOLICY -w\nPOLICY -x");
    assert_eq!(one, other);
    assert_eq!(one.to_string(), other.to_string());
}

#[test]
fn every_kind_of_rule_reads_back() {
    round_trip(&grants_of(
        "NETWORK +\n\
         NETWORK -1.1.1.1\n\
         NETWORK -1.1.1.1:53\n\
         NETWORK +[::1]\n\
         NETWORK +[2606:4700::]/32\n\
         NETWORK +http://example.com\n\
         NETWORK -https://example.com:8443/a/b\n\
         POLICY +\n\
         POLICY -stranger",
    ));
    round_trip(&grants_of("AUTH token\nSECRET NOTE visible"));
}

#[test]
fn reading_takes_comments_blank_lines_and_any_case() {
    let grants: Grants = "# approved\n\n  path /a rw\nnetwork -\r\nPolicy +\n"
        .parse()
        .unwrap();
    assert_eq!(grants.paths, vec![path("/a", true)]);
    assert_eq!(grants.network.default, Sign::Deny);
    assert_eq!(grants.policy.default, Sign::Allow);
}

#[test]
fn paths_with_spaces_quotes_and_backslashes_read_back() {
    for name in [
        "my notes",
        "say \"hi\"",
        "back\\slash",
        "\\u{41}",
        "#hash",
        "--flag",
    ] {
        let instructions = parse("AGENT claude\nADD ./x").unwrap();
        let grants = Grants::read(&instructions, |_| {
            Ok(Location {
                path: format!("/home/u/{name}"),
                outside: true,
            })
        })
        .unwrap();
        round_trip(&grants);
    }
}

#[test]
fn control_characters_and_bidirectional_overrides_are_escaped() {
    let name = "a\u{1b}[31m\u{202e}b\u{2066}c\nd\te\u{7f}f\u{2028}g\u{200f}h";
    let instructions = parse("AGENT claude\nADD ./x\nSECRET X\u{202e}Y visible").unwrap();
    let grants = Grants::read(&instructions, |_| {
        Ok(Location {
            path: format!("/home/u/{name}"),
            outside: true,
        })
    })
    .unwrap();
    let text = round_trip(&grants);
    assert!(
        text.contains(
            "PATH /home/u/a\\u{1b}[31m\\u{202e}b\\u{2066}c\\u{a}d\\u{9}e\\u{7f}f\\u{2028}g\\u{200f}h\n"
        ),
        "{text}",
    );
    assert!(text.contains("SECRET X\\u{202e}Y visible\n"), "{text}");
    let printable = |c: char| !c.is_control() && !('\u{2000}'..='\u{206f}').contains(&c);
    assert!(
        text.lines().all(|line| line.chars().all(printable)),
        "{text}"
    );
}

/// The characters in the regular expression class `class`, by the tables of
/// `regex-syntax`, which come from Unicode's own files.
fn characters(class: &str) -> Vec<char> {
    let class = regex_syntax::parse(class).unwrap();
    let HirKind::Class(Class::Unicode(class)) = class.kind() else {
        panic!("{class:?}");
    };
    (class.iter())
        .flat_map(|range| range.start()..=range.end())
        .collect()
}

/// The characters that `escape` doesn't leave as they are.
fn escaped(escape: fn(&str) -> String) -> Vec<char> {
    ('\0'..=char::MAX)
        .filter(|c| {
            let text = c.to_string();
            escape(&text) != text
        })
        .collect()
}

// spec(Grants): Approval prompts also escape each character that you can't see: whitespace other than a space, the blank braille pattern, and what Unicode calls a format character or default ignorable, such as a zero width space.
#[test]
fn every_character_you_cant_see_is_escaped() {
    let unseen = r"[\p{Cc}\p{Cf}\p{White_Space}\p{Default_Ignorable_Code_Point}\x{2800}--\x20]";
    assert_eq!(escaped(agentfile::printable), characters(unseen));
}

#[test]
fn prose_escapes_only_controls_whitespace_and_what_changes_direction() {
    let disruptive = r"[\p{Cc}\p{White_Space}\p{Bidi_Control}--\x20]";
    assert_eq!(escaped(agentfile::printable_prose), characters(disruptive));
}

#[test]
fn the_ignorable_characters_are_unicode_s() {
    let ignorable: Vec<char> = ('\0'..=char::MAX)
        .filter(|c| agentfile::ignorable(*c))
        .collect();
    let unicode_s = characters(r"\p{Default_Ignorable_Code_Point}");
    assert_eq!(ignorable, unicode_s);
}

#[test]
fn reading_rejects_what_it_does_not_know() {
    let errors = errors_of(
        "PATH relative\n\
         PATH /a wr\n\
         VARIABLE 1BAD\n\
         SECRET HIDDEN\n\
         AUTH login\n\
         NETWORK +bad_host\n\
         POLICY +Upper\n\
         SHARE /a\n\
         PATH /bad\\escape\n\
         PATH /bad\\u{110000}\n\
         PATH /seven\\u{0000041}\n\
         NETWORK -\n\
         POLICY -",
    );
    let lines: Vec<usize> = errors.iter().map(|error| error.line).collect();
    assert_eq!(lines, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11], "{errors:?}");
}

#[test]
fn reading_needs_both_defaults_once() {
    let errors = errors_of("PATH /a");
    assert_eq!(errors.len(), 2, "{errors:?}");
    let errors = errors_of("NETWORK -\nNETWORK +\nPOLICY +\nPOLICY +");
    let lines: Vec<usize> = errors.iter().map(|error| error.line).collect();
    assert_eq!(lines, vec![2, 4], "{errors:?}");
}
