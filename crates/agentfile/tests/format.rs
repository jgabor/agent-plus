//! The line rules of an Agentfile, from SPEC.md's Format section.

use agentfile::{Error, Instruction, Phase, Reserved, Text, parse};

fn names(source: &str) -> Vec<(usize, String)> {
    parse(source)
        .unwrap()
        .into_iter()
        .map(|instruction| (instruction.line, instruction.name))
        .collect()
}

fn errors(source: &str) -> Vec<Error> {
    parse(source).unwrap_err()
}

fn lines_of(errors: &[Error]) -> Vec<usize> {
    errors.iter().map(|error| error.line).collect()
}

fn arguments_of(source: &str, line: usize) -> Vec<String> {
    let instructions = parse(source).unwrap();
    let found = instructions.iter().find(|i| i.line == line);
    found
        .expect("no instruction on that line")
        .arguments
        .clone()
}

// spec(Format): Instructions are case-insensitive.
#[test]
fn instruction_names_are_read_in_any_case() {
    let source = "agent claude\nShare ./out\nnEtWoRk +github.com\n";
    assert_eq!(
        names(source),
        [
            (1, "AGENT".to_string()),
            (2, "SHARE".to_string()),
            (3, "NETWORK".to_string()),
        ]
    );
}

#[test]
fn a_repeat_in_another_case_is_still_a_repeat() {
    assert_eq!(lines_of(&errors("AGENT claude\nMODEL a\nmodel b\n")), [3]);
}

// spec(Format): Outside fenced blocks, a `#` starts a comment only as the first non-whitespace character of a line, because prompts, URLs, and paths contain `#`.
#[test]
fn a_line_that_starts_with_a_hash_is_a_comment() {
    let source = "# top\nAGENT claude\n  # indented\n\t# tabbed\n#SHARE --force\n";
    assert_eq!(names(source), [(2, "AGENT".to_string())]);
}

// spec(Format): Outside fenced blocks, a `#` starts a comment only as the first non-whitespace character of a line, because prompts, URLs, and paths contain `#`.
#[test]
fn a_hash_after_the_start_is_part_of_the_argument() {
    let source = "AGENT claude\nSKILL ./a#b # not a comment\nPROMPT fix #12 # now\n";
    assert_eq!(
        arguments_of(source, 2),
        ["./a#b", "#", "not", "a", "comment"]
    );
    let prompt = &parse(source).unwrap()[2];
    assert_eq!(
        prompt.text,
        Some(Text::Literal("fix #12 # now".to_string()))
    );
}

// spec(Format): Blank lines are ignored outside fenced blocks.
#[test]
fn blank_lines_are_ignored() {
    let source = "\n\nAGENT claude\n   \n\t\nOS minimal\n\n";
    assert_eq!(
        names(source),
        [(3, "AGENT".to_string()), (6, "OS".to_string())]
    );
}

// spec(Format): Each instruction occupies one line, unless its text is in a fenced block (see [Text values](#text-values)).
#[test]
fn a_trailing_backslash_does_not_continue_the_line() {
    let source = "AGENT claude\nSHARE ./out \\\nrw\n";
    let errors = errors(source);
    assert_eq!(lines_of(&errors), [3], "{errors:?}");
    assert!(errors[0].message.contains("`rw`"), "{}", errors[0].message);
    assert_eq!(
        arguments_of("AGENT claude\nSHARE ./out \\\n", 2),
        ["./out", "\\"]
    );
}

// spec(AGENT): It must be the first instruction, and it appears exactly once.
#[test]
fn agent_comes_first_and_appears_once() {
    assert_eq!(names("# setup\n\nAGENT claude\n")[0].1, "AGENT");

    let missing = errors("OS minimal\nMODEL a\n");
    assert_eq!(lines_of(&missing), [1], "{missing:?}");
    assert!(
        missing[0].message.contains("AGENT"),
        "{}",
        missing[0].message
    );

    let late = errors("OS minimal\n\nAGENT claude\n");
    assert_eq!(lines_of(&late), [3], "{late:?}");
    assert!(late[0].message.contains("AGENT"), "{}", late[0].message);

    let after_unknown = errors("BOGUS\nAGENT claude\n");
    assert_eq!(lines_of(&after_unknown), [1, 2], "{after_unknown:?}");

    let twice = errors("AGENT claude\nOS minimal\nAGENT codex\n");
    assert_eq!(lines_of(&twice), [3], "{twice:?}");
    assert!(twice[0].message.contains("AGENT"), "{}", twice[0].message);
}

#[test]
fn a_file_with_no_instructions_lacks_agent_on_line_1() {
    for source in ["", "# only a comment\n\n"] {
        let errors = errors(source);
        assert_eq!(lines_of(&errors), [1], "{source:?}: {errors:?}");
        assert!(errors[0].message.contains("AGENT"), "{}", errors[0].message);
    }
}

