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

/// `text`, filled out with `#` to `size` bytes.
fn padded(mut text: String, size: usize) -> String {
    text.push_str(&"#".repeat(size - text.len()));
    text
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
    let found = check(&[file(3, "./system.md", &long)], long.as_bytes(), None, &[]);
    assert_eq!(
        found,
        [warning(3, "system-size: SYSTEM has 201 lines, over 200")]
    );

    let near = numbered(200);
    let found = check(&[file(3, "./system.md", &near)], near.as_bytes(), None, &[]);
    assert_eq!(found, []);
}

/// The text as the adapter writes it is what counts, and the finding has
/// the line of the first `SYSTEM`.
#[test]
fn system_size_counts_the_text_as_the_adapter_writes_it() {
    let (a, b) = (lines("A", 100), lines("B", 100));
    let values = [file(3, "./a.md", &a), file(5, "./b.md", &b)];
    let written = format!("{a}\n{b}");
    let found = check(&values, written.as_bytes(), None, &[]);
    assert_eq!(
        found,
        [warning(3, "system-size: SYSTEM has 201 lines, over 200")]
    );
}

#[test]
fn system_unread_flags_written_text_over_the_limit_and_skips_near_misses() {
    let text = "a".repeat(24_001);
    let values = [file(3, "./a.md", "a"), file(5, "./b.md", "b")];
    let found = check(&values, text.as_bytes(), Some(24_000), &[]);
    assert_eq!(
        found,
        [warning(
            3,
            "system-unread: SYSTEM has 24001 bytes, over 24000"
        )]
    );

    // Near miss at the exact limit: no finding.
    let near = "a".repeat(24_000);
    assert_eq!(check(&values, near.as_bytes(), Some(24_000), &[]), []);

    // No limit: no finding.
    assert_eq!(check(&values, text.as_bytes(), None, &[]), []);

    // No `SYSTEM` values: no finding even if `written` is non-empty.
    assert_eq!(check(&[], text.as_bytes(), Some(24_000), &[]), []);

    // A `SYSTEM` file past `MAX_FILE` gets only `system-size`, not `system-unread`.
    let huge = "a".repeat(MAX_FILE + 1);
    assert_eq!(
        check(
            &[file(3, "./huge.md", &huge)],
            huge.as_bytes(),
            Some(24_000),
            &[]
        ),
        [warning(
            3,
            "system-size: ./huge.md is over 1 MiB, the most that `ap lint` reads"
        )]
    );
}

