//! The argument rules of an Agentfile line.

use agentfile::{Error, Instruction, Part, Reserved, Secrets, Text, parse, parse_lines};

/// Parses `line` after an `AGENT` line, and returns its arguments.
fn arguments_of(line: &str) -> Vec<String> {
    let instructions = parse(&format!("AGENT claude\n{line}")).unwrap();
    assert_eq!(instructions.len(), 2, "{instructions:?}");
    instructions[1].arguments.clone()
}

/// Parses `line` after an `AGENT` line, and returns its one error.
fn error_of(line: &str) -> Error {
    let mut errors = parse(&format!("AGENT claude\n{line}")).unwrap_err();
    assert_eq!(errors.len(), 1, "{errors:?}");
    errors.remove(0)
}

// spec(Arguments): An unquoted argument that starts with `--` is an error, which keeps flags available to later versions.
#[test]
fn an_unquoted_double_dash_argument_is_an_error() {
    let error = error_of("SHARE --force\n");
    assert_eq!(error.line, 2);
    assert!(error.message.contains("--force"), "{}", error.message);
}

#[test]
fn any_argument_can_be_the_flag() {
    let error = error_of("# comment\n\nSHARE ./out --rw\n");
    assert_eq!(error.line, 4);
    assert!(error.message.contains("--rw"), "{}", error.message);
}

#[test]
fn every_flag_on_a_line_is_an_error() {
    let errors = parse("AGENT claude\nSHARE --a --b --c\n").unwrap_err();
    let found: Vec<_> = errors.iter().map(|e| (e.line, &e.message)).collect();
    assert_eq!(errors.len(), 3, "{errors:?}");
    for (error, flag) in errors.iter().zip(["--a", "--b", "--c"]) {
        assert_eq!(error.line, 2, "{found:?}");
        assert!(error.message.contains(flag), "{found:?}");
    }
}

#[test]
fn an_unclosed_quote_ends_the_line_errors() {
    let errors = parse("AGENT claude\nSHARE --a \"x --b\n").unwrap_err();
    let messages: Vec<_> = errors.iter().map(|e| e.message.as_str()).collect();
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert!(messages[0].contains("--a"), "{messages:?}");
    assert_eq!(messages[1], "a quote is never closed");
}

#[test]
fn an_argument_that_starts_unquoted_and_continues_quoted_is_a_flag() {
    error_of("SHARE --\"force\"\n");
}

#[test]
fn a_quoted_double_dash_is_a_value() {
    assert_eq!(arguments_of("SHARE \"--force\"\n"), ["--force"]);
}

#[test]
fn dashes_later_in_an_argument_are_a_value() {
    assert_eq!(arguments_of("SHARE ./a--b\n"), ["./a--b"]);
}

#[test]
fn one_dash_is_a_value() {
    assert_eq!(arguments_of("NETWORK -github.com\n"), ["-github.com"]);
}

// spec(Arguments): An unquoted argument that starts with `--` is an error, which keeps flags available to later versions.
#[test]
fn no_instruction_takes_a_flag() {
    for definition in agentfile::INSTRUCTIONS {
        let name = definition.name;
        // These take text, which has no arguments.
        if ["SYSTEM", "PROMPT"].contains(&name) {
            continue;
        }
        for flag in ["--force", "--help", "--"] {
            let line = format!("{name} {flag}\n");
            let agent = if name == "AGENT" {
                ""
            } else {
                "AGENT claude\n"
            };
            let errors = parse(&format!("{agent}{line}")).unwrap_err();
            assert_eq!(
                errors[0].kind,
                agentfile::ErrorKind::ReservedFlag,
                "{line}: {errors:?}"
            );
        }
    }
}

// spec(Arguments): Arguments are separated by whitespace.
#[test]
fn whitespace_separates_arguments() {
    for line in [
        "SHARE ./out ~/out rw\n",
        "SHARE   ./out  ~/out    rw  \n",
        "SHARE\t./out\t~/out \t rw\n",
    ] {
        assert_eq!(arguments_of(line), ["./out", "~/out", "rw"], "{line:?}");
    }
}

