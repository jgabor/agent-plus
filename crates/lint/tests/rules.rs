//! Each rule of `ap lint`, on a fixture that it flags and a near miss that
//! it doesn't.

use lint::{Finding, MAX_FILE, Skill, Value, check};

/// `count` lines of text, each different, each with a newline.
fn numbered(count: usize) -> String {
    lines("Line", count)
}

/// `count` lines that start with `word`, each different, each with a
/// newline.
fn lines(word: &str, count: usize) -> String {
    (1..=count).map(|n| format!("{word} {n}.\n")).collect()
}

/// A paragraph of `words` words, on one line, each different from the
/// words of every other `seed`.
fn paragraph(seed: &str, words: usize) -> String {
    let words: Vec<String> = (1..=words).map(|n| format!("{seed}{n}")).collect();
    words.join(" ")
}

/// A `SKILL.md` for the skill `name`, with `body` after its front matter,
/// which takes 4 lines.
fn skill_md(name: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: Does {name} things.\n---\n{body}")
}

fn file<'a>(line: usize, file: &'a str, text: &'a str) -> Value<'a> {
    Value {
        line,
        file: Some(file),
        text: text.as_bytes(),
    }
}

fn skill<'a>(line: usize, name: &'a str, text: &'a str) -> Skill<'a> {
    Skill {
        line,
        name,
        text: text.as_bytes(),
    }
}

fn warning(line: usize, message: &str) -> Finding {
    Finding {
        line,
        message: message.to_string(),
    }
}

#[test]
fn system_size_flags_a_system_text_of_more_than_200_lines() {
    let long = numbered(201);
    let found = check(&[file(3, "./system.md", &long)], long.as_bytes(), &[]);
    assert_eq!(
        found,
        [warning(3, "system-size: SYSTEM has 201 lines, over 200")]
    );

    let near = numbered(200);
    let found = check(&[file(3, "./system.md", &near)], near.as_bytes(), &[]);
    assert_eq!(found, []);
}

/// The text as the adapter writes it is what counts, and the finding has
/// the line of the first `SYSTEM`.
#[test]
fn system_size_counts_the_text_as_the_adapter_writes_it() {
    let (a, b) = (lines("A", 100), lines("B", 100));
    let values = [file(3, "./a.md", &a), file(5, "./b.md", &b)];
    let written = format!("{a}\n{b}");
    let found = check(&values, written.as_bytes(), &[]);
    assert_eq!(
        found,
        [warning(3, "system-size: SYSTEM has 201 lines, over 200")]
    );
}

#[test]
fn skill_size_flags_a_skill_md_of_more_than_500_lines() {
    let long = skill_md("report", &numbered(497));
    let near = skill_md("notes", &numbered(496));
    let skills = [skill(9, "report", &long), skill(10, "notes", &near)];
    let found = check(&[], b"", &skills);
    assert_eq!(
        found,
        [warning(
            9,
            "skill-size: skill report has 501 lines, over 500"
        )]
    );
}

/// A text past the size that `ap lint` reads gets one size finding, and no
/// other rule reads it.
#[test]
fn a_text_past_the_size_gets_its_size_finding_and_no_other() {
    let repeated = format!("{}\n\n", paragraph("big", 20));
    let mut big = repeated.repeat(2);
    big.push_str(&"#".repeat(MAX_FILE + 1 - big.len()));
    let values = [
        file(3, "./big.md", &big),
        file(4, "./small.md", &repeated),
        file(5, "./also.md", &big),
    ];
    let found = check(&values, b"", &[]);
    assert_eq!(
        found,
        [
            warning(
                3,
                "system-size: ./also.md is over 1 MiB, the most that `ap lint` reads"
            ),
            warning(
                3,
                "system-size: ./big.md is over 1 MiB, the most that `ap lint` reads"
            ),
        ]
    );

    let big = skill_md("big", &big);
    let found = check(&[], b"", &[skill(9, "big", &big)]);
    assert_eq!(
        found,
        [warning(
            9,
            "skill-size: the SKILL.md of skill big is over 1 MiB, the most that `ap lint` reads"
        )]
    );

    // At the size, a text is read.
    let mut at = repeated.repeat(2);
    at.push_str(&"#".repeat(MAX_FILE - at.len()));
    let found = check(&[file(3, "./at.md", &at)], at.as_bytes(), &[]);
    assert_eq!(
        found,
        [warning(
            3,
            "duplicate-text: line 3 of ./at.md repeats line 1"
        )]
    );
}