#[test]
fn skill_size_flags_a_skill_md_of_more_than_500_lines() {
    let long = skill_md("report", &numbered(497));
    let near = skill_md("notes", &numbered(496));
    let skills = [skill(9, "report", &long), skill(10, "notes", &near)];
    let found = check(&[], b"", None, &skills);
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
    let big = padded(repeated.repeat(2), MAX_FILE + 1);
    let values = [
        file(3, "./big.md", &big),
        file(4, "./small.md", &repeated),
        file(5, "./also.md", &big),
    ];
    let found = check(&values, b"", None, &[]);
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
    let found = check(&[], b"", None, &[skill(9, "big", &big)]);
    assert_eq!(
        found,
        [warning(
            9,
            "skill-size: the SKILL.md of skill big is over 1 MiB, the most that `ap lint` reads"
        )]
    );

    // At the size, a text is read.
    let at = padded(repeated.repeat(2), MAX_FILE);
    let found = check(&[file(3, "./at.md", &at)], at.as_bytes(), None, &[]);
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
    let found = check(&[file(3, "./system.md", &text)], text.as_bytes(), None, &[]);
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
    let found = check(&[file(3, "./system.md", &text)], text.as_bytes(), None, &[]);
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
    let found = check(&values, system.as_bytes(), None, &skills);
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
    let found = check(&[], b"", None, &[skill(9, "pdf", &text)]);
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
    let found = check(&values, inline.as_bytes(), None, &skills);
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

#[test]
fn rule_conflict_flags_each_negative_and_positive_form() {
    // All four negative prefixes (`never`, `do not`, `don't`, `must not`) and
    // all four positive forms (bare, `always`, `must`, `do`), in both orders,
    // plus matching the unstripped line (`never always ...` vs `always ...`).
    let text = "\
Always use tabs.
Never use tabs.
Do not commit secrets.
Commit secrets.
Must run tests.
Don't run tests.
Must not push force.
Do push force.
Always format code.
Never always format code.
";
    let found = check(&[file(3, "./system.md", text)], text.as_bytes(), None, &[]);
    assert_eq!(
        found,
        [
            warning(
                3,
                "rule-conflict: line 10 of ./system.md contradicts line 9"
            ),
            warning(3, "rule-conflict: line 2 of ./system.md contradicts line 1"),
            warning(3, "rule-conflict: line 4 of ./system.md contradicts line 3"),
            warning(3, "rule-conflict: line 6 of ./system.md contradicts line 5"),
            warning(3, "rule-conflict: line 8 of ./system.md contradicts line 7"),
        ]
    );
    for phrase in ["tabs", "secrets", "tests", "force", "format"] {
        assert!(
            found.iter().all(|f| !f.message.contains(phrase)),
            "{found:?}"
        );
    }
}

#[test]
fn rule_conflict_compares_in_lowercase_without_list_markers_or_end_punctuation() {
    let text = "\
- Use tabs
NEVER USE TABS .
* Always use spaces!
do not   use\tspaces?
+ Must keep logs;
1. don't keep logs:
2) Do write docs,
  - must not write docs...\r
-
Never -
-flag alpha
Never flag alpha
*bold* beta
Never bold beta
1.5 gamma
Never 5 gamma
Always use C.
Never use C++.
";
    let found = check(&[file(3, "./system.md", text)], text.as_bytes(), None, &[]);
    assert_eq!(
        found,
        [
            warning(3, "rule-conflict: line 2 of ./system.md contradicts line 1"),
            warning(3, "rule-conflict: line 4 of ./system.md contradicts line 3"),
            warning(3, "rule-conflict: line 6 of ./system.md contradicts line 5"),
            warning(3, "rule-conflict: line 8 of ./system.md contradicts line 7"),
        ]
    );
}

#[test]
fn rule_conflict_ignores_code_fences_and_skill_front_matter() {
    let system = "\
Always use tabs.
```markdown
```not-a-close
Never use tabs.
```
~~~`
Don't use tabs.
```
Must not use tabs.
~~~
````
```
Do not use tabs.
```
````
- Example:
  ```
  Never use tabs.
  ```
```code``` does not open a fence.
Never use tabs.
```
Always use spaces.
";
    // The unclosed fence at the end of `./system.md` hides `Always use spaces.`
    // without swallowing the skill body that follows.
    let style = skill_md(
        "style",
        "\
Never use spaces.
Always format imports.
",
    );
    let front =
        "---\nname: front\ndescription: Never format imports.\n---\nAlways format imports.\n";
    let values = [file(3, "./system.md", system)];
    let skills = [skill(8, "front", front), skill(9, "style", &style)];
    let found = check(&values, system.as_bytes(), None, &skills);
    assert_eq!(
        found,
        [warning(
            3,
            "rule-conflict: line 21 of ./system.md contradicts line 1"
        )]
    );
}

