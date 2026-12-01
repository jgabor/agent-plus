//! Reads a marketplace manifest's entries, as Claude Code's and Codex's
//! publishers say. The fixtures follow the examples in their documentation.

use extensions::marketplace::{self, Entry, EntryProblem, Error, Format, Problem, Source};
use extensions::mcp::MAX_FILE;

fn read(format: Format, text: &str) -> Result<Vec<Entry>, Error> {
    marketplace::read(format, |path| {
        assert_eq!(path, format.file());
        Ok(text.as_bytes().to_vec())
    })
}

fn entries(format: Format, text: &str) -> Vec<(String, Source)> {
    let read = read(format, text).unwrap_or_else(|error| panic!("{error}"));
    (read.into_iter())
        .map(|entry| (entry.name, entry.source))
        .collect()
}

fn problem(format: Format, text: &str) -> Problem {
    match read(format, text) {
        Err(Error::Invalid { path, problem }) => {
            assert_eq!(path, format.file());
            problem
        }
        other => panic!("{other:?}"),
    }
}

fn path(dir: &str) -> Source {
    Source::Path(dir.to_string())
}

#[test]
fn each_format_has_its_own_file() {
    assert_eq!(Format::ClaudeCode.file(), ".claude-plugin/marketplace.json");
    assert_eq!(Format::Codex.file(), ".agents/plugins/marketplace.json");
}

#[test]
fn a_claude_code_entry_names_a_directory_in_the_marketplace() {
    let text = r#"{
      "name": "my-marketplace",
      "owner": {"name": "Your Name"},
      "metadata": {"pluginRoot": "./plugins"},
      "plugins": [
        {"name": "first", "source": "./plugins/my-first-plugin", "description": "A greeting"},
        {"name": "root", "source": "."},
        {"name": "bare", "source": "formatter"},
        {"name": "hub", "source": {"source": "github", "repo": "your-org/formatter"}},
        {"name": "dots", "source": "./a/./b/"}
      ]
    }"#;
    assert_eq!(
        entries(Format::ClaudeCode, text),
        [
            ("first".to_string(), path("plugins/my-first-plugin")),
            ("root".to_string(), path("")),
            ("bare".to_string(), path("plugins/formatter")),
            ("hub".to_string(), Source::Other("github".to_string())),
            ("dots".to_string(), path("a/b")),
        ]
    );
}

#[test]
fn a_codex_entry_names_a_local_directory() {
    let text = r#"{
      "name": "local-repo",
      "plugins": [
        {
          "name": "my-plugin",
          "source": {"source": "local", "path": "./plugins/my-plugin"},
          "policy": {"installation": "AVAILABLE", "authentication": "ON_INSTALL"},
          "category": "Productivity"
        },
        {"name": "text", "source": "./plugins/text"},
        {"name": "npm", "source": {"source": "npm", "package": "x"}}
      ]
    }"#;
    assert_eq!(
        entries(Format::Codex, text),
        [
            ("my-plugin".to_string(), path("plugins/my-plugin")),
            ("text".to_string(), path("plugins/text")),
            ("npm".to_string(), Source::Other("npm".to_string())),
        ]
    );
}

#[test]
fn a_path_that_leaves_the_marketplace_or_has_no_dot_slash_fails() {
    for (format, source) in [
        (Format::ClaudeCode, r#""./../plugins/x""#),
        (Format::ClaudeCode, r#""plugins/x""#),
        (Format::ClaudeCode, r#""./plugins\\x""#),
        // A bare name needs `metadata.pluginRoot`.
        (Format::ClaudeCode, r#""x""#),
        (Format::Codex, r#"{"source": "local", "path": "x"}"#),
        (
            Format::Codex,
            r#"{"source": "local", "path": "./a/../../x"}"#,
        ),
    ] {
        let text = format!(r#"{{"name": "m", "plugins": [{{"name": "p", "source": {source}}}]}}"#);
        let Problem::Entry(name, EntryProblem::Path(_)) = problem(format, &text) else {
            panic!("{source}");
        };
        assert_eq!(name, "p");
    }
}

#[test]
fn an_entry_that_adds_components_is_not_built_yet() {
    let text = r#"{"name": "m", "plugins": [
      {"name": "p", "source": "./p", "commands": ["./extra/deploy.md"]}
    ]}"#;
    assert_eq!(
        problem(Format::ClaudeCode, text),
        Problem::Entry("p".to_string(), EntryProblem::Component("commands"))
    );
    let message = read(Format::ClaudeCode, text).unwrap_err().to_string();
    assert!(message.contains("`commands`"), "{message}");
    // Codex reads an entry's other keys only for a plugin with no manifest.
    let text = r#"{"name": "m", "plugins": [{"name": "p", "source": "./p", "skills": "./s"}]}"#;
    assert_eq!(entries(Format::Codex, text), [("p".to_string(), path("p"))]);
}

#[test]
fn a_manifest_that_breaks_its_format_fails() {
    let cases = [
        ("[]", Problem::NotObject),
        ("{", Problem::NotJson),
        (r#"{"name": "m"}"#, Problem::Plugins),
        (r#"{"plugins": [3]}"#, Problem::Plugins),
        (r#"{"plugins": [{"source": "./p"}]}"#, Problem::Unnamed(1)),
        (
            r#"{"plugins": [{"name": "p"}]}"#,
            Problem::Entry("p".to_string(), EntryProblem::Source),
        ),
        (
            r#"{"plugins": [{"name": "p", "source": {"repo": "x"}}]}"#,
            Problem::Entry("p".to_string(), EntryProblem::Source),
        ),
        (
            r#"{"plugins": [{"name": "p", "source": "./a", "source": "./b"}]}"#,
            Problem::Repeated("plugins.source".to_string()),
        ),
    ];
    for (text, expected) in cases {
        for format in [Format::ClaudeCode, Format::Codex] {
            assert_eq!(problem(format, text), expected, "{text}");
        }
    }
    let long = format!(r#"{{"plugins": [], "pad": "{}"}}"#, "x".repeat(MAX_FILE));
    assert_eq!(problem(Format::Codex, &long), Problem::TooLong);
}

#[test]
fn a_manifest_that_cant_be_read_names_its_file() {
    let error =
        marketplace::read(Format::Codex, |_| Err(std::io::ErrorKind::NotFound.into())).unwrap_err();
    assert!(
        error
            .to_string()
            .contains(".agents/plugins/marketplace.json"),
        "{error}"
    );
}