// spec(Format): Unknown instructions, and a non-repeatable instruction that appears twice, are errors.
#[test]
fn unknown_and_repeated_instructions_are_errors() {
    let unknown = errors("AGENT claude\nFROM ubuntu:24.04\n");
    assert_eq!(lines_of(&unknown), [2], "{unknown:?}");
    assert!(
        unknown[0].message.contains("FROM"),
        "{}",
        unknown[0].message
    );

    let repeated = errors("AGENT claude\nMODEL a\nOS minimal\nMODEL b\n");
    assert_eq!(lines_of(&repeated), [4], "{repeated:?}");
    let message = &repeated[0].message;
    assert!(message.contains("MODEL"), "{message}");
    assert!(message.contains("line 2"), "{message}");
}

#[test]
fn repeatable_instructions_may_appear_many_times() {
    let source = "AGENT claude\nSHARE ./a\nSHARE ./b\nSYSTEM one\nSYSTEM two\n";
    assert_eq!(parse(source).unwrap().len(), 5);
}

#[test]
fn every_instruction_in_the_overview_is_known() {
    for definition in agentfile::INSTRUCTIONS {
        let source = if definition.name == "AGENT" {
            "AGENT claude\n".to_string()
        } else {
            format!("AGENT claude\n{} x\n", definition.name)
        };
        if let Err(errors) = parse(&source) {
            for error in errors {
                assert!(
                    !error.message.contains("unknown instruction"),
                    "{}: {error}",
                    definition.name
                );
            }
        }
    }
}

// spec(Format): Line endings are normalized to LF when the file is read.
#[test]
fn line_endings_are_normalized_to_lf() {
    let lf = "AGENT claude\nSYSTEM be brief\nSHARE \"./My Notes\" rw\n";
    let crlf = lf.replace('\n', "\r\n");
    let cr = lf.replace('\n', "\r");
    assert_eq!(parse(&crlf), parse(lf));
    assert_eq!(parse(&cr), parse(lf));
    let errors = errors("AGENT claude\r\nFROM x\rFROM y\r\n");
    assert_eq!(lines_of(&errors), [2, 3], "{errors:?}");
}

// spec(Format): A byte order mark at the start of the file is ignored.
#[test]
fn a_byte_order_mark_at_the_start_is_ignored() {
    for source in ["AGENT claude\n", "# top\n\nAGENT claude\r\nOS minimal\r\n"] {
        let marked = format!("\u{feff}{source}");
        assert_eq!(parse(&marked), Ok(parse(source).unwrap()), "{source:?}");
    }
    let errors = errors("AGENT claude\n\u{feff}OS minimal\n");
    assert_eq!(lines_of(&errors), [2], "{errors:?}");
}

#[test]
fn every_error_is_reported_with_its_line() {
    let source = "OS minimal\nAGENT claude\nBOGUS\nSHARE \"./out\nOS standard\n";
    let errors = errors(source);
    assert_eq!(lines_of(&errors), [2, 3, 4, 5], "{errors:?}");
}

#[test]
fn errors_come_in_line_order() {
    let errors = errors("OS minimal\nFROM x\n");
    let lines = lines_of(&errors);
    assert!(lines.is_sorted(), "{errors:?}");
    assert_eq!(lines, [1, 2], "{errors:?}");
}

#[test]
fn a_valid_file_returns_each_instruction_with_its_line() {
    let source = "AGENT claude:2.1\n\n# a note\nSHARE ./out rw\nPROMPT go\n";
    assert_eq!(
        parse(source).unwrap(),
        [
            Instruction {
                line: 1,
                name: "AGENT".to_string(),
                arguments: vec!["claude:2.1".to_string()],
                text: None,
            },
            Instruction {
                line: 4,
                name: "SHARE".to_string(),
                arguments: vec!["./out".to_string(), "rw".to_string()],
                text: None,
            },
            Instruction {
                line: 5,
                name: "PROMPT".to_string(),
                arguments: Vec::new(),
                text: Some(Text::Literal("go".to_string())),
            },
        ]
    );
}

/// The Overview table in SPEC.md, as each phase's names that can appear only
/// once, and then those that can repeat.
fn overview_table() -> Vec<(String, Vec<String>, Vec<String>)> {
    let spec = include_str!("../../../SPEC.md");
    let overview = spec.split("\n## Overview\n").nth(1).unwrap();
    let overview = overview.split("\n## ").next().unwrap();
    let names = |cell: &str| -> Vec<String> {
        cell.split(", ")
            .map(|link| link.split('`').nth(1).unwrap().to_string())
            .collect()
    };
    overview
        .lines()
        .filter(|line| line.starts_with('|'))
        .skip(2)
        .map(|row| {
            let cells: Vec<&str> = row.split('|').map(str::trim).collect();
            (cells[1].to_string(), names(cells[2]), names(cells[3]))
        })
        .collect()
}