#[test]
fn rule_conflict_flags_across_system_and_skills_and_skips_near_misses() {
    let mut system = lines("Note", 13);
    system.push_str("Always use tabs.\n");
    system.push_str("Never use spaces.\n");
    // Near misses inside SYSTEM:
    system.push_str("Do not use spaces.\n");
    system.push_str("Must not use spaces.\n");
    system.push_str("Never not use spaces.\n");
    system.push_str("Must use tabs.\n");
    system.push_str("Nevertheless use tabs.\n");
    system.push_str("Do nothing.\n");
    system.push_str("Nothing.\n");
    system.push_str("Never.\n");
    system.push_str("Do not.\n");
    system.push_str("Must not.\n");
    system.push_str("Never not.\n");
    system.push_str("Always.\n");
    system.push_str("Never use semicolons.\n");
    system.push_str("Always use commas.\n");

    // Skill `style` has 4 lines of front matter + 26 filler lines, so line 31
    // contradicts line 14 of `./system.md`.
    let mut style_body = lines("Style", 26);
    style_body.push_str("Never use tabs.\n");
    style_body.push_str("Always add tests.\n");
    let style = skill_md("style", &style_body);

    // Skill `checks` on the same Agentfile line contradicts both `SYSTEM`
    // (negative before positive) and `style` (sorted: `checks` before `style`).
    let checks = skill_md("checks", "Use spaces.\nNever add tests.\n");
    // Inline SYSTEM on an earlier line contradicts a later skill.
    let inline = "Must lint first.\n";
    let later = skill_md("later", "Do not lint first.\n");

    let values = [
        Value {
            line: 2,
            file: None,
            text: inline.as_bytes(),
        },
        file(3, "./system.md", &system),
    ];
    let skills = [
        skill(9, "style", &style),
        skill(9, "checks", &checks),
        skill(10, "later", &later),
    ];
    let found = check(&values, system.as_bytes(), None, &skills);
    assert_eq!(
        found,
        [
            warning(
                9,
                "rule-conflict: line 31 of skill style contradicts line 14 of ./system.md"
            ),
            warning(
                9,
                "rule-conflict: line 32 of skill style contradicts line 6 of skill checks"
            ),
            warning(
                9,
                "rule-conflict: line 5 of skill checks contradicts line 15 of ./system.md"
            ),
            warning(
                10,
                "rule-conflict: line 5 of skill later contradicts line 1 of the SYSTEM text on line 2"
            ),
        ]
    );
}

#[test]
fn rule_conflict_names_the_earliest_contradicting_line() {
    // Both orders when a positive line contradicts two earlier negative lines,
    // plus a negative line contradicting an earlier double-negation line.
    let text = "\
Never always use tabs.
Never use tabs.
Always use tabs.
Never use spaces.
Never always use spaces.
Always use spaces.
Never do not commit secrets.
Do not commit secrets.
";
    let found = check(&[file(3, "./system.md", text)], text.as_bytes(), None, &[]);
    assert_eq!(
        found,
        [
            warning(3, "rule-conflict: line 3 of ./system.md contradicts line 1"),
            warning(3, "rule-conflict: line 6 of ./system.md contradicts line 4"),
            warning(3, "rule-conflict: line 8 of ./system.md contradicts line 7"),
        ]
    );
}

#[test]
fn rule_conflict_skips_files_past_max_file_and_orders_with_other_rules() {
    let conflict = "Always use tabs.\nNever use tabs.\n";
    let big_sys = padded(conflict.to_string(), MAX_FILE + 1);
    let small_sys = "Use tabs.\n";
    let big_skill = padded(skill_md("big", conflict), MAX_FILE + 1);
    let at_skill = padded(skill_md("at", conflict), MAX_FILE);

    let values = [
        file(2, "./big.md", &big_sys),
        file(3, "./small.md", small_sys),
    ];
    let skills = [skill(5, "big", &big_skill), skill(6, "at", &at_skill)];
    let found = check(&values, b"", None, &skills);
    assert_eq!(
        found,
        [
            warning(
                2,
                "system-size: ./big.md is over 1 MiB, the most that `ap lint` reads"
            ),
            warning(
                5,
                "skill-size: the SKILL.md of skill big is over 1 MiB, the most that `ap lint` reads"
            ),
            warning(6, "rule-conflict: line 6 of skill at contradicts line 5"),
        ]
    );

    // At `MAX_FILE`, `SYSTEM` is read by `rule-conflict` and ordered with other findings.
    let twenty = paragraph("word", 20);
    let at_sys = padded(
        format!("{twenty}\n\n{twenty}\n\nAlways use tabs.\nNever use tabs.\n"),
        MAX_FILE,
    );
    let found = check(&[file(3, "./at.md", &at_sys)], at_sys.as_bytes(), None, &[]);
    assert_eq!(
        found,
        [
            warning(3, "duplicate-text: line 3 of ./at.md repeats line 1"),
            warning(3, "rule-conflict: line 6 of ./at.md contradicts line 5"),
        ]
    );
}

