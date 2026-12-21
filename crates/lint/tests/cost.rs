//! Unit tests for `crates/lint`'s context cost table formatting and accounting,
//! from SPEC.md's `ap lint` section.

use lint::cost::{Mode, Row, TOTAL_NOTE, summary_tokens, table};
use lint::{MAX_FILE, tokens};

// spec(ap lint): The table's columns are `START`, `ON USE`, `LINE`, and `WHAT`, in that order.
// spec(ap lint): `START` is what the harness loads when a session begins, and `ON USE` is what it loads only when the agent uses the part.
// spec(ap lint): `LINE` is the line of the part's instruction, or for the `SYSTEM` text, of the first `SYSTEM`, and `WHAT` names the part.
// spec(ap lint): The table has a row for each part that the harness takes, in the order of their lines, then of their names: the `SYSTEM` text, a `PROMPT`, each skill, command, and subagent, and each MCP server.
// spec(ap lint): An MCP server's row counts nothing, and says that its tools aren't counted, because a server lists its tools only when it runs.
// spec(ap lint): After the parts comes a row for the tools of `ap`'s own server.
// spec(ap lint): The last row is the total of `START`.
// spec(ap lint): It says that the counts are estimates, and that they leave out the harness's own prompt and tools.
// spec(ap lint): A cell with nothing to show holds `-`, except in the last row, which holds only the total and its note.
#[test]
fn table_matches_spec_layout_order_and_totals() {
    // Construct sizes that match the SPEC example's exact numbers:
    // SYSTEM = 5210, pdf = 88 / 2140, pdf-forms = 95 / 1730, ap tools = 640.
    let system_text = vec![b's'; 5210 * 4];
    let pdf_desc = "d".repeat(88 * 4 - "pdf: ".len());
    let forms_desc = "f".repeat(95 * 4 - "pdf-forms: ".len());
    let ap_tools = vec![b't'; 640 * 4];

    // Pass rows intentionally out of order to verify line-then-name sorting.
    let rows = vec![
        Row::mcp_server(11, "github"),
        Row::component(
            9,
            "skill",
            "pdf-forms",
            Some(&forms_desc),
            1730 * 4,
            Mode::SummaryAtStart,
        ),
        Row::system(3, &system_text),
        Row::component(
            9,
            "skill",
            "pdf",
            Some(&pdf_desc),
            2140 * 4,
            Mode::SummaryAtStart,
        ),
    ];

    let rendered = table(&rows, Some(&ap_tools));
    let expected = concat!(
        "START  ON USE  LINE  WHAT\n",
        " 5210       -     3  SYSTEM\n",
        "   88    2140     9  skill pdf\n",
        "   95    1730     9  skill pdf-forms\n",
        "    -       -    11  MCP github, tools not counted\n",
        "  640       -     -  ap's own tools\n",
        " 6033                total at start, estimated, without the harness's own prompt and tools\n",
    );
    assert_eq!(rendered, expected);
}

#[test]
fn table_omits_ap_tools_row_when_none_and_supports_all_loading_modes() {
    let rows = vec![
        Row::prompt(4, b"Review this change.\n"),
        Row::component(
            7,
            "command",
            "tools/status",
            Some("Check status"),
            40,
            Mode::OnUse,
        ),
        Row::component(
            7,
            "subagent",
            "tools/reviewer",
            None,
            80,
            Mode::SummaryAtStart,
        ),
        Row::component(8, "skill", "inline", None, 20, Mode::Start),
    ];

    let rendered = table(&rows, None);
    let prompt_tokens = tokens(b"Review this change.\n");
    let subagent_start = summary_tokens("tools/reviewer", None);
    let inline_start = tokens(&[b'x'; 20]);
    let total = prompt_tokens + subagent_start + inline_start;

    assert!(!rendered.contains("ap's own tools"), "{rendered}");
    let expected = format!(
        concat!(
            "START  ON USE  LINE  WHAT\n",
            "{prompt:>5}       -     4  PROMPT\n",
            "    -      10     7  command tools/status\n",
            "{sub:>5}      20     7  subagent tools/reviewer\n",
            "{inl:>5}       -     8  skill inline\n",
            "{total:>5}                {note}\n",
        ),
        prompt = prompt_tokens,
        sub = subagent_start,
        inl = inline_start,
        total = total,
        note = TOTAL_NOTE,
    );
    assert_eq!(rendered, expected);
}