#[test]
fn duplicate_text_flags_a_paragraph_of_20_words_twice() {
    let twenty = paragraph("word", 20);
    let nineteen = paragraph("other", 19);
    let text = format!("{twenty}\n\n{nineteen}\n\n{twenty}\n\n{nineteen}\n");
    let found = check(&[file(3, "./system.md", &text)], text.as_bytes(), &[]);
    assert_eq!(
        found,
        [warning(
            3,
            "duplicate-text: line 5 of ./system.md repeats line 1"
        )]
    );
}

/// A paragraph that differs in one word, or that is half of another, isn't
/// the same paragraph.
#[test]
fn duplicate_text_flags_only_the_same_paragraph() {
    let twenty = paragraph("word", 20);
    let changed = twenty.replace("word7", "changed7");
    let longer = format!("{twenty} word21");
    let text = format!("{twenty}\n\n{changed}\n\n{longer}\n");
    let found = check(&[file(3, "./system.md", &text)], text.as_bytes(), &[]);
    assert_eq!(found, []);
}

/// A paragraph is the same however its lines wrap, and whatever whitespace
/// is between its words. The finding has the line of the later place, and
/// names the first, by the lines of its file, in a skill counted from the
/// top of its `SKILL.md`.
#[test]
fn duplicate_text_names_the_first_place_from_the_later_one() {
    let twenty = paragraph("word", 20);
    let wrapped = twenty.replacen(' ', "\n", 3).replacen(' ', "\u{a0}\t", 1);
    let system = format!("Intro.\n\n{wrapped}\n");
    let review = skill_md("review", &format!("# Review\n\n{twenty}\n"));
    let values = [file(3, "./system.md", &system)];
    let skills = [skill(9, "review", &review)];
    let found = check(&values, system.as_bytes(), &skills);
    assert_eq!(
        found,
        [warning(
            9,
            "duplicate-text: line 7 of skill review repeats lines 3 to 6 of ./system.md"
        )]
    );
}

/// A skill's front matter isn't its body, so a description that its body
/// repeats isn't flagged.
#[test]
fn duplicate_text_reads_a_skill_body_and_not_its_front_matter() {
    let twenty = paragraph("word", 20);
    let text = format!("---\nname: pdf\ndescription: {twenty}\n---\n{twenty}\n");
    let found = check(&[], b"", &[skill(9, "pdf", &text)]);
    assert_eq!(found, []);
}

/// Text in the Agentfile is named by its line, and findings come in the
/// order of their lines, then of their messages.
#[test]
fn findings_come_in_the_order_of_their_lines_then_their_messages() {
    let twenty = paragraph("word", 20);
    let inline = format!("{twenty}\n\n{twenty}\n");
    let values = [
        Value {
            line: 2,
            file: None,
            text: inline.as_bytes(),
        },
        file(4, "./more.md", &twenty),
    ];
    let long = skill_md("long", &format!("{twenty}\n\n{}", numbered(500)));
    let skills = [skill(6, "long", &long)];
    let found = check(&values, inline.as_bytes(), &skills);
    assert_eq!(
        found,
        [
            warning(
                2,
                "duplicate-text: line 3 of the SYSTEM text on line 2 repeats line 1"
            ),
            warning(
                4,
                "duplicate-text: line 1 of ./more.md repeats line 1 of the SYSTEM text on line 2"
            ),
            warning(
                6,
                "duplicate-text: line 5 of skill long repeats line 1 of the SYSTEM text on line 2"
            ),
            warning(6, "skill-size: skill long has 506 lines, over 500"),
        ]
    );
}