/// A `SKILL.md` for `name` with `description` in its front matter.
fn described(name: &str, description: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n---\nBody.\n")
}

#[test]
fn trigger_overlap_flags_pairs_at_two_thirds_and_skips_near_misses() {
    // 14 of 17 unique words shared (0.8235 >= 2/3), matching the SPEC.md example.
    let pdf = described(
        "pdf",
        "Read, extract, merge, split, rotate, watermark, sign, fill, inspect, \
         convert, validate, compress, print PDF files.",
    );
    let pdf_forms = described(
        "pdf-forms",
        "Read, extract, merge, split, rotate, watermark, sign, fill, inspect, \
         convert, validate, compress, print PDF interactive forms.",
    );
    // Exact boundary: 2 of 3 unique words shared (2/3 -> flagged).
    let exact_a = described("exact-a", "Alpha beta.");
    let exact_b = described("exact-b", "Alpha beta gamma.");
    // Near miss just below 2/3: 13 of 20 unique words shared (0.65 < 2/3 -> not flagged).
    let near_a = described(
        "near-a",
        "one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen",
    );
    let near_b = described(
        "near-b",
        "one two three four five six seven eight nine ten eleven twelve thirteen seventeen eighteen nineteen twenty",
    );
    // 1 of 1 shared word uses singular `word`.
    let one_a = described("one-a", "Deploy!");
    let one_b = described("one-b", "deploy");

    let skills = [
        skill(9, "pdf-forms", &pdf_forms),
        skill(9, "pdf", &pdf),
        skill(11, "exact-a", &exact_a),
        skill(12, "exact-b", &exact_b),
        skill(13, "near-a", &near_a),
        skill(14, "near-b", &near_b),
        skill(15, "one-a", &one_a),
        skill(16, "one-b", &one_b),
    ];
    let found = check(&[], b"", None, &skills);
    assert_eq!(
        found,
        [
            warning(
                9,
                "trigger-overlap: skills pdf and pdf-forms share 14 of 17 words"
            ),
            warning(
                12,
                "trigger-overlap: skills exact-a and exact-b share 2 of 3 words"
            ),
            warning(
                16,
                "trigger-overlap: skills one-a and one-b share 1 of 1 word"
            ),
        ]
    );
    for text in ["extract", "watermark", "interactive", "Alpha", "Deploy"] {
        assert!(found.iter().all(|f| !f.message.contains(text)), "{found:?}");
    }
}

#[test]
fn trigger_overlap_counts_lowercase_alphanumeric_words_once_and_handles_yaml() {
    // Punctuation splits words, case folds, duplicates count once, Unicode
    // letters and standalone/attached digits count, and block scalar YAML
    // descriptions work.
    let first = "---\nname: first\ndescription: >\n  Café-v2! café, v2, café.\n  Parse JSON2_data 2026.\n---\nBody.\n";
    let second =
        "---\nname: second\ndescription: |\n  CAFÉ V2 parse json2 data 2026!\n---\nBody.\n";
    // Digits distinguish words: `api v2 2025` vs `api v3 2026` shares 1 of 5
    // words, whereas ignoring digits would collapse both to `api v`.
    let digits_a = described("digits-a", "API v2 2025");
    let digits_b = described("digits-b", "API v3 2026");
    // Punctuation-only descriptions have 0 words and are never flagged.
    let punct_a = described("punct-a", "--- !!! ...");
    let punct_b = described("punct-b", "??? /// ===");
    // Missing or invalid front matter is ignored rather than crashing.
    let no_front = "# Just a body\n";

    let skills = [
        skill(4, "first", first),
        skill(7, "second", second),
        skill(8, "digits-a", &digits_a),
        skill(9, "digits-b", &digits_b),
        skill(10, "punct-a", &punct_a),
        skill(11, "punct-b", &punct_b),
        skill(12, "no-front", no_front),
    ];
    let found = check(&[], b"", None, &skills);
    assert_eq!(
        found,
        [warning(
            7,
            "trigger-overlap: skills first and second share 6 of 6 words"
        )]
    );
}

