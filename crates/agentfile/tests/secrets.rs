//! The arguments of `ENV`, `SECRET`, `SEAL`, and `AUTH`, the variables in
//! `ENV` values, and the typed values they parse into.

use agentfile::{
    Auth, Env, Error, Harness, Part, Reserved, Secret, Secrets, Text, is_variable_name, parse,
    parse_for, reserved,
};

/// Parses `lines` after an `AGENT claude` line and a `NETWORK +` line, so
/// that `NETWORK` denies no bound host, and returns their values.
fn secrets_of(lines: &str) -> Secrets {
    let instructions = parse(&format!("AGENT claude\nNETWORK +\n{lines}")).unwrap();
    Secrets::read(&instructions).unwrap()
}

/// Parses a whole Agentfile, and returns its errors.
fn errors(source: &str) -> Vec<Error> {
    parse(source).unwrap_err()
}

/// Parses `lines` after an `AGENT claude` line, and returns their errors.
fn errors_after_agent(lines: &str) -> Vec<Error> {
    errors(&format!("AGENT claude\n{lines}"))
}

/// Parses `line` after an `AGENT claude` line, and returns its one error.
fn error_of(line: &str) -> Error {
    let mut errors = errors_after_agent(line);
    assert_eq!(errors.len(), 1, "{line:?}: {errors:?}");
    let error = errors.remove(0);
    assert_eq!(error.line, 2, "{error:?}");
    error
}

fn lines_of(errors: &[Error]) -> Vec<usize> {
    errors.iter().map(|error| error.line).collect()
}

/// The parsed value of the one `ENV` in `line`.
fn env_value(line: &str) -> Vec<Part> {
    let mut env = secrets_of(line).env;
    assert_eq!(env.len(), 1, "{env:?}");
    env.remove(0).value
}

fn literal(text: &str) -> Part {
    Part::Literal(text.to_string())
}

fn variable(name: &str) -> Part {
    Part::Variable {
        name: name.to_string(),
        default: None,
    }
}

fn variable_or(name: &str, default: &str) -> Part {
    Part::Variable {
        name: name.to_string(),
        default: Some(default.to_string()),
    }
}

fn secret(name: &str, hosts: &[&str], visible: bool) -> Secret {
    Secret {
        name: name.to_string(),
        hosts: hosts.iter().map(|host| host.to_string()).collect(),
        visible,
    }
}

#[test]
fn env_reads_a_key_and_a_value() {
    assert_eq!(
        secrets_of("ENV LOG_LEVEL debug\n").env,
        [Env {
            key: "LOG_LEVEL".to_string(),
            value: vec![literal("debug")],
        }]
    );
}