// spec(Overview): | Build | [`AGENT`](#agent), [`OS`](#os), [`PROMPT`](#prompt), [`MODEL`](#model), [`EFFORT`](#effort), [`MODE`](#mode), [`COMPRESSION`](#compression) | [`SYSTEM`](#system), [`ADD`](#add), [`REPO`](#repo), [`PLUGIN`](#plugin), [`SKILL`](#skill), [`MCP`](#mcp), [`SEAL`](#seal) |
// spec(Overview): | Run | [`AUTH`](#auth), [`WORKDIR`](#workdir) | [`ENV`](#env), [`SECRET`](#secret), [`SHARE`](#share), [`PERSIST`](#persist), [`PERMISSIONS`](#permissions), [`PORT`](#port), [`NETWORK`](#network), [`POLICY`](#policy) |
#[test]
fn the_instruction_table_matches_the_spec_overview() {
    let ours = [("Build", Phase::Build), ("Run", Phase::Run)].map(|(heading, phase)| {
        let names = |repeatable: bool| -> Vec<String> {
            agentfile::INSTRUCTIONS
                .iter()
                .filter(|definition| definition.phase == phase)
                .filter(|definition| definition.repeatable == repeatable)
                .map(|definition| definition.name.to_string())
                .collect()
        };
        (heading.to_string(), names(false), names(true))
    });
    assert_eq!(overview_table(), ours);

    // The parser takes a second line of what the table says is repeatable,
    // and of nothing else.
    let samples = [
        ("AGENT", "claude", "codex"),
        ("OS", "minimal", "standard"),
        ("SYSTEM", "Be brief.", "Be kind."),
        ("PROMPT", "Go.", "Stop."),
        ("MODEL", "opus", "sonnet"),
        ("EFFORT", "high", "low"),
        ("MODE", "full", "read"),
        ("ADD", "./one", "./two"),
        ("REPO", "./one", "./two"),
        ("PLUGIN", "./one", "./two"),
        ("SKILL", "./one", "./two"),
        ("MCP", "./one", "./two"),
        ("COMPRESSION", "3", "4"),
        ("ENV", "ONE 1", "TWO 2"),
        ("SECRET", "ONE visible", "TWO visible"),
        ("SEAL", "ONE visible", "TWO visible"),
        ("AUTH", "login", "key"),
        ("SHARE", "./one", "./two"),
        ("WORKDIR", "~/one", "~/two"),
        ("PERSIST", "sessions", "home"),
        ("PERMISSIONS", "-read:one", "-read:two"),
        ("PORT", "8001", "8002"),
        ("NETWORK", "-", "+one.example.com"),
        ("POLICY", "-", "+one"),
    ];
    assert_eq!(samples.len(), agentfile::INSTRUCTIONS.len());
    for (definition, (sample, first, second)) in agentfile::INSTRUCTIONS.iter().zip(samples) {
        let name = definition.name;
        assert_eq!(name, sample);
        let agent = if name == "AGENT" {
            ""
        } else {
            "AGENT claude\n"
        };
        let once = format!("{agent}{name} {first}\n");
        assert!(parse(&once).is_ok(), "{once}");
        let twice = parse(&format!("{once}{name} {second}\n"));
        if definition.repeatable {
            assert!(twice.is_ok(), "{name}: {twice:?}");
        } else {
            assert!(
                (twice.unwrap_err()[0].message)
                    .starts_with(&format!("`{name}` can appear only once")),
                "{name}"
            );
        }
    }
}

#[test]
fn unknown_instructions_return_structured_kind_without_ap_version() {
    let found = errors("SPEC 2\nAGENT claude\nFUTURE arg\n");
    assert_eq!(found.len(), 3, "{found:?}");
    assert_eq!(found[0].line, 1);
    assert_eq!(found[0].kind, agentfile::ErrorKind::UnknownInstruction);
    assert!(found[0].may_need_newer());
    assert!(!found[0].message.contains("ap "), "{}", found[0].message);

    assert_eq!(found[1].line, 2);
    assert_eq!(found[1].kind, agentfile::ErrorKind::Other);
    assert!(!found[1].may_need_newer());

    assert_eq!(found[2].line, 3);
    assert_eq!(found[2].kind, agentfile::ErrorKind::UnknownInstruction);
    assert!(found[2].may_need_newer());
    assert!(!found[2].message.contains("ap "), "{}", found[2].message);

    // `format` preserves the same structured error kinds.
    let fmt_errors =
        agentfile::format("AGENT claude\nFUTURE arg\n", |_, _| Reserved::default()).unwrap_err();
    assert_eq!(fmt_errors.len(), 1);
    assert_eq!(fmt_errors[0].kind, agentfile::ErrorKind::UnknownInstruction);
}