// spec(Text values): Otherwise, the value is the rest of the line, verbatim, quotes included.
#[test]
fn text_instructions_keep_what_arguments_would_split() {
    // As arguments, the quotes would group a word, and go.
    let typed = "Say \"hello  there\"  twice";
    let literal = Some(Text::Literal(typed.to_string()));
    for name in ["SYSTEM", "PROMPT"] {
        let source = format!("AGENT claude\n{name} {typed}\n");
        let instruction = parse(&source).unwrap().remove(1);
        assert_eq!(instruction.text, literal, "{name}");
        assert_eq!(instruction.arguments, Vec::<String>::new(), "{name}");
    }
    let line = format!("ENV GREETING {typed}\n");
    let source = format!("AGENT claude\n{line}");
    let env = Secrets::read(&parse(&source).unwrap()).unwrap().env;
    assert_eq!(env[0].value, [Part::Literal(typed.to_string())]);
    assert_eq!(arguments_of("SHARE \"./hello  there\"  rw\n").len(), 2);
}

#[test]
fn text_instructions_keep_double_dashes() {
    assert_eq!(
        arguments_of("ENV Run tool --verbose\n"),
        ["Run tool --verbose"]
    );
    for name in ["SYSTEM", "PROMPT", "system"] {
        let source = format!("AGENT claude\n{name} Run tool --verbose\n");
        let text = parse(&source).unwrap().remove(1).text;
        let expected = Text::Literal("Run tool --verbose".to_string());
        assert_eq!(text, Some(expected), "{name}");
    }
}

#[test]
fn comments_and_blank_lines_are_not_instructions() {
    assert_eq!(
        parse("AGENT claude\n  # SHARE --force\n\n   \n")
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn the_instruction_name_is_uppercased() {
    assert_eq!(
        parse("AGENT claude\nshare ./out\n").unwrap()[1..],
        [Instruction {
            line: 2,
            name: "SHARE".to_string(),
            arguments: vec!["./out".to_string()],
            text: None,
        }]
    );
}

// spec(Arguments): Double quotes group characters into one argument.
#[test]
fn quotes_group_characters_into_one_argument() {
    assert_eq!(
        arguments_of("SHARE \"./My Notes\" rw\n"),
        ["./My Notes", "rw"]
    );
}

// spec(Arguments): Inside quotes, `\"` is a quote and `\\` is a backslash.
#[test]
fn inside_quotes_a_backslash_escapes_a_quote_or_a_backslash() {
    assert_eq!(arguments_of(r#"SHARE "a\"b\\c\d""#), [r#"a"b\c\d"#]);
}

#[test]
fn outside_quotes_a_backslash_is_a_backslash() {
    assert_eq!(arguments_of(r"SHARE a\\b"), [r"a\\b"]);
}

#[test]
fn an_unterminated_quote_is_an_error() {
    let error = error_of("SHARE \"./out\n");
    assert_eq!(error.line, 2);
}

#[test]
fn an_error_prints_its_line_and_message() {
    let error = error_of("\nSHARE \"./out\n");
    assert_eq!(error.to_string(), "line 3: a quote is never closed");
    assert_eq!(error.kind, agentfile::ErrorKind::Other);
    assert!(!error.may_need_newer());
}

#[test]
fn unquoted_double_dash_arguments_return_reserved_flag_kind_without_ap_version() {
    let flag = error_of("SHARE --force\n");
    assert_eq!(flag.kind, agentfile::ErrorKind::ReservedFlag);
    assert!(flag.may_need_newer());
    assert!(!flag.message.contains("ap "), "{}", flag.message);

    let mixed = parse("AGENT claude\nSHARE --a \"x --b\n").unwrap_err();
    assert_eq!(mixed.len(), 2, "{mixed:?}");
    assert_eq!(mixed[0].kind, agentfile::ErrorKind::ReservedFlag);
    assert_eq!(mixed[1].kind, agentfile::ErrorKind::Other);
}

#[test]
fn a_line_that_can_not_be_read_keeps_its_name() {
    let (instructions, errors) = parse_lines(
        "AGENT claude\nnope x\nmodel \"opus\nSYSTEM ```\n",
        |_, _| Reserved::default(),
    );
    let lines: Vec<usize> = errors.iter().map(|error| error.line).collect();
    assert_eq!(lines, [2, 3, 4]);
    let kept: Vec<(usize, &str, usize)> = (instructions.iter())
        .map(|it| (it.line, it.name.as_str(), it.arguments.len()))
        .collect();
    assert_eq!(
        kept,
        [
            (1, "AGENT", 1),
            (2, "NOPE", 0),
            (3, "MODEL", 0),
            (4, "SYSTEM", 0)
        ]
    );
}
