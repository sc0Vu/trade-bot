//! Keeps `doc/fault-matrix.md` honest: every test it names must exist.
//!
//! The page maps each fault case (crash before submit, lost reply,
//! duplicate fill, ...) to the tests that pin it per venue. A test renamed
//! or deleted without the page following would leave a claim of coverage
//! with nothing behind it, so this check reads the page and the source
//! tree and fails on any name it can't find as a test function.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// The repository root (this crate lives at `crates/exchange`).
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Every `.rs` file under `dir`, recursively.
fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Names of functions marked `#[test]` or `#[tokio::test]` in `source`:
/// the attribute may sit a few lines above, past doc comments and other
/// attributes (`#[ignore]`).
fn test_fns(source: &str) -> HashSet<String> {
    let lines: Vec<&str> = source.lines().collect();
    let mut found = HashSet::new();
    for (i, line) in lines.iter().enumerate() {
        let t = line.trim_start();
        let Some(rest) = t
            .strip_prefix("async fn ")
            .or_else(|| t.strip_prefix("fn "))
        else {
            continue;
        };
        let name: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        let is_test = lines[..i]
            .iter()
            .rev()
            .map(|l| l.trim())
            .take_while(|l| l.starts_with("#[") || l.starts_with("//"))
            .any(|l| l == "#[test]" || l.starts_with("#[tokio::test"));
        if is_test {
            found.insert(name);
        }
    }
    found
}

/// Backticked snake_case names in the page's table rows: the test names.
fn listed(page: &str) -> Vec<String> {
    page.lines()
        .filter(|l| l.starts_with('|'))
        .flat_map(|l| l.split('`').skip(1).step_by(2))
        .filter(|s| {
            s.contains('_')
                && s.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        })
        .map(str::to_owned)
        .collect()
}

#[test]
fn every_listed_test_exists() {
    let page = std::fs::read_to_string(root().join("doc/fault-matrix.md")).unwrap();
    let names = listed(&page);
    assert!(names.len() >= 40, "only {} names read", names.len());
    let mut files = Vec::new();
    rust_files(&root().join("crates"), &mut files);
    let tests: HashSet<String> = files
        .iter()
        .flat_map(|f| test_fns(&std::fs::read_to_string(f).unwrap()))
        .collect();
    let missing: Vec<&String> = names.iter().filter(|n| !tests.contains(*n)).collect();
    assert!(
        missing.is_empty(),
        "doc/fault-matrix.md names tests that don't exist: {missing:?}"
    );
}

/// The scanner itself: an attributed fn counts (past doc comments and
/// `#[ignore]`), a plain fn or one separated by code doesn't.
#[test]
fn only_test_functions_are_found() {
    let src = "#[test]\nfn plain_test() {}\n\
               /// doc\n#[tokio::test]\n#[ignore = \"net\"]\nasync fn async_test() {}\n\
               fn helper() {}\n#[test]\nlet x = 1;\nfn not_after_code() {}\n";
    let got = test_fns(src);
    let want: HashSet<String> = ["plain_test", "async_test"].map(String::from).into();
    assert_eq!(got, want);
    let page = "| 1 | `a_test`<br>`b_test` (`on_fill`?) `Not_snake` `--flag` |\n`outside_row`\n";
    assert_eq!(listed(page), ["a_test", "b_test", "on_fill"]);
}
