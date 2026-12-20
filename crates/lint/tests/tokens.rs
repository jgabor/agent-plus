//! Token count checks for `crates/lint`, including oracle comparisons against
//! `bpe-openai`'s `o200k_base` encoding on the repository's Markdown files and
//! extension fixtures.
//!
//! Its tests read `AGENTS.md`, `HARNESS.md`, `README.md`, `SPEC.md`, `docs/`,
//! `harness/tasks/`, `crates/ap/tests/golden/`, and
//! `crates/extensions/tests/`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use lint::{BYTES_PER_TOKEN, MAX_FILE, tokens};

/// The repository root, two levels above `crates/lint`. Reads
/// `CARGO_MANIFEST_DIR` at run time so the test binary carries no checkout
/// path and its proof result can be reused across worktrees.
fn repo_root() -> PathBuf {
    PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/lint has a parent")
        .parent()
        .expect("crates has a parent")
        .to_path_buf()
}

/// Collects every file with `extension` under `dir`, sorted by relative path.
fn collect(dir: &Path, root: &Path, extension: &str, out: &mut Vec<String>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display()));
    for entry in entries {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            collect(&path, root, extension, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some(extension) {
            let rel = path
                .strip_prefix(root)
                .expect("under repo root")
                .to_string_lossy()
                .into_owned();
            out.push(rel);
        }
    }
}

/// The repository's tracked Markdown files and extension fixtures under
/// `crates/`, paired with whether each is a Markdown file.
fn corpus(root: &Path) -> Vec<(String, bool)> {
    let mut md = Vec::new();
    for top in ["AGENTS.md", "HARNESS.md", "README.md", "SPEC.md"] {
        assert!(root.join(top).is_file(), "missing {top}");
        md.push(top.to_string());
    }
    for dir in ["docs", "harness/tasks", "crates/ap/tests/golden"] {
        collect(&root.join(dir), root, "md", &mut md);
    }
    md.sort();
    md.dedup();

    let mut ext = Vec::new();
    collect(
        &root.join("crates/extensions/tests"),
        root,
        "json",
        &mut ext,
    );
    ext.sort();
    ext.dedup();

    md.into_iter()
        .map(|path| (path, true))
        .chain(ext.into_iter().map(|path| (path, false)))
        .collect()
}

// spec(ap lint): A text's token count is its byte length divided by 4, rounded up.
#[test]
fn tokens_is_byte_length_divided_by_four_rounded_up() {
    assert_eq!(BYTES_PER_TOKEN, 4);
    assert_eq!(tokens(b""), 0);
    assert_eq!(tokens(b"a"), 1);
    assert_eq!(tokens(b"ab"), 1);
    assert_eq!(tokens(b"abc"), 1);
    assert_eq!(tokens(b"abcd"), 1);
    assert_eq!(tokens(b"abcde"), 2);
    assert_eq!(tokens(b"abcdefgh"), 2);
    assert_eq!(tokens(b"abcdefghi"), 3);

    // Byte length, not character count: UTF-8 multi-byte characters and raw
    // non-UTF-8 bytes both count by bytes.
    assert_eq!("é".len(), 2);
    assert_eq!(tokens("é".as_bytes()), 1);
    assert_eq!("🦀".len(), 4);
    assert_eq!(tokens("🦀".as_bytes()), 1);
    assert_eq!("🦀a".len(), 5);
    assert_eq!(tokens("🦀a".as_bytes()), 2);
    assert_eq!("请用简洁".len(), 12);
    assert_eq!(tokens("请用简洁".as_bytes()), 3);
    assert_eq!(tokens(&[0xff; 5]), 2);

    let full = vec![b'x'; MAX_FILE];
    assert_eq!(tokens(&full), MAX_FILE / 4);
    let over = vec![b'x'; MAX_FILE + 1];
    assert_eq!(tokens(&over), MAX_FILE / 4 + 1);
}

// spec(ap lint): Each count is an estimate of the tokens that the Agentfile adds, and the same text gets the same count under every `AGENT` and `MODEL`.
#[test]
fn tokens_estimates_o200k_base_deterministically_across_corpus() {
    let sample = b"Never push directly to main.\nAlways run the checks first.\n";
    let first = tokens(sample);
    assert_eq!(first, tokens(sample));
    assert!(first > 0);

    let root = repo_root();
    let files = corpus(&root);
    let md_count = files.iter().filter(|(_, is_md)| *is_md).count();
    let ext_count = files.iter().filter(|(_, is_md)| !*is_md).count();
    assert!(md_count > 0, "expected Markdown files in corpus");
    assert!(ext_count > 0, "expected extension fixtures in corpus");

    let oracle = bpe_openai::o200k_base();
    let mut total_estimate = 0usize;
    let mut total_oracle = 0usize;

    for (rel, _) in &files {
        let text = fs::read_to_string(root.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"));
        let estimate = tokens(text.as_bytes());
        assert_eq!(
            estimate,
            tokens(text.as_bytes()),
            "{rel}: count must be deterministic"
        );
        let exact = oracle.count(&text);
        total_estimate += estimate;
        total_oracle += exact;

        if exact == 0 {
            assert_eq!(estimate, 0, "{rel}: empty file must estimate 0 tokens");
            continue;
        }
        // Hold every file within a factor of 2 of `o200k_base`.
        assert!(
            exact <= 2 * estimate && estimate <= 2 * exact,
            "{rel}: estimate {estimate} differs from o200k_base {exact} by more than 2x"
        );
    }

    // Hold the aggregate corpus total within a factor of 5/4 ([0.80, 1.25]) of
    // `o200k_base`.
    assert!(
        4 * total_oracle <= 5 * total_estimate && 4 * total_estimate <= 5 * total_oracle,
        "corpus total estimate {total_estimate} differs from o200k_base {total_oracle} by more than 5/4"
    );
}