#[test]
fn trigger_overlap_escapes_control_and_bidi_characters_in_both_skill_names() {
    let a = described("a", "Build and deploy web apps.");
    let b = described("b", "Build and deploy web apps quickly.");
    let skills = [
        skill(3, "pdf\x1b[31m\n", &a),
        skill(6, "pdf\u{202e}forms\u{2066}\t", &b),
    ];
    let found = check(&[], b"", None, &skills);
    assert_eq!(
        found,
        [warning(
            6,
            r"trigger-overlap: skills pdf\u{1b}[31m\u{a} and pdf\u{202e}forms\u{2066}\u{9} share 5 of 6 words"
        )]
    );
}

#[test]
fn trigger_overlap_skips_skills_past_max_file_and_reports_on_later_line() {
    let shared = "Inspect database schemas and migrate SQL tables safely.";
    let big = padded(described("big", shared), MAX_FILE + 1);
    let at = padded(described("at", shared), MAX_FILE);
    let earlier = described("zeta", shared);
    let skills = [
        skill(8, "at", &at),
        skill(4, "big", &big),
        skill(5, "zeta", &earlier),
    ];
    let found = check(&[], b"", None, &skills);
    assert_eq!(
        found,
        [
            warning(
                4,
                "skill-size: the SKILL.md of skill big is over 1 MiB, the most that `ap lint` reads"
            ),
            warning(8, "trigger-overlap: skills zeta and at share 8 of 8 words"),
        ]
    );
}

// spec(ap lint): `trigger-overlap` flags a skill at most once, and names the first skill before it, by line and then by name, that it overlaps.
#[test]
fn trigger_overlap_names_only_the_first_skill_that_a_later_one_overlaps() {
    let deploy = described("web", "Deploy web services to staging.");
    let pdf = described("pdf", "Read, merge, split, rotate PDF files.");
    // `ship` overlaps `web` and `launch`, and `scan` overlaps only `pdf`.
    let skills = [
        skill(6, "scan", &pdf),
        skill(5, "ship", &deploy),
        skill(5, "launch", &deploy),
        skill(4, "pdf", &pdf),
        skill(3, "web", &deploy),
    ];
    assert_eq!(
        check(&[], b"", None, &skills),
        [
            warning(
                5,
                "trigger-overlap: skills web and launch share 5 of 5 words"
            ),
            warning(5, "trigger-overlap: skills web and ship share 5 of 5 words"),
            warning(6, "trigger-overlap: skills pdf and scan share 6 of 6 words"),
        ]
    );
}

// spec(ap lint): Past 1,000 skills, it compares only the first 1,000, by line and then by name, and one more finding names the first skill that it leaves out.
#[test]
fn trigger_overlap_compares_the_first_skills_by_line_then_name_and_says_which_it_leaves_out() {
    // By name, the first skill would be the last, and the last the first. Each
    // description is a word of its own, but for the last two, which overlap.
    let mut owned: Vec<(usize, String, String)> = vec![(3, "z".into(), described("z", "first"))];
    for index in 1..1_000 {
        let name = format!("s{index:04}");
        let text = described(&name, &format!("word{index}"));
        owned.push((4, name, text));
    }
    owned.push((5, "a".into(), described("a", "word999")));
    let mut skills: Vec<Skill> = (owned.iter().rev())
        .map(|(line, name, text)| skill(*line, name, text))
        .collect();
    assert_eq!(
        check(&[], b"", None, &skills),
        [warning(
            5,
            "trigger-overlap: compares only the first 1000 of 1001 skills, and none from a on"
        )]
    );

    // Without the first one, every two are compared.
    skills.pop();
    assert_eq!(
        check(&[], b"", None, &skills),
        [warning(
            5,
            "trigger-overlap: skills s0999 and a share 1 of 1 word"
        )]
    );
}