// spec(ENV): The value follows the [single-line text](#text-values) rule: one quoted string is unquoted, and anything else is taken verbatim.
#[test]
fn an_env_value_follows_the_single_line_text_rule() {
    for (rest, expected) in [
        (r#""Be concise.""#, "Be concise."),
        (r#""say \"hi\"""#, r#"say "hi""#),
        (r#"Say "hello" first."#, r#"Say "hello" first."#),
        (r#""a" "b""#, r#""a" "b""#),
        ("fix #12 # now", "fix #12 # now"),
        ("Run tool --verbose", "Run tool --verbose"),
        ("./not/a/path", "./not/a/path"),
        (r#""""#, ""),
    ] {
        let value = env_value(&format!("ENV KEY {rest}\n"));
        let expected = if expected.is_empty() {
            vec![]
        } else {
            vec![literal(expected)]
        };
        assert_eq!(value, expected, "{rest}");
    }
}

#[test]
fn whitespace_around_an_env_value_is_not_part_of_it() {
    assert_eq!(
        env_value("ENV KEY   two  words   \n"),
        [literal("two  words")]
    );
}

#[test]
fn env_needs_a_key_and_a_value() {
    for line in ["ENV\n", "ENV KEY\n", "ENV KEY   \n"] {
        let error = error_of(line);
        assert!(error.message.contains("`ENV`"), "{line:?}: {error:?}");
    }
}

#[test]
fn an_env_key_that_starts_with_two_dashes_is_a_flag() {
    let error = error_of("ENV --force value\n");
    assert!(error.message.contains("`--force`"), "{error:?}");
    assert_eq!(secrets_of("ENV \"--force\" value\n").env[0].key, "--force");
}

#[test]
fn an_env_key_cannot_be_empty_or_hold_an_equals_sign() {
    for line in ["ENV \"\" value\n", "ENV KEY=value other\n"] {
        error_of(line);
    }
}

// spec(Variables): `$NAME` and `${NAME}` expand only in `ENV` values.
// spec(ENV): The value is either literal or uses [variables](#variables) read from the host at run time.
#[test]
fn an_env_value_parses_into_literal_parts_and_variables() {
    assert_eq!(
        env_value("ENV AWS_REGION $AWS_REGION\n"),
        [variable("AWS_REGION")]
    );
    assert_eq!(env_value("ENV HOME_DIR ${HOME}\n"), [variable("HOME")]);
    assert_eq!(
        env_value("ENV PATHS $HOME/bin:${XDG_BIN}/x\n"),
        [
            variable("HOME"),
            literal("/bin:"),
            variable("XDG_BIN"),
            literal("/x"),
        ]
    );
    assert_eq!(
        env_value("ENV TAG ${A}${B}_$C_D.$e9\n"),
        [
            variable("A"),
            variable("B"),
            literal("_"),
            variable("C_D"),
            literal("."),
            variable("e9"),
        ]
    );
}

#[test]
fn a_variable_can_have_a_default() {
    assert_eq!(
        env_value("ENV EDITOR ${EDITOR:-vi}\n"),
        [variable_or("EDITOR", "vi")]
    );
    assert_eq!(
        env_value("ENV EDITOR ${EDITOR:-}\n"),
        [variable_or("EDITOR", "")]
    );
    assert_eq!(
        env_value("ENV URL ${URL:-http://localhost:8080/a b}\n"),
        [variable_or("URL", "http://localhost:8080/a b")]
    );
    assert_eq!(
        env_value("ENV PRICE ${PRICE:-\\$5}!\n"),
        [variable_or("PRICE", "$5"), literal("!")]
    );
    assert_eq!(
        env_value("ENV PRICE ${PRICE:-$5 or 5$}\n"),
        [variable_or("PRICE", "$5 or 5$")]
    );
}

// spec(Variables): `\$` is a literal dollar sign.
#[test]
fn an_escaped_dollar_sign_is_literal() {
    assert_eq!(
        env_value("ENV PRICE \\$HOME costs \\$5\n"),
        [literal("$HOME costs $5")]
    );
    assert_eq!(env_value("ENV PATH_SEP a\\b\\$\n"), [literal(r"a\b$")]);
}

#[test]
fn a_dollar_sign_that_starts_no_name_is_literal() {
    for rest in ["5$", "$", "$ 5", "$5", "$-", "a$.b"] {
        assert_eq!(
            env_value(&format!("ENV PRICE {rest}\n")),
            [literal(rest)],
            "{rest}"
        );
    }
}

// spec(Variables): Quotes don't stop expansion.
#[test]
fn quotes_do_not_stop_variables() {
    assert_eq!(
        env_value("ENV GREETING \"Hello, $USER\"\n"),
        [literal("Hello, "), variable("USER")]
    );
    assert_eq!(
        env_value("ENV GREETING say \"$USER\"\n"),
        [literal("say \""), variable("USER"), literal("\"")]
    );
}

#[test]
fn a_bad_variable_is_an_error() {
    for rest in [
        "${HOME",
        "${}",
        "${1A}",
        "${A B}",
        "${A-b}",
        "${A:+b}",
        "${A:=b}",
        "${A:-$B}",
        "${A:-${B}}",
    ] {
        let error = error_of(&format!("ENV KEY {rest}\n"));
        assert!(error.message.contains("${"), "{rest}: {error:?}");
    }
}

// spec(Variables): Everywhere else, `$` is literal.
#[test]
fn a_dollar_sign_outside_env_is_literal() {
    let instructions =
        parse("AGENT claude\nSYSTEM Hello, $USER\nPROMPT \"${HOME:-x}\"\nMODEL $MODEL\n").unwrap();
    assert_eq!(
        instructions[1].text,
        Some(Text::Literal("Hello, $USER".to_string()))
    );
    assert_eq!(
        instructions[2].text,
        Some(Text::Literal("${HOME:-x}".to_string()))
    );
    assert_eq!(instructions[3].arguments, ["$MODEL"]);
    assert_eq!(
        secrets_of("SECRET $TOKEN @example.com\n").secrets,
        [secret("$TOKEN", &["example.com"], false)]
    );
}

// spec(ENV): A name can appear on only one `ENV`, `SECRET`, or `SEAL` line.
#[test]
fn an_env_key_can_be_set_only_once() {
    let errors = errors_after_agent("ENV A 1\nENV B 2\nENV A 3\nENV A 4\n");
    assert_eq!(lines_of(&errors), [4, 5], "{errors:?}");
    assert!(errors[0].message.contains("line 2"), "{errors:?}");
}

// spec(ENV): A name can appear on only one `ENV`, `SECRET`, or `SEAL` line.
#[test]
fn an_env_key_cannot_be_a_secret_or_a_seal() {
    for lines in [
        "ENV TOKEN x\nSECRET TOKEN @example.com\nNETWORK +\n",
        "SECRET TOKEN @example.com\nENV TOKEN x\nNETWORK +\n",
        "ENV TOKEN x\nSEAL TOKEN visible\n",
        "SEAL TOKEN visible\nENV TOKEN x\n",
    ] {
        let errors = errors_after_agent(lines);
        assert_eq!(lines_of(&errors), [3], "{lines:?}: {errors:?}");
        assert!(errors[0].message.contains("`TOKEN`"), "{errors:?}");
    }
}

/// Checks that an `ENV` value that reads `$<name>` is an error, on a line
/// before `declaration` or after it, and that the error names what it found.
fn assert_env_cannot_read(declaration: &str, name: &str, kind: &str) {
    for value in [
        format!("${name}"),
        format!("${{{name}}}"),
        format!("${{{name}:-none}}"),
        format!("\"Bearer ${name}\""),
        format!("x${{{name}}}y"),
    ] {
        let env = format!("ENV TOKEN {value}");
        for (lines, env_line, declaration_line) in [
            (format!("{declaration}\n{env}\nNETWORK +\n"), 3, 2),
            (format!("{env}\n{declaration}\nNETWORK +\n"), 2, 3),
        ] {
            let errors = errors_after_agent(&lines);
            assert_eq!(lines_of(&errors), [env_line], "{lines:?}: {errors:?}");
            let message = &errors[0].message;
            for named in [
                "`ENV TOKEN`",
                &format!("`{name}`"),
                &format!("line {declaration_line}"),
                &format!("hidden `{kind}`"),
                "Remove",
                "`visible`",
            ] {
                assert!(message.contains(named), "{named}: {message}");
            }
        }
    }
}

// spec(ENV): An `ENV` value that reads the host variable of a hidden `SECRET` or `SEAL`, or the one that [`AUTH key`](#auth) takes its key from, is an error, as in `ENV TOKEN $GITHUB_TOKEN` with `SECRET GITHUB_TOKEN`, because it would hand the agent the value that the other line hides.
#[test]
fn an_env_value_cannot_read_a_hidden_secret() {
    assert_env_cannot_read("SECRET GITHUB_TOKEN", "GITHUB_TOKEN", "SECRET");
}

// spec(ENV): An `ENV` value that reads the host variable of a hidden `SECRET` or `SEAL`, or the one that [`AUTH key`](#auth) takes its key from, is an error, as in `ENV TOKEN $GITHUB_TOKEN` with `SECRET GITHUB_TOKEN`, because it would hand the agent the value that the other line hides.
#[test]
fn an_env_value_cannot_read_a_hidden_seal() {
    assert_env_cannot_read(
        "SEAL DEPLOY_TOKEN @deploy.example.com",
        "DEPLOY_TOKEN",
        "SEAL",
    );
}

// spec(ENV): An `ENV` value that reads the host variable of a hidden `SECRET` or `SEAL`, or the one that [`AUTH key`](#auth) takes its key from, is an error, as in `ENV TOKEN $GITHUB_TOKEN` with `SECRET GITHUB_TOKEN`, because it would hand the agent the value that the other line hides.
#[test]
fn a_run_cannot_read_a_hidden_secret_into_env() {
    // `ap run` reads a built agent's instructions with `Secrets::read`, not
    // `parse`.
    let instruction = |line, name: &str, arguments: &[&str]| agentfile::Instruction {
        line,
        name: name.to_string(),
        arguments: arguments
            .iter()
            .map(|argument| argument.to_string())
            .collect(),
        text: None,
    };
    let instructions = [
        instruction(1, "ENV", &["TOKEN $GITHUB_TOKEN"]),
        instruction(2, "SECRET", &["GITHUB_TOKEN"]),
        instruction(3, "NETWORK", &["+"]),
    ];
    let errors = Secrets::read(&instructions).unwrap_err();
    assert_eq!(lines_of(&errors), [1], "{errors:?}");
}

#[test]
fn an_env_value_that_reads_a_hidden_secret_twice_has_one_error() {
    let errors = errors_after_agent(
        "SECRET GITHUB_TOKEN\nSECRET OTHER @example.com\n\
         ENV PAIR $GITHUB_TOKEN:${GITHUB_TOKEN}:$OTHER\nNETWORK +\n",
    );
    assert_eq!(lines_of(&errors), [4, 4], "{errors:?}");
    assert!(errors[0].message.contains("`$GITHUB_TOKEN`"), "{errors:?}");
    assert!(errors[1].message.contains("`$OTHER`"), "{errors:?}");
}

// spec(ENV): The value is either literal or uses [variables](#variables) read from the host at run time.
#[test]
fn an_env_value_can_read_a_visible_secret() {
    for lines in [
        "SECRET AWS_KEY visible\nENV KEY $AWS_KEY\n",
        "ENV KEY ${AWS_KEY:-none}\nSECRET AWS_KEY visible\n",
        // `\$` reads no variable.
        "SECRET GITHUB_TOKEN\nENV TOKEN \\$GITHUB_TOKEN\n",
    ] {
        secrets_of(lines);
    }
}

// spec(ENV): The value is either literal or uses [variables](#variables) read from the host at run time.
#[test]
fn an_env_value_can_read_a_visible_seal() {
    for lines in [
        "SEAL AWS_KEY visible\nENV KEY $AWS_KEY\n",
        "ENV KEY ${AWS_KEY:-none}\nSEAL AWS_KEY visible\n",
    ] {
        secrets_of(lines);
    }
}

#[test]
fn secret_reads_a_name_hosts_and_visible() {
    assert_eq!(
        secrets_of(
            "SECRET STRIPE_API_KEY @api.stripe.com\n\
             SECRET AWS_SECRET_ACCESS_KEY visible\n\
             SECRET MULTI @a.example.com @b.example.com visible\n"
        )
        .secrets,
        [
            secret("STRIPE_API_KEY", &["api.stripe.com"], false),
            secret("AWS_SECRET_ACCESS_KEY", &[], true),
            secret("MULTI", &["a.example.com", "b.example.com"], true),
        ]
    );
}

// spec(SECRET): Bound hosts come from the `@<host>` list.
#[test]
fn bound_hosts_come_from_the_host_list() {
    assert_eq!(
        secrets_of("SECRET DEPLOY @deploy.example.com @localhost\n").secrets,
        [secret(
            "DEPLOY",
            &["deploy.example.com", "localhost"],
            false
        )]
    );
}

// spec(SECRET): An `@<host>` list replaces the adapter's defaults.
#[test]
fn a_host_list_replaces_the_defaults() {
    assert_eq!(
        secrets_of("SECRET GITHUB_TOKEN @ghe.example.com\n").secrets,
        [secret("GITHUB_TOKEN", &["ghe.example.com"], false)]
    );
}

// spec(SECRET): Well-known names have adapter defaults, so `@<host>` is optional for them.
// spec(SECRET): | `ANTHROPIC_API_KEY` | `api.anthropic.com` |
// spec(SECRET): | `OPENAI_API_KEY`, `CODEX_API_KEY` | `api.openai.com` |
// spec(SECRET): | `GEMINI_API_KEY` | `generativelanguage.googleapis.com` |
// spec(SECRET): | `GITHUB_TOKEN`, `GH_TOKEN` | `github.com`, `api.github.com` |
#[test]
fn well_known_names_have_default_hosts() {
    let github = ["github.com", "api.github.com"];
    assert_eq!(
        secrets_of(
            "SECRET ANTHROPIC_API_KEY\n\
             SECRET OPENAI_API_KEY\n\
             SECRET CODEX_API_KEY\n\
             SECRET GEMINI_API_KEY\n\
             SECRET GITHUB_TOKEN\n\
             SECRET GH_TOKEN\n"
        )
        .secrets,
        [
            secret("ANTHROPIC_API_KEY", &["api.anthropic.com"], false),
            secret("OPENAI_API_KEY", &["api.openai.com"], false),
            secret("CODEX_API_KEY", &["api.openai.com"], false),
            secret(
                "GEMINI_API_KEY",
                &["generativelanguage.googleapis.com"],
                false
            ),
            secret("GITHUB_TOKEN", &github, false),
            secret("GH_TOKEN", &github, false),
        ]
    );
}

#[test]
fn a_visible_well_known_secret_keeps_its_default_hosts() {
    assert_eq!(
        secrets_of("SECRET GH_TOKEN visible\n").secrets,
        [secret("GH_TOKEN", &["github.com", "api.github.com"], true)]
    );
}

// spec(SECRET): A hidden secret with neither `@<host>` nor an adapter default is an error.
#[test]
fn a_hidden_secret_needs_bound_hosts() {
    let error = error_of("SECRET STRIPE_API_KEY\n");
    assert!(error.message.contains("`STRIPE_API_KEY`"), "{error:?}");
    assert!(error.message.contains("@"), "{error:?}");
    assert_eq!(
        secrets_of("SECRET STRIPE_API_KEY visible\n").secrets.len(),
        1
    );
}

#[test]
fn secret_needs_a_name() {
    for line in [
        "SECRET\n",
        "SECRET @api.stripe.com\n",
        "SECRET visible\n",
        "SECRET \"\" visible\n",
        "SECRET A=B visible\n",
    ] {
        let error = error_of(line);
        assert!(error.message.contains("`SECRET`"), "{line:?}: {error:?}");
    }
}

#[test]
fn a_host_must_be_a_host_name() {
    for host in [
        "@",
        "@https://api.stripe.com",
        "@api.stripe.com/v1",
        "@*.example.com",
        "@host:443",
    ] {
        let error = error_of(&format!("SECRET KEY {host}\n"));
        assert!(error.message.contains(host), "{host}: {error:?}");
    }
}

// spec(SECRET): A bound host is a name that a `NETWORK` host rule takes, with an optional final dot.
#[test]
fn a_bound_host_is_a_name_a_host_rule_takes() {
    let label = "a".repeat(63);
    let long = format!("{label}.{label}.{label}.{}.com", "b".repeat(57));
    assert_eq!(long.len(), 253);
    for host in [
        "a.com",
        "a.com.",
        "Api-1.Example.com",
        "localhost",
        "1a",
        "xn--bcher-kva.example",
        "host.ap.internal",
        &format!("{label}.com"),
        &long,
    ] {
        let closed = format!("SECRET KEY @{host}\nNETWORK -\n");
        assert_denied(&closed, "KEY", &[host]);
        // The rule `ap` suggests for it parses, and allows it.
        let message = &errors_after_agent(&closed)[0].message;
        let rule = (message.split_once("`NETWORK +"))
            .and_then(|(_, after)| after.split_once('`'))
            .map(|(rule, _)| rule)
            .unwrap_or_else(|| panic!("no rule in {message}"));
        assert_allowed(&format!("{closed}NETWORK +{rule}\n"));
    }
}

// spec(SECRET): Any other bound host, such as `@.`, `@a..com`, `@-a.com`, `@1.2.3`, or a name with a label longer than 63 characters, is an error.
#[test]
fn a_bound_host_no_host_rule_takes_is_an_error() {
    let label = "a".repeat(64);
    let long = format!("{0}.{0}.{0}.{0}.com", "a".repeat(62));
    assert_eq!(long.len(), 255);
    for host in [
        "-a.com",
        "a-.com",
        "a.-b.com",
        "123",
        "1.2.3",
        "a.123",
        "256.1.1.1",
        "01.2.3.4",
        "a_b.com",
        "a.com..",
        &format!("{label}.com"),
        &long,
    ] {
        let error = error_of(&format!("SECRET KEY @{host}\n"));
        assert!(error.message.contains(&format!("`@{host}`")), "{error:?}");
        let error = error_of(&format!("SEAL KEY @{host}\n"));
        assert!(error.message.contains(&format!("`@{host}`")), "{error:?}");
        // Nor can `NETWORK` name it.
        assert_eq!(errors_after_agent(&format!("NETWORK +{host}\n")).len(), 1);
    }
    // An IP rule can name an IPv6 address, but a bound host can't be one.
    for host in ["2001:db8::1", "[2001:db8::1]"] {
        let error = error_of(&format!("SECRET KEY @{host}\n"));
        assert!(error.message.contains(&format!("`@{host}`")), "{error:?}");
    }
}

// spec(SECRET): An IPv4 address is an error too, because a TLS server name can't hold one.
#[test]
fn a_bound_host_that_is_an_ipv4_address_is_an_error() {
    for host in ["10.0.0.1", "10.0.0.1."] {
        for line in [
            format!("SECRET KEY @{host}\n"),
            format!("SEAL KEY @{host}\n"),
            format!("SECRET KEY @a.com @{host} visible\n"),
        ] {
            // A rule that allows the address doesn't make it a bound host.
            let error = error_of(&format!("{line}NETWORK +10.0.0.1\n"));
            assert!(error.message.contains(&format!("`@{host}`")), "{error:?}");
            assert!(error.message.contains("TLS server name"), "{error:?}");
        }
    }
}

// spec(Arguments): The word is matched exactly and must be the last argument.
#[test]
fn visible_is_matched_exactly_and_comes_last() {
    for line in [
        "SECRET KEY visible @api.example.com\n",
        "SECRET KEY Visible\n",
        "SECRET KEY @api.example.com hidden\n",
        "SECRET KEY visible visible\n",
        "SEAL KEY visible @api.example.com\n",
    ] {
        error_of(line);
    }
}

#[test]
fn seal_takes_the_same_arguments_as_secret() {
    let lines = "DEPLOY_TOKEN @deploy.example.com\nAWS_SECRET_ACCESS_KEY visible\nGH_TOKEN\n";
    let as_secrets = secrets_of(
        &lines
            .replace("DEPLOY", "SECRET DEPLOY")
            .replace("AWS", "SECRET AWS")
            .replace("GH_", "SECRET GH_"),
    );
    let as_seals = secrets_of(
        &lines
            .replace("DEPLOY", "SEAL DEPLOY")
            .replace("AWS", "SEAL AWS")
            .replace("GH_", "SEAL GH_"),
    );
    assert!(as_seals.secrets.is_empty());
    assert_eq!(as_seals.seals, as_secrets.secrets);
    assert_eq!(as_seals.seals.len(), 3);
    let secret = error_of("SECRET STRIPE_API_KEY\n");
    let seal = error_of("SEAL STRIPE_API_KEY\n");
    assert_eq!(seal.message, secret.message.replace("`SECRET`", "`SEAL`"));
}

// spec(ENV): A name can appear on only one `ENV`, `SECRET`, or `SEAL` line.
#[test]
fn a_name_on_more_than_one_line_is_an_error() {
    for what in ["SECRET", "SEAL"] {
        for (lines, expected) in [
            (
                "{w} TOKEN @a.example.com\n{w} TOKEN visible\nNETWORK +\n",
                vec![3],
            ),
            ("{w} TOKEN visible\n{w} TOKEN visible\n", vec![3]),
            (
                "{w} TOKEN @a.example.com\n{w} TOKEN @b.example.com\n{w} TOKEN visible\n\
                 NETWORK +\n",
                vec![3, 4],
            ),
        ] {
            let lines = lines.replace("{w}", what);
            let errors = errors_after_agent(&lines);
            assert_eq!(lines_of(&errors), expected, "{lines:?}: {errors:?}");
            for error in &errors {
                for word in ["`TOKEN`", "line 2", what] {
                    assert!(error.message.contains(word), "{lines:?}: {errors:?}");
                }
            }
        }
    }
}

// spec(ENV): A name can appear on only one `ENV`, `SECRET`, or `SEAL` line.
#[test]
fn a_name_cannot_be_both_a_secret_and_a_seal() {
    for lines in [
        "SECRET TOKEN visible\nSEAL TOKEN visible\n",
        "SEAL TOKEN visible\nSECRET TOKEN visible\n",
    ] {
        let errors = errors_after_agent(lines);
        assert_eq!(lines_of(&errors), [3], "{lines:?}: {errors:?}");
        assert!(errors[0].message.contains("`TOKEN`"), "{errors:?}");
    }
}

// spec(AUTH): `AUTH` chooses how the harness signs in.
#[test]
fn auth_reads_its_method() {
    for (word, expected) in [
        ("login", Auth::Login),
        ("key", Auth::Key),
        ("token", Auth::Token),
    ] {
        assert_eq!(
            secrets_of(&format!("AUTH {word}\n")).auth,
            Some(expected),
            "{word}"
        );
    }
    assert_eq!(secrets_of("").auth, None);
}

#[test]
fn any_other_auth_method_is_an_error() {
    for line in ["AUTH\n", "AUTH Login\n", "AUTH oauth\n", "AUTH key token\n"] {
        let error = error_of(line);
        assert!(error.message.contains("`AUTH`"), "{line:?}: {error:?}");
    }
    let message = error_of("AUTH oauth\n").message;
    for word in ["`login`", "`key`", "`token`", "`oauth`"] {
        assert!(message.contains(word), "{message}");
    }
}

// spec(AUTH under Claude Code): With any harness but Claude Code, it is a build error.
#[test]
fn auth_token_needs_claude_code() {
    for source in [
        "AGENT codex\nAUTH token\n",
        "AGENT antigravity\nAUTH token\n",
        "AGENT opencode\nAUTH token\n",
    ] {
        let errors = errors(source);
        assert_eq!(lines_of(&errors), [2], "{source:?}: {errors:?}");
        assert!(
            errors[0].message.contains("`token`"),
            "{source:?}: {errors:?}"
        );
    }
    for source in [
        "AGENT codex\nAUTH key\n",
        "AGENT codex\nAUTH login\n",
        "AGENT antigravity\nAUTH key\n",
        "AGENT antigravity\nAUTH login\n",
        "AGENT claude:2.1\nAUTH token\n",
    ] {
        assert!(parse(source).is_ok(), "{source:?}");
    }
}

#[test]
fn one_bad_instruction_does_not_hide_the_next() {
    let errors = errors_after_agent(
        "ENV KEY\nSECRET STRIPE_API_KEY\nENV OK ${BAD\nSEAL\nAUTH oauth\nENV FINE yes\n",
    );
    assert_eq!(lines_of(&errors), [2, 3, 4, 5, 6], "{errors:?}");
}

/// Asserts that `lines` fail on line 2 alone, once for each of `hosts`, and
/// that each error names its host and its secret.
fn assert_denied(lines: &str, name: &str, hosts: &[&str]) {
    let errors = errors_after_agent(lines);
    assert_eq!(
        lines_of(&errors),
        vec![2; hosts.len()],
        "{lines:?}: {errors:?}"
    );
    for (error, host) in errors.iter().zip(hosts) {
        assert!(error.message.contains(&format!("`{host}`")), "{error:?}");
        assert!(error.message.contains(&format!("`{name}`")), "{error:?}");
        assert!(error.message.contains("NETWORK"), "{error:?}");
    }
}

/// Asserts that `lines` parse, and that `Secrets::read` accepts them.
fn assert_allowed(lines: &str) {
    let instructions = parse(&format!("AGENT claude\n{lines}"))
        .unwrap_or_else(|errors| panic!("{lines:?}: {errors:?}"));
    Secrets::read(&instructions).unwrap_or_else(|errors| panic!("{lines:?}: {errors:?}"));
}

// spec(SECRET): A bound host that `NETWORK` denies is an error.
#[test]
fn a_bound_host_that_a_deny_rule_denies_is_an_error() {
    for (lines, name, hosts) in [
        (
            "SECRET STRIPE_API_KEY @api.stripe.com\nNETWORK +\nNETWORK -api.stripe.com\n",
            "STRIPE_API_KEY",
            &["api.stripe.com"][..],
        ),
        (
            "SECRET STRIPE_API_KEY @api.stripe.com\nNETWORK +\nNETWORK -stripe.com\n",
            "STRIPE_API_KEY",
            &["api.stripe.com"],
        ),
        (
            "SECRET T @a.example.com @b.example.com\nNETWORK +\nNETWORK -example.com\n",
            "T",
            &["a.example.com", "b.example.com"],
        ),
        (
            "SECRET T @API.Example.com\nNETWORK +\nNETWORK -api.example.com\n",
            "T",
            &["API.Example.com"],
        ),
        (
            "SEAL DEPLOY @deploy.example.com\nNETWORK +\nNETWORK -deploy.example.com\n",
            "DEPLOY",
            &["deploy.example.com"],
        ),
        (
            "SECRET GITHUB_TOKEN\nNETWORK +\nNETWORK -api.github.com\n",
            "GITHUB_TOKEN",
            &["api.github.com"],
        ),
        (
            "SECRET T @a.com\nNETWORK +\nNETWORK +a.com\nNETWORK -a.com\n",
            "T",
            &["a.com"],
        ),
        (
            "SECRET T @a.com visible\nNETWORK +\nNETWORK -a.com\n",
            "T",
            &["a.com"],
        ),
        (
            "SECRET T @a.com\nNETWORK +\nNETWORK +a.com\nNETWORK -0.0.0.0/0\nNETWORK -[::]/0\n",
            "T",
            &["a.com"],
        ),
        (
            "SECRET T @a.com\nNETWORK +\nNETWORK -0.0.0.0/1\nNETWORK -128.0.0.0/1\nNETWORK -[::]/0\n",
            "T",
            &["a.com"],
        ),
        (
            "SECRET T @a.com\nNETWORK +\nNETWORK +a.com\nNETWORK -0.0.0.0/0\nNETWORK -[::]/0\nNETWORK +127.0.0.1\n",
            "T",
            &["a.com"],
        ),
        (
            "SECRET T @host.ap.internal\nNETWORK +\n",
            "T",
            &["host.ap.internal"],
        ),
        (
            "SECRET T @host.ap.internal\nNETWORK +\nNETWORK +host.ap.internal\nNETWORK -0.0.0.0/0\nNETWORK -[::]/0\n",
            "T",
            &["host.ap.internal"],
        ),
        (
            "SECRET T @a.com\nNETWORK -\nNETWORK +10.0.0.0/8\nNETWORK -a.com\n",
            "T",
            &["a.com"],
        ),
    ] {
        assert_denied(lines, name, hosts);
    }
}

// spec(SECRET): A bound host that `NETWORK` denies is an error.
#[test]
fn a_bound_host_that_the_closed_default_denies_is_an_error() {
    for (lines, name, hosts) in [
        (
            "SECRET STRIPE_API_KEY @api.stripe.com\nNETWORK -\n",
            "STRIPE_API_KEY",
            &["api.stripe.com"][..],
        ),
        (
            "SECRET GITHUB_TOKEN\nNETWORK -\n",
            "GITHUB_TOKEN",
            &["github.com", "api.github.com"],
        ),
        (
            "SEAL T @a.com\nNETWORK no\nNETWORK +b.com\n",
            "T",
            &["a.com"],
        ),
        (
            "SECRET T @api.a.com\nNETWORK -\nNETWORK +b.api.a.com\n",
            "T",
            &["api.a.com"],
        ),
        (
            "SECRET T @a.com\nNETWORK -\nNETWORK +https://a.com.evil.net/\n",
            "T",
            &["a.com"],
        ),
        (
            "SECRET T @a.com\nNETWORK -\nNETWORK +https://a.com/a\nNETWORK -https://a.com/%61\n",
            "T",
            &["a.com"],
        ),
        (
            "SECRET T @api.a.com\nNETWORK -\nNETWORK +10.0.0.0/8\n",
            "T",
            &["api.a.com"],
        ),
        // Without a bare rule, the default is `-`.
        (
            "SECRET STRIPE_API_KEY @api.stripe.com\n",
            "STRIPE_API_KEY",
            &["api.stripe.com"],
        ),
        ("SEAL T @a.com\nNETWORK +b.com\n", "T", &["a.com"]),
    ] {
        assert_denied(lines, name, hosts);
    }
}

#[test]
fn a_bound_host_that_some_request_reaches_is_allowed() {
    for lines in [
        "SECRET T @api.a.com\nNETWORK +\n",
        "SECRET T @api.a.com\nNETWORK -\nNETWORK +a.com\n",
        "SECRET T @api.a.com\nNETWORK +a.com\n",
        "SECRET T @api.a.com\nNETWORK -\nNETWORK +api.a.com:443\n",
        "SECRET T @api.a.com\nNETWORK -\nNETWORK +https://api.a.com/v1\n",
        "SECRET T @api.a.com\nNETWORK +\nNETWORK -a.com\nNETWORK +api.a.com\n",
        "SECRET T @api.a.com\nNETWORK +\nNETWORK -api.a.com\nNETWORK +https://api.a.com/v1\n",
        "SECRET T @api.a.com\nNETWORK +\nNETWORK -api.a.com:443\n",
        "SECRET T @api.a.com\nNETWORK +\nNETWORK -https://api.a.com/\n",
        "SECRET T @api.a.com\nNETWORK +\nNETWORK -https://api.a.com/v1\n",
        "SECRET T @api.a.com\nNETWORK +\nNETWORK -other.com\nNETWORK -10.0.0.0/8\n",
        "SECRET T @a.com\nNETWORK +\nNETWORK +a.com\nNETWORK -0.0.0.0/0\n",
        "SECRET T @a.com\nNETWORK +\nNETWORK -0.0.0.0/0\nNETWORK -[::]/0\nNETWORK +10.1.2.3\n",
        "SECRET T @a.com\nNETWORK +\nNETWORK -0.0.0.0/0:443\nNETWORK -[::]/0:443\n",
        "SECRET T @a.com\nNETWORK +\nNETWORK -0.0.0.0/1\nNETWORK -[::]/0\n",
        "SECRET T @a.com\nNETWORK -\nNETWORK +a.com:443\nNETWORK -0.0.0.0/0:443\n\
         NETWORK -[::]/0:443\nNETWORK +10.0.0.1:22\n",
        "SECRET T @host.ap.internal\nNETWORK +\nNETWORK +host.ap.internal\n",
        "SECRET T @host.ap.internal\nNETWORK +\nNETWORK +host.ap.internal\nNETWORK -0.0.0.0/0\n",
        "SECRET T @HOST.ap.internal\nNETWORK -\nNETWORK +host.ap.internal:8080\n",
        "SECRET GITHUB_TOKEN\nNETWORK -\nNETWORK +github.com\n",
        "SECRET T visible\nNETWORK -\n",
    ] {
        assert_allowed(lines);
    }
}

#[test]
fn a_denied_bound_host_fails_secrets_read_too() {
    let instructions = vec![
        agentfile::Instruction {
            line: 1,
            name: "SECRET".to_string(),
            arguments: vec!["T".to_string(), "@a.com".to_string()],
            text: None,
        },
        agentfile::Instruction {
            line: 2,
            name: "NETWORK".to_string(),
            arguments: vec!["-".to_string()],
            text: None,
        },
    ];
    let errors = Secrets::read(&instructions).unwrap_err();
    assert_eq!(lines_of(&errors), [1], "{errors:?}");
}

/// The errors [`reserved`] finds in `lines`, after an `AGENT claude` line,
/// with a made-up adapter's lists.
fn reserved_errors(lines: &str) -> Vec<Error> {
    let instructions = parse(&format!("AGENT claude\n{lines}")).unwrap();
    let lists = Reserved {
        harness: "Harness",
        set: vec!["SET_BY_ADAPTER"],
        sign_in: &["HARNESS_KEY", "HARNESS_TOKEN"],
        key: "HARNESS_KEY",
        hosts: &["api.harness.example"],
        ..Reserved::default()
    };
    reserved(&instructions, &lists)
}

// spec(ENV): An `ENV` value that reads the host variable of a hidden `SECRET` or `SEAL`, or the one that [`AUTH key`](#auth) takes its key from, is an error, as in `ENV TOKEN $GITHUB_TOKEN` with `SECRET GITHUB_TOKEN`, because it would hand the agent the value that the other line hides.
#[test]
fn an_env_value_cannot_read_the_variable_auth_key_reads() {
    for value in [
        "$HARNESS_KEY",
        "${HARNESS_KEY}",
        "${HARNESS_KEY:-none}",
        "\"Bearer $HARNESS_KEY\"",
        "x${HARNESS_KEY}y$HARNESS_KEY",
    ] {
        let env = format!("ENV LEAK {value}");
        for (lines, env_line, auth_line) in [
            (format!("AUTH key\n{env}\n"), 3, 2),
            (format!("{env}\nAUTH key\n"), 2, 3),
        ] {
            let errors = reserved_errors(&lines);
            assert_eq!(lines_of(&errors), [env_line], "{lines:?}: {errors:?}");
            let message = &errors[0].message;
            for named in [
                "`ENV LEAK`",
                "`$HARNESS_KEY`",
                &format!("line {auth_line}"),
                "`AUTH key`",
                "Remove",
            ] {
                assert!(message.contains(named), "{named}: {message}");
            }
        }
    }
    // Another sign-in name, no `AUTH key`, or `\$` reads no hidden key.
    for lines in [
        "AUTH key\nENV LEAK $HARNESS_TOKEN\n",
        "AUTH token\nENV LEAK $HARNESS_KEY\n",
        "ENV LEAK $HARNESS_KEY\n",
        "AUTH key\nENV LEAK \\$HARNESS_KEY\n",
    ] {
        let errors = reserved_errors(lines);
        assert!(errors.is_empty(), "{lines:?}: {errors:?}");
    }
}

#[test]
fn reserved_names_and_hosts_fail_on_their_own_lines() {
    let errors = reserved_errors(
        "ENV SET_BY_ADAPTER 1\n\
         ENV HARNESS_KEY x\n\
         SECRET HARNESS_TOKEN @api.harness.example\n\
         SECRET MINE @other.example @API.Harness.Example\n\
         SECRET THEIRS visible\n\
         NETWORK +\n",
    );
    assert_eq!(lines_of(&errors), [2, 3, 4, 5], "{errors:?}");
    assert!(errors[0].message.contains("`SET_BY_ADAPTER`"), "{errors:?}");
    assert!(errors[1].message.contains("sign in"), "{errors:?}");
    assert!(errors[2].message.contains("sign in"), "{errors:?}");
    assert!(
        errors[3].message.contains("`API.Harness.Example`"),
        "{errors:?}"
    );
}

#[test]
fn a_seal_is_checked_as_a_secret_is() {
    let errors = reserved_errors(
        "SEAL SET_BY_ADAPTER visible\n\
         SEAL HARNESS_TOKEN @example.com\n\
         SEAL MINE @API.Harness.Example\n\
         NETWORK +\n",
    );
    assert_eq!(lines_of(&errors), [2, 3, 4], "{errors:?}");
    assert!(errors[0].message.contains("`SET_BY_ADAPTER`"), "{errors:?}");
    assert!(errors[1].message.contains("sign in"), "{errors:?}");
    for error in &errors[..2] {
        assert!(error.message.contains("`SEAL`"), "{errors:?}");
    }
    assert!(
        errors[2].message.contains("`API.Harness.Example`"),
        "{errors:?}"
    );
}

#[test]
fn a_secret_that_uses_a_set_name_fails() {
    let errors =
        reserved_errors("SECRET SET_BY_ADAPTER visible\nSECRET SET_BY_ADAPTER_2 visible\n");
    assert_eq!(lines_of(&errors), [2], "{errors:?}");
    assert!(errors[0].message.contains("`SET_BY_ADAPTER`"), "{errors:?}");
    assert!(errors[0].message.contains("`SECRET`"), "{errors:?}");
}

#[test]
fn a_name_set_in_the_desktop_tier_fails_only_there() {
    let lists = Reserved {
        harness: "Harness",
        desktop: &["SET_IN_DESKTOP"],
        ..Reserved::default()
    };
    // With no `OS`, the tier is `desktop`.
    for (os, expected) in [
        ("OS desktop", &[4][..]),
        ("", &[4]),
        ("OS standard", &[]),
        ("OS minimal", &[]),
    ] {
        for line in [
            "ENV SET_IN_DESKTOP x",
            "SECRET SET_IN_DESKTOP visible",
            "SEAL SET_IN_DESKTOP visible",
        ] {
            let source = format!("AGENT claude\n{os}\nENV OTHER x\n{line}\n");
            let errors = reserved(&parse(&source).unwrap(), &lists);
            assert_eq!(lines_of(&errors), expected, "{source:?}: {errors:?}");
        }
    }
}

#[test]
fn names_and_hosts_no_list_holds_pass() {
    let errors = reserved_errors(
        "ENV set_by_adapter 1\n\
         ENV OTHER_KEY x\n\
         SECRET MINE @harness.example @sub.api.harness.example\n\
         SEAL SEALED @harness.example\n\
         NETWORK +\n",
    );
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn parse_for_checks_the_agents_own_harness() {
    let adapter = |harness, _: Option<&str>| match harness {
        Harness::Codex => Reserved {
            harness: "Codex",
            set: vec!["KEPT_BY_CODEX"],
            ..Reserved::default()
        },
        _ => Reserved::default(),
    };
    let source = "AGENT codex\nOS minimal\nENV KEPT_BY_CODEX 1\n";
    let errors = parse_for(source, adapter).unwrap_err();
    assert_eq!(lines_of(&errors), [3], "{errors:?}");
    assert!(errors[0].message.contains("for Codex"), "{errors:?}");
    let claude = source.replace("AGENT codex", "AGENT claude");
    let parsed = parse_for(&claude, adapter);
    assert!(parsed.is_ok(), "{parsed:?}");
}

#[test]
fn a_name_every_harness_keeps_needs_no_agent_that_can_be_read() {
    let adapter = |harness: Harness, _: Option<&str>| Reserved {
        harness: harness.name(),
        set: vec![harness.name(), "KEPT_BY_ALL"],
        desktop: &["SET_IN_DESKTOP"],
        ..Reserved::default()
    };
    let every_own_name: String = (Harness::ALL.iter())
        .map(|harness| format!("ENV {} x\n", harness.name()))
        .collect();
    // Each line in place of `AGENT`, which has an error of its own.
    for first in ["AGENT bogus", "AGENT \"codex", "AGENT codex 0.50.0", ""] {
        let source = format!(
            "{first}\nOS desktop\nENV KEPT_BY_ALL x\nSECRET SET_IN_DESKTOP visible\n{every_own_name}"
        );
        let errors = parse_for(&source, adapter).unwrap_err();
        let missing = usize::from(first.is_empty());
        assert_eq!(lines_of(&errors), [1 + missing, 3, 4], "{errors:?}");
        for error in &errors[1..] {
            assert!(error.message.contains("for every harness"), "{error:?}");
        }
    }
}

/// The errors in `lines`, after an `AGENT opencode` line, with an adapter
/// that knows the key of the provider `known` alone.
fn opencode_errors(lines: &str) -> Vec<Error> {
    let adapter = |_, _: Option<&str>| Reserved {
        harness: "OpenCode",
        providers: vec!["known"],
        ..Reserved::default()
    };
    let source = format!("AGENT opencode\nOS minimal\nNETWORK +\n{lines}");
    parse_for(&source, adapter).err().unwrap_or_default()
}

// spec(AUTH under OpenCode): Under OpenCode, `AUTH key` with no `MODEL` is a build error, and the error says that `AUTH key` needs `MODEL` to know the provider.
#[test]
fn auth_key_needs_a_model_where_the_provider_decides_the_key() {
    assert_eq!(
        opencode_errors("AUTH key\n"),
        [Error::new(
            4,
            "`AUTH key` needs `MODEL` under OpenCode, to know the provider whose key it reads"
                .to_string(),
        )]
    );
    for lines in ["AUTH key\nMODEL known/a\n", "AUTH login\n", ""] {
        assert_eq!(opencode_errors(lines), [], "{lines:?}");
    }
}

// spec(AUTH under OpenCode): Under OpenCode, `AUTH key` with a provider outside the table is a build error.
// spec(AUTH under OpenCode): The error says to write a `SECRET` line for the provider's key, bound to its host, and a `NETWORK` rule for that host, in its place.
#[test]
fn auth_key_refuses_a_provider_whose_key_it_does_not_know() {
    let errors = opencode_errors("MODEL other/a/b\nAUTH key\n");
    assert_eq!(lines_of(&errors), [5], "{errors:?}");
    for part in [
        "`other`",
        "`MODEL` on line 4",
        "In its place",
        "`SECRET <name> @<host>`",
        "`NETWORK +<host>`",
    ] {
        assert!(errors[0].message.contains(part), "{part}: {errors:?}");
    }
    assert_eq!(opencode_errors("MODEL other/a\n"), []);
    // A `MODEL` that names no provider has its own error, from `Settings`, so
    // it gets no second one here.
    assert_eq!(opencode_errors("MODEL haiku\nAUTH key\n"), []);
}

// spec(NETWORK): **Harness hosts are never decrypted for a rule.** A rule set that would need it, such as a URL rule for a harness host or `-console.anthropic.com` under `+anthropic.com`, is a build error, because those connections can carry your subscription sign-in.
#[test]
fn a_rule_that_would_decrypt_a_harness_host_fails_on_its_line() {
    for (rules, line, rule) in [
        (
            "NETWORK +https://api.harness.example/v1",
            2,
            "+https://api.harness.example/v1",
        ),
        (
            "NETWORK -http://API.harness.example:8080/",
            2,
            "-http://API.harness.example:8080/",
        ),
        (
            "NETWORK +harness.example\nNETWORK -other.harness.example",
            3,
            "-other.harness.example",
        ),
        // A narrower `+` rule for the harness host doesn't change that a
        // connection to it can carry a request for another name.
        (
            "NETWORK +harness.example\nNETWORK +api.harness.example\nNETWORK -other.harness.example",
            4,
            "-other.harness.example",
        ),
        // A `-` rule on one port makes the proxy decrypt the harness host
        // on that port, where the `+` rule allows it too.
        (
            "NETWORK +harness.example\nNETWORK -other.harness.example:22",
            3,
            "-other.harness.example:22",
        ),
        // A URL rule for the `+` rule's own name is narrower than it.
        (
            "NETWORK +harness.example\nNETWORK -https://harness.example/x",
            3,
            "-https://harness.example/x",
        ),
        (
            "NETWORK -https://other.harness.example/x\nNETWORK +harness.example:443",
            2,
            "-https://other.harness.example/x",
        ),
        // A rule for the `+` rule's own name on one port is narrower than
        // it, where a narrower `+` rule still allows the harness host.
        (
            "NETWORK +harness.example\nNETWORK -harness.example:22\nNETWORK +api.harness.example:22",
            3,
            "-harness.example:22",
        ),
        // A bare `NETWORK` line or another instruction that looks like a
        // rule doesn't shift the line or text reported for a rule after it.
        (
            "NETWORK -\nPOLICY +reviewer\nNETWORK +https://api.harness.example/v1",
            4,
            "+https://api.harness.example/v1",
        ),
    ] {
        let errors = reserved_errors(rules);
        assert_eq!(lines_of(&errors), [line], "{rules}: {errors:?}");
        let message = &errors[0].message;
        assert!(message.contains(&format!("`{rule}`")), "{message}");
        assert!(message.contains("`api.harness.example`"), "{message}");
        assert!(message.contains("Harness's own hosts"), "{message}");
    }
}

// spec(NETWORK): IP rules don't change this, because a build can't know the addresses a harness host's name resolves to.
#[test]
fn ip_rules_dont_stop_a_rule_that_would_decrypt_a_harness_host() {
    for ip in ["NETWORK -0.0.0.0/0\nNETWORK -[::]/0", "NETWORK +10.0.0.0/8"] {
        for (rules, line, rule) in [
            (
                "NETWORK +https://api.harness.example/v1",
                2,
                "+https://api.harness.example/v1",
            ),
            (
                "NETWORK +harness.example\nNETWORK -other.harness.example",
                3,
                "-other.harness.example",
            ),
        ] {
            let errors = reserved_errors(&format!("{rules}\n{ip}"));
            assert_eq!(lines_of(&errors), [line], "{rules} {ip}: {errors:?}");
            let message = &errors[0].message;
            assert!(message.contains(&format!("`{rule}`")), "{message}");
        }
    }
}

// spec(NETWORK): **Harness hosts are never decrypted for a rule.** A rule set that would need it, such as a URL rule for a harness host or `-console.anthropic.com` under `+anthropic.com`, is a build error, because those connections can carry your subscription sign-in.
#[test]
fn rules_that_decrypt_no_harness_host_pass() {
    for rules in [
        "NETWORK +https://harness.example/v1",
        "NETWORK +https://sub.api.harness.example/v1",
        "NETWORK +other.example\nNETWORK -sub.other.example",
        // Decrypting another host while the harness host is allowed doesn't
        // decrypt the harness host.
        "NETWORK +api.harness.example\nNETWORK +other.example\nNETWORK -sub.other.example",
        // The `-` rule decides the harness host, so nothing decrypts it.
        "NETWORK +harness.example\nNETWORK -api.harness.example",
        // Under `NETWORK +`, a `-` rule on its own never decrypts.
        "NETWORK +\nNETWORK -other.harness.example",
        // A broader `-` rule allows nothing to decrypt, even with a
        // narrower `-` rule under it.
        "NETWORK -harness.example\nNETWORK +api.harness.example",
        "NETWORK -harness.example\nNETWORK +api.harness.example\nNETWORK -other.harness.example",
        // Rules for two ports of one name are disjoint, so neither is
        // narrower.
        "NETWORK +api.harness.example:443\nNETWORK -api.harness.example:22",
        // The rules tie, so they deny.
        "NETWORK +harness.example\nNETWORK -harness.example\nNETWORK -other.harness.example",
        // A rule for another name is never narrower, even a URL rule.
        "NETWORK +harness.example\nNETWORK -https://other.example/x",
        // A rule for the `+` rule's own name on every port isn't narrower.
        "NETWORK +harness.example\nNETWORK -harness.example\nNETWORK +api.harness.example",
    ] {
        let errors = reserved_errors(rules);
        assert!(errors.is_empty(), "{rules}: {errors:?}");
    }
}

// spec(NETWORK): The narrower rule is a `-` rule that covers the connection's port: one for a name under the `+` rule's, a URL rule for the `+` rule's own name, or a rule for that name on one port when the `+` rule names no port.
#[test]
fn a_narrower_rule_counts_only_on_the_ports_it_covers() {
    for rules in [
        // The `-` rule denies the harness host on port 22, and the proxy
        // decrypts it on no other port.
        "NETWORK -\nNETWORK +api.harness.example\nNETWORK -api.harness.example:22",
        // The `+` rule allows the harness host only on port 443, which the
        // `-` rule doesn't cover.
        "NETWORK +harness.example:443\nNETWORK -other.harness.example:22",
        "NETWORK +harness.example:443\nNETWORK -http://other.harness.example/x",
        // Another `+` rule allows the harness host on port 22, but not
        // under a `+` rule with a narrower `-` rule there.
        "NETWORK +harness.example:443\nNETWORK -other.harness.example:22\nNETWORK +api.harness.example:22",
    ] {
        let errors = reserved_errors(rules);
        assert!(errors.is_empty(), "{rules}: {errors:?}");
    }
}

/// The errors from `lines` under `AGENT claude`, with Claude Code's hosts
/// as its adapter lists them.
fn claude_errors(lines: &str) -> Vec<Error> {
    let instructions = parse(&format!("AGENT claude\n{lines}")).unwrap();
    let lists = Reserved {
        harness: "Claude Code",
        hosts: &[
            "api.anthropic.com",
            "claude.ai",
            "console.anthropic.com",
            "platform.claude.com",
        ],
        ..Reserved::default()
    };
    reserved(&instructions, &lists)
}

// spec(NETWORK): The narrower rule is a `-` rule that covers the connection's port: one for a name under the `+` rule's, a URL rule for the `+` rule's own name, or a rule for that name on one port when the `+` rule names no port.
#[test]
fn claude_code_hosts_are_decrypted_only_on_the_ports_a_narrower_rule_covers() {
    let errors = claude_errors("NETWORK +api.anthropic.com\nNETWORK -api.anthropic.com:80");
    assert!(errors.is_empty(), "{errors:?}");
    // `+anthropic.com` allows `api.anthropic.com` on every port, so a `-`
    // rule on any port beneath it makes the proxy decrypt it there.
    for port in [443, 80] {
        let rule = format!("-console.anthropic.com:{port}");
        let errors = claude_errors(&format!("NETWORK +anthropic.com\nNETWORK {rule}"));
        assert_eq!(lines_of(&errors), [3], "{rule}: {errors:?}");
        let message = &errors[0].message;
        assert!(message.contains(&format!("`{rule}`")), "{message}");
        assert!(message.contains("`api.anthropic.com`"), "{message}");
    }
}

#[test]
fn a_variable_name_is_a_letter_or_underscore_then_letters_digits_and_underscores() {
    for name in ["A", "_", "a1", "_9", "API_KEY", "x_Y_2"] {
        assert!(is_variable_name(name), "{name:?}");
    }
    for name in ["", "1A", "A-B", "A B", "${A}", "$A", "Ä", "A.B", "A\n"] {
        assert!(!is_variable_name(name), "{name:?}");
    }
}

#[test]
fn env_flag_keys_return_reserved_flag_kind_without_ap_version() {
    for line in [
        "ENV --flag value\n",
        "ENV --flag\n",
        "ENV --\"flag\" value\n",
    ] {
        let error = error_of(line);
        assert_eq!(error.kind, agentfile::ErrorKind::ReservedFlag, "{line:?}");
        assert!(error.may_need_newer(), "{line:?}");
        assert!(
            !error.message.contains("ap "),
            "{line:?}: {}",
            error.message
        );
    }

    // `Secrets::read` preserves `ReservedFlag` as well.
    let direct = vec![agentfile::Instruction {
        line: 2,
        name: "ENV".to_string(),
        arguments: vec!["--flag value".to_string()],
        text: None,
    }];
    let errors = agentfile::Secrets::read(&direct).unwrap_err();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].kind, agentfile::ErrorKind::ReservedFlag);

    // Other `ENV` errors use `ErrorKind::Other`.
    for line in ["ENV\n", "ENV KEY=VAL\n", "ENV KEY\n"] {
        let error = error_of(line);
        assert_eq!(error.kind, agentfile::ErrorKind::Other, "{line:?}");
        assert!(!error.may_need_newer(), "{line:?}");
    }
}