// spec(ap lint): A part with a file past the size that `ap lint` reads has a row that says so, with `-` for its counts.
// spec(ap lint): A source that is not checked has a row that says so, beside its `not checked` warning.
#[test]
fn oversized_and_not_checked_rows_have_dashes_and_add_nothing_to_total() {
    let rows = vec![
        Row::system_over_limit(2),
        Row::prompt_over_limit(3),
        Row::component_over_limit(4, "skill", "big"),
        Row::component_over_limit(5, "command", "tools:big"),
        Row::component_over_limit(6, "subagent", "tools:big"),
        Row::system_not_checked(7),
        Row::prompt_not_checked(8),
        Row::not_checked_source(9, "SKILL", "https://github.com/org/repo@main"),
        Row::not_checked(10, "Agentfile"),
    ];

    let rendered = table(&rows, None);
    let mib = MAX_FILE >> 20;
    let expected = format!(
        concat!(
            "START  ON USE  LINE  WHAT\n",
            "    -       -     2  SYSTEM, over {mib} MiB\n",
            "    -       -     3  PROMPT, over {mib} MiB\n",
            "    -       -     4  skill big, over {mib} MiB\n",
            "    -       -     5  command tools:big, over {mib} MiB\n",
            "    -       -     6  subagent tools:big, over {mib} MiB\n",
            "    -       -     7  SYSTEM, not checked\n",
            "    -       -     8  PROMPT, not checked\n",
            "    -       -     9  SKILL https://github.com/org/repo@main, not checked\n",
            "    -       -    10  Agentfile, not checked\n",
            "    0                {note}\n",
        ),
        mib = mib,
        note = TOTAL_NOTE,
    );
    assert_eq!(rendered, expected);
}

#[test]
fn table_escapes_control_and_bidi_characters_and_widens_columns() {
    let big = vec![b'a'; 123_456 * 4];
    let rows = vec![
        Row::system(10000, &big),
        Row::component(
            10001,
            "command",
            "bad\x1b[31m\u{202e}cmd",
            Some("Desc"),
            200_000 * 4,
            Mode::SummaryAtStart,
        ),
        Row::mcp_server(10002, "srv\n\u{2066}name"),
        Row::not_checked_source(10003, "PLUGIN", "./bad\t\x1bdir"),
    ];
    let rendered = table(&rows, None);
    assert!(
        !rendered.contains('\x1b')
            && !rendered.contains('\u{202e}')
            && !rendered.contains('\u{2066}'),
        "{rendered:?}"
    );
    assert!(
        rendered.contains(r"command bad\u{1b}[31m\u{202e}cmd"),
        "{rendered}"
    );
    assert!(
        rendered.contains(r"MCP srv\u{a}\u{2066}name, tools not counted"),
        "{rendered}"
    );
    assert!(
        rendered.contains(r"PLUGIN ./bad\u{9}\u{1b}dir, not checked"),
        "{rendered}"
    );
    // All rows align on the WHAT column even with 6-digit counts and 5-digit line numbers.
    let lines: Vec<&str> = rendered.lines().collect();
    let what_col = lines[0].find("WHAT").unwrap();
    for line in &lines[1..] {
        assert_eq!(
            line.as_bytes()[what_col - 2..what_col],
            *b"  ",
            "misaligned row: {line:?}"
        );
        assert_ne!(
            line.as_bytes()[what_col],
            b' ',
            "leading space in WHAT column: {line:?}"
        );
    }
}

#[test]
fn empty_table_prints_header_and_zero_total() {
    let rendered = table(&[], None);
    let expected = format!(
        concat!(
            "START  ON USE  LINE  WHAT\n",
            "    0                {note}\n",
        ),
        note = TOTAL_NOTE,
    );
    assert_eq!(rendered, expected);
}
