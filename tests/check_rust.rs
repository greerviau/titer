mod common;

use common::{Fixture, assert_schema_valid, stdout_json};
use serde_json::Value;

const CARGO_TOML: &str = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";

const LIB_BASE: &str = r#"pub fn clamp(x: i32, _hi: i32) -> i32 {
    x
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_low_values() {
        assert_eq!(clamp(1, 3), 1);
    }

    #[test]
    fn removed_later() {
        assert_eq!(clamp(0, 3), 0);
    }
}
"#;

// Head fixes clamp, adds double, and tests both in the same test module, so on base the
// module does not compile until the test of double is set aside.
const LIB_HEAD: &str = r#"pub fn clamp(x: i32, hi: i32) -> i32 {
    if x > hi {
        return hi;
    }
    x
}

pub fn double(x: i32) -> i32 {
    x * 2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_low_values() {
        assert_eq!(clamp(1, 3), 1);
    }

    #[test]
    fn clamps_high_values() {
        assert_eq!(clamp(5, 3), 3);
    }

    #[test]
    fn doubles() {
        assert_eq!(double(2), 4);
    }
}
"#;

// The import of double does not resolve on base, so setting aside the test that calls
// double must also drop that name from the import.
const API: &str = r#"use demo::{clamp, double};

#[test]
fn clamps_through_the_api() {
    assert_eq!(clamp(9, 3), 3);
}

#[test]
fn doubles_through_the_api() {
    assert_eq!(double(3), 6);
}
"#;

fn repo() -> Fixture {
    let repo = Fixture::new();
    repo.write(
        "titer.toml",
        "[[runner]]\nkind = \"cargo\"\ncommand = [\"cargo\", \"test\"]\n\n[mutate]\nbudget = \"300s\"\n",
    )
    .write(".gitignore", "target\n")
    .write("Cargo.toml", CARGO_TOML)
    .write("src/lib.rs", LIB_BASE);
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write("src/lib.rs", LIB_HEAD)
        .write("tests/api.rs", API);
    repo
}

fn strings(report: &Value, key: &str, fields: &[&str]) -> Vec<String> {
    report[key]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            fields
                .iter()
                .map(|f| match &t[*f] {
                    Value::String(s) => s.clone(),
                    Value::Null => "-".to_string(),
                    other => other.to_string(),
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

#[test]
fn prove_splices_head_tests_into_base_and_sets_aside_tests_that_cannot_compile() {
    let repo = repo();
    let before = repo.checkout_state();

    let output = repo.titer(&["check", "--json", "--only", "prove"]);

    let report = stdout_json(&output);
    assert_schema_valid(&report);
    assert_eq!(output.status.code(), Some(0), "{report:#}");
    assert_eq!(
        strings(&report, "tests", &["id", "head", "verdict"]),
        vec![
            "src/lib.rs::tests::clamps_high_values green assertion",
            "src/lib.rs::tests::doubles green missing_symbol",
            "tests/api.rs::clamps_through_the_api green assertion",
            "tests/api.rs::doubles_through_the_api green missing_symbol",
        ],
        "{report:#}"
    );
    let tests = report["tests"].as_array().unwrap();
    assert!(
        tests[0]["message"].as_str().unwrap().contains("right: 3"),
        "{report:#}"
    );
    assert!(
        tests[1]["message"]
            .as_str()
            .unwrap()
            .contains("cannot find function `double`"),
        "{report:#}"
    );
    assert_eq!(repo.checkout_state(), before);
    assert!(repo.leftover_tmp().is_empty());
}

#[test]
fn mutate_skips_test_code_and_treats_the_compile_error_canary_as_killed() {
    let repo = repo();
    // A target dir in the checkout must not draw the build into the checkout.
    let target = repo.path().join("target");
    let config = format!(
        "[[runner]]\nkind = \"cargo\"\ncommand = [\"cargo\", \"test\"]\nenv = {{ CARGO_TARGET_DIR = \"{}\" }}\n\n[mutate]\nbudget = \"300s\"\n",
        target.display()
    );
    repo.write("titer.toml", &config);
    repo.git(&["commit", "-qam", "target dir"]);
    // Line 22 asserts inside a test; an agent may not mutate test code.
    let mutants = repo.scratch().join("mutants.jsonl");
    std::fs::write(
        &mutants,
        "{\"file\": \"src/lib.rs\", \"line\": 22, \"replacement\": \"        assert_eq!(clamp(5, 3), 4);\"}\n",
    )
    .unwrap();
    let before = repo.checkout_state();

    let output = repo.titer(&[
        "check",
        "--json",
        "--only",
        "mutate",
        "--workers",
        "2",
        "--mutants",
        mutants.to_str().unwrap(),
    ]);

    let report = stdout_json(&output);
    assert_schema_valid(&report);
    assert_eq!(output.status.code(), Some(0), "{report:#}");
    let mut got = strings(
        &report,
        "mutants",
        &["line", "operator", "replacement", "outcome"],
    );
    got.sort();
    assert_eq!(
        got,
        vec![
            "2 negate_if !(x > hi) killed",
            "2 swap_comparison >= survived",
            "9 increment_int 3 killed",
            "9 swap_arithmetic / killed",
        ],
        "{report:#}"
    );
    assert!(
        report["warnings"][0]
            .as_str()
            .unwrap()
            .contains("lines 22-22 of src/lib.rs hold test code"),
        "{report:#}"
    );
    assert!(!target.exists());
    assert_eq!(repo.checkout_state(), before);
}

const LIMITS_BASE: &str = "pub const LIMIT: i32 = 2;\n";
const LIMITS_HEAD: &str = r#"pub const LIMIT: i32 = 3;

#[cfg(test)]
mod tests {
    #[test]
    fn limit_is_positive() {
        assert!(super::LIMIT > 0);
    }
}
"#;
const MAIN_BASE: &str = "const _: () = assert!(demo::LIMIT == 2);\n\nfn main() {}\n";
const MAIN_HEAD: &str = r#"const _: () = assert!(demo::LIMIT == 3);

fn main() {}

#[cfg(test)]
mod tests {
    #[test]
    fn starts() {}
}
"#;

#[test]
fn a_mutant_that_breaks_one_selected_target_has_no_result() {
    let repo = Fixture::new();
    repo.write(
        "titer.toml",
        "[[runner]]\nkind = \"cargo\"\ncommand = [\"cargo\", \"test\"]\n\n[mutate]\nbudget = \"300s\"\n",
    )
    .write(".gitignore", "target\n")
    .write("Cargo.toml", CARGO_TOML)
    .write("src/lib.rs", LIMITS_BASE)
    .write("src/main.rs", MAIN_BASE);
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write("src/lib.rs", LIMITS_HEAD)
        .write("src/main.rs", MAIN_HEAD);

    let output = repo.titer(&["check", "--json", "--only", "mutate", "--workers", "1"]);

    let report = stdout_json(&output);
    assert_schema_valid(&report);
    assert_eq!(
        strings(
            &report,
            "mutants",
            &["file", "line", "replacement", "outcome"]
        ),
        vec!["src/lib.rs 1 4 no_result", "src/main.rs 1 4 no_result",],
        "{report:#}"
    );
}

#[test]
fn scan_reads_tests_inside_rust_source_files() {
    let repo = repo();

    let output = repo.titer(&["check", "--json", "--only", "scan"]);

    let report = stdout_json(&output);
    assert_schema_valid(&report);
    assert_eq!(
        strings(&report, "findings", &["kind", "file", "test"]),
        vec!["test_deleted src/lib.rs tests > removed_later"],
        "{report:#}"
    );
}

const TABLE_BASE: &str = r#"pub fn clamp(x: i32, _hi: i32) -> i32 {
    x
}

#[cfg(test)]
mod tests {
    use super::*;

    const CASES: &[(i32, i32)] = &[
        (1, 1),
    ];

    #[test]
    fn clamps_each_case() {
        for (x, out) in CASES {
            assert_eq!(clamp(*x, 3), *out);
        }
    }

    #[test]
    fn keeps_zero() {
        assert_eq!(clamp(0, 3), 0);
    }
}
"#;

#[test]
fn a_new_row_in_a_test_table_makes_the_test_that_reads_it_changed() {
    let repo = Fixture::new();
    repo.write(
        "titer.toml",
        "[[runner]]\nkind = \"cargo\"\ncommand = [\"cargo\", \"test\"]\n",
    )
    .write(".gitignore", "target\n")
    .write("Cargo.toml", CARGO_TOML)
    .write("src/lib.rs", TABLE_BASE);
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write(
        "src/lib.rs",
        &TABLE_BASE
            .replacen("    x\n}", "    x.min(hi)\n}", 1)
            .replacen("_hi: i32", "hi: i32", 1)
            .replacen("        (1, 1),\n", "        (1, 1),\n        (5, 3),\n", 1),
    );

    let output = repo.titer(&["check", "--json", "--only", "prove"]);

    let report = stdout_json(&output);
    assert_schema_valid(&report);
    assert_eq!(output.status.code(), Some(0), "{report:#}");
    assert_eq!(
        strings(&report, "tests", &["id", "head", "verdict"]),
        vec!["src/lib.rs::tests::clamps_each_case green assertion"],
        "{report:#}"
    );
}

const TABLE_API_BASE: &str = r#"pub fn clamp(x: i32, _hi: i32) -> i32 {
    x
}

#[cfg(test)]
mod tests {
    use super::*;

    const CASES: &[(i32, i32)] = &[
        (1, 1),
    ];

    #[test]
    fn rows() {
        for (x, out) in CASES {
            assert_eq!(*x, *out);
        }
    }
}
"#;

// Head fixes clamp, adds twice, puts a call to twice in the table, and adds a test of
// clamp. On base the table does not compile, which must not stop the test of clamp.
const TABLE_API_HEAD: &str = r#"pub fn clamp(x: i32, hi: i32) -> i32 {
    x.min(hi)
}

pub const fn twice(x: i32) -> i32 {
    x * 2
}

#[cfg(test)]
mod tests {
    use super::*;

    const CASES: &[(i32, i32)] = &[
        (1, 1),
        (twice(1), 2),
    ];

    #[test]
    fn rows() {
        for (x, out) in CASES {
            assert_eq!(*x, *out);
        }
    }

    #[test]
    fn independent() {
        assert_eq!(clamp(5, 3), 3);
    }
}
"#;

#[test]
fn a_table_that_does_not_compile_on_base_sets_aside_only_its_readers() {
    let repo = Fixture::new();
    repo.write(
        "titer.toml",
        "[[runner]]\nkind = \"cargo\"\ncommand = [\"cargo\", \"test\"]\n",
    )
    .write(".gitignore", "target\n")
    .write("Cargo.toml", CARGO_TOML)
    .write("src/lib.rs", TABLE_API_BASE);
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write("src/lib.rs", TABLE_API_HEAD);

    let output = repo.titer(&["check", "--json", "--only", "prove"]);

    let report = stdout_json(&output);
    assert_schema_valid(&report);
    assert_eq!(output.status.code(), Some(0), "{report:#}");
    assert_eq!(
        strings(&report, "tests", &["id", "head", "verdict"]),
        vec![
            "src/lib.rs::tests::rows green missing_symbol",
            "src/lib.rs::tests::independent green assertion",
        ],
        "{report:#}"
    );
    assert!(
        report["tests"][0]["message"]
            .as_str()
            .unwrap()
            .contains("twice"),
        "{report:#}"
    );
}

/// A cargo repo whose base has `base`, on a branch with `head` in its working tree. Both
/// list files and their contents.
fn prove_repo(base: &[(&str, &str)], head: &[(&str, &str)]) -> Fixture {
    let repo = Fixture::new();
    repo.write(
        "titer.toml",
        "[[runner]]\nkind = \"cargo\"\ncommand = [\"cargo\", \"test\"]\n",
    )
    .write(".gitignore", "target\n")
    .write("Cargo.toml", CARGO_TOML);
    for (file, text) in base {
        repo.write(file, text);
    }
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    for (file, text) in head {
        repo.write(file, text);
    }
    repo
}

const ADD_BASE: &str = "pub fn add(x: i32, y: i32) -> i32 {\n    x - y\n}\n";

// On base, `point` does not compile, and neither does anything that calls it.
const ADD_HEAD: &str = r#"pub fn add(x: i32, y: i32) -> i32 {
    x + y
}

pub struct Point {
    pub x: i32,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point() -> Point {
        Point { x: 1 }
    }

    fn point_x() -> i32 {
        point().x
    }

    fn next_x() -> i32 {
        point_x() + 1
    }

    #[test]
    fn adds() {
        assert_eq!(add(2, 3), 5);
    }

    #[test]
    fn makes_a_point() {
        assert_eq!(point_x(), 1);
    }

    #[test]
    fn moves_a_point() {
        assert_eq!(next_x(), 2);
    }
}
"#;

#[test]
fn a_chain_of_helpers_that_does_not_compile_on_base_sets_aside_only_its_readers() {
    let repo = prove_repo(
        &[("src/lib.rs", "pub mod a;\n"), ("src/a.rs", ADD_BASE)],
        &[("src/a.rs", ADD_HEAD)],
    );

    let output = repo.titer(&["check", "--json", "--only", "prove"]);

    let report = stdout_json(&output);
    assert_schema_valid(&report);
    assert_eq!(output.status.code(), Some(0), "{report:#}");
    assert_eq!(
        strings(&report, "tests", &["id", "head", "verdict"]),
        vec![
            "src/a.rs::tests::adds green assertion",
            "src/a.rs::tests::makes_a_point green missing_symbol",
            "src/a.rs::tests::moves_a_point green missing_symbol",
        ],
        "{report:#}"
    );
}

// The test reaches `point` by a module path, which titer does not follow. `ignored` is not
// selected, but it stops the build the same way.
const API_HELPERS: &str = r#"mod helpers {
    pub fn point() -> demo::Point {
        demo::Point { x: 1 }
    }

    pub fn point_x() -> i32 {
        point().x
    }
}

#[test]
fn adds() {
    assert_eq!(demo::add(2, 3), 5);
}

#[test]
fn makes_a_point() {
    assert_eq!(helpers::point_x(), 1);
}

#[test]
#[ignore]
fn ignored() {
    assert_eq!(demo::Point { x: 1 }.x, 1);
}
"#;

const POINT_HEAD: &str = r#"pub fn add(x: i32, y: i32) -> i32 {
    x + y
}

pub struct Point {
    pub x: i32,
}
"#;

#[test]
fn helpers_and_ignored_tests_that_no_selected_test_names_do_not_stop_the_base_build() {
    let repo = prove_repo(
        &[("src/lib.rs", ADD_BASE)],
        &[("src/lib.rs", POINT_HEAD), ("tests/api.rs", API_HELPERS)],
    );

    let output = repo.titer(&["check", "--json", "--only", "prove"]);

    let report = stdout_json(&output);
    assert_schema_valid(&report);
    assert_eq!(output.status.code(), Some(0), "{report:#}");
    assert_eq!(
        strings(&report, "tests", &["id", "head", "verdict"]),
        vec![
            "tests/api.rs::adds green assertion",
            "tests/api.rs::makes_a_point green missing_symbol",
            "tests/api.rs::ignored skipped skipped",
        ],
        "{report:#}"
    );
}

// titer cannot tell which of these tests a glob import of a missing module affects.
const GLOB_HEAD: &str = r#"pub fn double(x: i32) -> i32 {
    x * 2
}

pub mod shapes {
    pub fn sides() -> i32 {
        4
    }
}

#[cfg(test)]
mod tests {
    use super::shapes::*;
    use super::*;

    #[test]
    fn doubles() {
        assert_eq!(double(2), 4);
    }

    #[test]
    fn counts_sides() {
        assert_eq!(sides(), 4);
    }
}
"#;

const ADD_ONLY_HEAD: &str = r#"pub fn add(x: i32, y: i32) -> i32 {
    x + y
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds() {
        assert_eq!(add(2, 3), 5);
    }
}
"#;

#[test]
fn a_test_module_that_does_not_compile_on_base_leaves_other_files_their_verdicts() {
    let repo = prove_repo(
        &[
            ("src/lib.rs", "pub mod a;\npub mod b;\n"),
            ("src/a.rs", ADD_BASE),
            ("src/b.rs", "pub fn double(x: i32) -> i32 {\n    x\n}\n"),
        ],
        &[("src/a.rs", ADD_ONLY_HEAD), ("src/b.rs", GLOB_HEAD)],
    );

    let output = repo.titer(&["check", "--json", "--only", "prove"]);

    let report = stdout_json(&output);
    assert_schema_valid(&report);
    assert_eq!(output.status.code(), Some(0), "{report:#}");
    assert_eq!(
        strings(&report, "tests", &["id", "head", "verdict"]),
        vec![
            "src/a.rs::tests::adds green assertion",
            "src/b.rs::tests::doubles green no_result",
            "src/b.rs::tests::counts_sides green no_result",
        ],
        "{report:#}"
    );
    let message = report["tests"][1]["message"].as_str().unwrap();
    assert!(
        message.contains("the build failed") && message.contains("shapes"),
        "{report:#}"
    );
}

#[test]
fn a_test_in_a_module_file_that_base_lacks_is_a_missing_symbol() {
    let repo = prove_repo(
        &[("src/lib.rs", "pub mod a;\n"), ("src/a.rs", ADD_BASE)],
        &[
            ("src/lib.rs", "pub mod a;\npub mod b;\n"),
            ("src/a.rs", ADD_HEAD),
            (
                "src/b.rs",
                "pub fn double(x: i32) -> i32 {\n    x * 2\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn doubles() {\n        assert_eq!(super::double(3), 6);\n    }\n}\n",
            ),
        ],
    );

    let output = repo.titer(&["check", "--json", "--only", "prove"]);

    let report = stdout_json(&output);
    assert_schema_valid(&report);
    let verdicts = strings(&report, "tests", &["id", "verdict"]);
    assert!(
        verdicts.contains(&"src/a.rs::tests::adds assertion".to_string()),
        "{report:#}"
    );
    let test = report["tests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "src/b.rs::tests::doubles")
        .unwrap_or_else(|| panic!("{report:#}"));
    assert_eq!(test["verdict"], "missing_symbol", "{report:#}");
    assert_eq!(
        test["message"], "src/b.rs does not exist on base",
        "{report:#}"
    );
}

#[test]
fn a_build_error_outside_test_code_gives_every_test_the_compiler_message() {
    let repo = prove_repo(
        &[
            (
                "src/lib.rs",
                "pub mod a;\n\npub fn broken() -> Gone {\n    todo!()\n}\n",
            ),
            ("src/a.rs", ADD_BASE),
        ],
        &[("src/lib.rs", "pub mod a;\n"), ("src/a.rs", ADD_HEAD)],
    );

    let output = repo.titer(&["check", "--json", "--only", "prove"]);

    let report = stdout_json(&output);
    assert_schema_valid(&report);
    assert_eq!(output.status.code(), Some(1), "{report:#}");
    assert_eq!(
        strings(&report, "tests", &["id", "verdict"])[0],
        "src/a.rs::tests::adds no_result",
        "{report:#}"
    );
    let message = report["tests"][0]["message"].as_str().unwrap();
    assert!(
        message.contains("the build failed") && message.contains("`Gone`"),
        "{report:#}"
    );
}

/// The prove tier's id and verdict for each changed test.
fn prove_verdicts(base: &[(&str, &str)], head: &[(&str, &str)]) -> Vec<String> {
    let output = prove_repo(base, head).titer(&["check", "--json", "--only", "prove"]);
    let report = stdout_json(&output);
    assert_schema_valid(&report);
    strings(&report, "tests", &["id", "verdict"])
}

/// The library of `mods` with an API that base lacks.
fn with_new_api(mods: &str) -> String {
    format!(
        "pub type Flag = bool;\npub type Text = str;\npub fn new_api() {{}}\npub fn yes() -> bool {{\n    true\n}}\n\n{mods}"
    )
}

/// `text` with the break of its helpers moved from their bodies to their signatures.
fn broken_in_signature(text: &str) -> String {
    let text = text
        .replace("crate::new_api();", "")
        .replace("-> bool", "-> crate::Flag")
        .replace("-> &str", "-> &crate::Text");
    assert!(text.contains("-> crate::Flag") || text.contains("-> &crate::Text"));
    text
}

/// `text` with its helper `enabled` as a constant that holds a function, which titer can only
/// remove.
fn broken_constant(text: &str) -> String {
    let helper = regex::Regex::new(r"(?s)fn enabled\(\) -> bool \{.*?\n\s*\}").unwrap();
    assert!(helper.is_match(text));
    helper
        .replace(text, "const enabled: fn() -> bool = crate::yes;")
        .into_owned()
}

// Without the tests' own `SIZE`, the name means `super::SIZE`, which exists on base.
#[test]
fn tests_that_capture_a_removed_constant_in_a_format_string_go_with_it() {
    let head = r#"pub const SIZE: usize = 1;

pub const fn sides() -> usize {
    4
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: usize = sides();

    #[test]
    fn plain() {
        assert_eq!(format!("{SIZE}"), "4");
    }

    #[test]
    fn raw() {
        assert_eq!(format!(r"{SIZE:>1}"), "4");
    }

    #[test]
    fn width() {
        assert_eq!(format!("{:SIZE$}", "x"), "x   ");
    }
}
"#;

    assert_eq!(
        prove_verdicts(
            &[("src/lib.rs", "pub const SIZE: usize = 1;\n")],
            &[("src/lib.rs", head)],
        ),
        vec![
            "src/lib.rs::tests::plain missing_symbol",
            "src/lib.rs::tests::raw missing_symbol",
            "src/lib.rs::tests::width missing_symbol",
        ]
    );
}

// Without the trait, the call in `measures` resolves to `str::is_ascii`, and nothing in the
// file names the trait.
#[test]
fn a_test_that_calls_a_method_of_a_missing_trait_is_not_proven() {
    let base = "pub fn value() -> String {\n    \"a\".into()\n}\n";
    let head = format!(
        "{base}{}",
        r#"
pub mod shapes {
    pub struct Point;

    pub trait Measure {
        fn is_ascii(&self) -> bool;
    }

    impl Measure for String {
        fn is_ascii(&self) -> bool {
            false
        }
    }
}
"#
    );
    let api = r#"use demo::shapes::{Measure, Point};

#[test]
fn point() {
    let _ = Point;
}

#[test]
fn measures() {
    assert!(!demo::value().is_ascii());
}
"#;

    assert_eq!(
        prove_verdicts(
            &[("src/lib.rs", base)],
            &[("src/lib.rs", &head), ("tests/api.rs", api)],
        ),
        vec![
            "tests/api.rs::point no_result",
            "tests/api.rs::measures no_result",
        ]
    );
}

// titer leaves out the test code of `src/a.rs`, whose glob import base lacks. Base's own
// `expected` must not stand in for head's: `value` did not change.
#[test]
fn a_test_does_not_run_with_bases_version_of_a_helper_from_a_file_left_out() {
    let a_base = "#[cfg(test)]\npub fn expected() -> i32 {\n    1\n}\n";
    let a_head = r#"pub mod shapes {
    pub struct Point;
}

#[cfg(test)]
pub fn expected() -> i32 {
    4
}

#[cfg(test)]
mod tests {
    use super::shapes::*;

    #[test]
    fn point() {
        let _ = Point;
    }
}
"#;
    let b_base = "pub fn value() -> i32 {\n    4\n}\n";
    let b_head = format!(
        "{b_base}{}",
        r#"
#[cfg(test)]
mod tests {
    #[test]
    fn reads_value() {
        assert_eq!(super::value(), crate::a::expected());
    }
}
"#
    );

    assert_eq!(
        prove_verdicts(
            &[
                ("src/lib.rs", "pub mod a;\npub mod b;\n"),
                ("src/a.rs", a_base),
                ("src/b.rs", b_base),
            ],
            &[("src/a.rs", a_head), ("src/b.rs", &b_head)],
        ),
        vec![
            "src/a.rs::tests::point no_result",
            "src/b.rs::tests::reads_value missing_symbol",
        ]
    );
}

// If titer took away its own `allowed` or `drop`, a type would get the trait's default or no drop at
// all, and the code under test would behave differently with it.
#[test]
fn a_broken_trait_method_is_never_taken_from_the_tests_that_use_its_type() {
    let base = r#"pub trait Policy {
    fn allowed(&self) -> bool {
        false
    }
}

pub fn check(policy: impl Policy) -> bool {
    policy.allowed()
}

pub fn run(f: impl FnOnce()) -> i32 {
    f();
    1
}
"#;
    let head = format!(
        "{base}{}",
        r#"
pub fn enabled() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    static DROPPED: AtomicBool = AtomicBool::new(false);

    struct Fake;

    impl Policy for Fake {
        fn allowed(&self) -> bool {
            enabled()
        }
    }

    struct Guard;

    fn on() -> bool {
        enabled()
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            DROPPED.store(on(), Ordering::SeqCst);
        }
    }

    #[test]
    fn accepts() {
        assert!(check(Fake));
    }

    #[test]
    fn drops() {
        run(|| drop(Guard));
        assert!(DROPPED.load(Ordering::SeqCst));
    }

    #[test]
    fn runs() {
        assert_eq!(run(|| ()), 1);
    }
}
"#
    );

    assert_eq!(
        prove_verdicts(&[("src/lib.rs", base)], &[("src/lib.rs", &head)]),
        vec![
            "src/lib.rs::tests::accepts missing_symbol",
            "src/lib.rs::tests::drops missing_symbol",
            "src/lib.rs::tests::runs passes_on_base",
        ]
    );
}

const GUARD_BASE: &str = r#"use std::sync::atomic::AtomicBool;

pub static DONE: AtomicBool = AtomicBool::new(false);

pub struct Guard;

pub fn guard() -> Guard {
    Guard
}
"#;

// No test names `Guard`, but each one drops it.
const GUARD_TEST: &str = r#"
    #[test]
    fn cleans_up() {
        drop(crate::a::guard());
        assert!(crate::a::DONE.load(std::sync::atomic::Ordering::SeqCst));
    }
"#;

#[test]
fn an_impl_on_a_type_outside_the_test_code_is_never_taken_from_the_remaining_tests() {
    // Without its `drop`, the type would behave differently, so `drop` stays and panics.
    let broken_impl = format!(
        "{GUARD_BASE}{}{GUARD_TEST}}}\n",
        r#"
pub fn enabled() -> bool {
    true
}

#[cfg(test)]
mod tests {
    mod cleanup {
        impl Drop for super::super::Guard {
            fn drop(&mut self) {
                crate::a::DONE.store(crate::a::enabled(), std::sync::atomic::Ordering::SeqCst);
            }
        }
    }
"#
    );
    assert_eq!(
        prove_verdicts(
            &[("src/lib.rs", "pub mod a;\n"), ("src/a.rs", GUARD_BASE)],
            &[("src/a.rs", &broken_impl)],
        ),
        vec!["src/a.rs::tests::cleans_up missing_symbol"]
    );

    // The `impl` compiles, but its file has an error that titer can only leave out whole.
    let broken_file = format!(
        "{GUARD_BASE}{}",
        r#"
pub mod new {
    pub struct Point;
}

#[cfg(test)]
mod tests {
    use super::new::*;

    impl Drop for super::Guard {
        fn drop(&mut self) {
            super::DONE.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[test]
    fn point() {
        let _ = Point;
    }
}
"#
    );
    let other_file = format!("#[cfg(test)]\nmod tests {{{GUARD_TEST}}}\n");
    assert_eq!(
        prove_verdicts(
            &[
                ("src/lib.rs", "pub mod a;\npub mod b;\n"),
                ("src/a.rs", GUARD_BASE),
                ("src/b.rs", "\n"),
            ],
            &[("src/a.rs", &broken_file), ("src/b.rs", &other_file)],
        ),
        vec![
            "src/a.rs::tests::point no_result",
            "src/b.rs::tests::cleans_up no_result",
        ]
    );
}

// Without `support::enabled`, the call in `tests` would silently reach `defaults::enabled`.
#[test]
fn a_helper_that_hides_a_name_of_a_glob_export_is_never_taken_from_other_files() {
    let support = r#"#![cfg(test)]
pub use crate::defaults::*;

pub fn enabled() -> bool {
    crate::new_api();
    true
}
"#;
    let tests = r#"#![cfg(test)]

#[test]
fn is_enabled() {
    assert!(crate::support::enabled());
}
"#;
    let mods = "#[cfg(test)]\nmod defaults;\n#[cfg(test)]\nmod support;\n#[cfg(test)]\nmod uses;\n";

    let head = |support: &str| {
        prove_verdicts(
            &[
                ("src/lib.rs", mods),
                (
                    "src/defaults.rs",
                    "pub fn enabled() -> bool {\n    false\n}\n",
                ),
                ("src/support.rs", "#![cfg(test)]\n"),
                ("src/uses.rs", "#![cfg(test)]\n"),
            ],
            &[
                ("src/lib.rs", &with_new_api(mods)),
                ("src/support.rs", support),
                ("src/uses.rs", tests),
            ],
        )
    };

    for support in [support, &broken_in_signature(support)] {
        assert_eq!(
            head(support),
            vec!["src/uses.rs::is_enabled missing_symbol"]
        );
    }
    assert_eq!(
        head(&broken_constant(support)),
        vec!["src/uses.rs::is_enabled no_result"]
    );
}

// `support` lacks its `drop` on base, and the test in another file uses the type.
#[test]
fn a_broken_impl_is_never_taken_from_tests_in_other_files() {
    let support = r#"#![cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};

pub static DONE: AtomicBool = AtomicBool::new(false);

pub struct Session;

impl Drop for Session {
    fn drop(&mut self) {
        crate::new_api();
        DONE.store(true, Ordering::SeqCst);
    }
}
"#;
    let tests = r#"#![cfg(test)]

#[test]
fn cleans_up() {
    drop(crate::support::Session);
    assert!(crate::support::DONE.load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn starts_dirty() {
    let _ = crate::support::DONE.load(std::sync::atomic::Ordering::SeqCst);
}
"#;
    let mods = "#[cfg(test)]\nmod support;\n#[cfg(test)]\nmod uses;\n";

    assert_eq!(
        prove_verdicts(
            &[
                ("src/lib.rs", mods),
                ("src/support.rs", "#![cfg(test)]\n"),
                ("src/uses.rs", "#![cfg(test)]\n"),
            ],
            &[
                ("src/lib.rs", &with_new_api(mods)),
                ("src/support.rs", support),
                ("src/uses.rs", tests),
            ],
        ),
        vec![
            "src/uses.rs::cleans_up missing_symbol",
            "src/uses.rs::starts_dirty passes_on_base",
        ]
    );
}

// Child modules can use what their parent imports, so `super::enabled` would silently reach
// `defaults::enabled`.
#[test]
fn a_helper_that_hides_an_imported_name_is_never_taken_from_child_modules() {
    let support = r#"#![cfg(test)]
use crate::defaults::*;

mod cases;

fn enabled() -> bool {
    crate::new_api();
    true
}
"#;
    let cases = "#[test]\nfn is_enabled() {\n    assert!(super::enabled());\n}\n";
    let mods = "#[cfg(test)]\nmod defaults;\n#[cfg(test)]\nmod support;\n";
    let base = [
        ("src/lib.rs", mods),
        (
            "src/defaults.rs",
            "pub fn enabled() -> bool {\n    false\n}\n",
        ),
        ("src/support.rs", "#![cfg(test)]\nmod cases;\n"),
        ("src/support/cases.rs", "\n"),
    ];
    let lib = with_new_api(mods);
    let head = |support: &str, cases: &str| {
        prove_verdicts(
            &base,
            &[
                ("src/lib.rs", &lib),
                ("src/support.rs", support),
                ("src/support/cases.rs", cases),
            ],
        )
    };

    for support in [support, &broken_in_signature(support)] {
        assert_eq!(
            head(support, cases),
            vec!["src/support/cases.rs::is_enabled missing_symbol"]
        );
    }
    let support = broken_constant(support);
    assert_eq!(
        head(&support, cases),
        vec!["src/support/cases.rs::is_enabled no_result"]
    );
    // An alias in the same file reaches it too.
    let aliased = support.replace(
        "mod cases;",
        "mod aliased {\n    use super::enabled as active;\n\n    #[test]\n    fn ready() {\n        assert!(active());\n    }\n}",
    );
    assert_eq!(
        head(&aliased, "\n"),
        vec!["src/support.rs::aliased::ready no_result"]
    );
    // No other file mentions the helper, so nothing can reach another item of its name.
    assert_eq!(
        head(
            &support.replace("enabled", "only_here"),
            "#[test]\nfn is_true() {\n    assert!(true);\n}\n"
        ),
        vec!["src/support/cases.rs::is_true passes_on_base"]
    );
}

const NAMED: &str = r#"pub trait Named {
    fn name(&self) -> &str {
        "default"
    }
}
"#;

// Without its own `name`, a call would silently reach the trait's.
#[test]
fn a_broken_method_is_never_taken_from_tests_in_other_files() {
    let support = r#"#![cfg(test)]

pub struct Settings;

impl crate::named::Named for Settings {}

impl Settings {
    pub fn name(&self) -> &str {
        crate::new_api();
        "own"
    }
}
"#;
    let tests = r#"#![cfg(test)]
use crate::named::Named;

#[test]
fn has_its_own_name() {
    assert_eq!(crate::support::Settings.name(), "own");
}
"#;
    let mods = "pub mod named;\n#[cfg(test)]\nmod support;\n#[cfg(test)]\nmod uses;\n";
    let lib = with_new_api(mods);
    let base = [
        ("src/lib.rs", mods),
        ("src/named.rs", NAMED),
        ("src/support.rs", "#![cfg(test)]\n"),
        ("src/uses.rs", "#![cfg(test)]\n"),
    ];
    let head = |support: &str| {
        prove_verdicts(
            &base,
            &[
                ("src/lib.rs", &lib),
                ("src/support.rs", support),
                ("src/uses.rs", tests),
            ],
        )
    };
    for support in [support, &broken_in_signature(support)] {
        assert_eq!(
            head(support),
            vec!["src/uses.rs::has_its_own_name missing_symbol"]
        );
    }

    // A child module can also call a private method, here without naming the type.
    let support = support.replace("pub fn name", "fn name")
        + "\npub fn settings() -> Settings {\n    Settings\n}\n\nmod uses;\n";
    let tests = tests
        .replace("#![cfg(test)]\n", "")
        .replace("crate::support::Settings", "super::settings()");
    assert_eq!(
        prove_verdicts(
            &base,
            &[
                ("src/lib.rs", &lib.replace("#[cfg(test)]\nmod uses;\n", "")),
                ("src/support.rs", &broken_in_signature(&support)),
                ("src/support/uses.rs", &tests),
            ],
        ),
        vec!["src/support/uses.rs::has_its_own_name missing_symbol"]
    );
}

// Another integration test has the same fixture, but cannot use this one.
#[test]
fn a_type_with_a_broken_method_keeps_the_verdicts_of_its_other_methods() {
    let test = |call: &str| {
        format!(
            r#"pub struct Fixture;

impl Fixture {{
    pub fn sum(&self) -> i32 {{
        demo::add(1, 2)
    }}

    pub fn fresh(&self) {{
        {call}
    }}
}}

#[test]
fn adds() {{
    assert_eq!(Fixture.sum(), 3);
}}

#[test]
fn is_fresh() {{
    Fixture.fresh();
}}
"#
        )
    };

    assert_eq!(
        prove_verdicts(
            &[(
                "src/lib.rs",
                "pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n"
            )],
            &[
                (
                    "src/lib.rs",
                    "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\npub fn new_api() {}\n"
                ),
                ("tests/a.rs", &test("demo::new_api();")),
                ("tests/b.rs", &test("")),
            ],
        ),
        vec![
            "tests/a.rs::adds assertion",
            "tests/a.rs::is_fresh missing_symbol",
            "tests/b.rs::adds assertion",
            "tests/b.rs::is_fresh passes_on_base",
        ]
    );
}

#[test]
fn a_helper_that_hides_an_exported_name_is_never_taken_from_its_own_file() {
    let base = "pub mod defaults {\n    pub fn enabled() -> bool {\n        false\n    }\n}\n";
    let tests = r#"
#[cfg(test)]
mod tests {
    mod config {
        pub use crate::defaults::*;

        pub fn enabled() -> bool {
            crate::new_api();
            true
        }
    }

    #[test]
    fn is_enabled() {
        assert!(config::enabled());
    }
}
"#;
    let head = |tests: &str| {
        prove_verdicts(
            &[("src/lib.rs", base)],
            &[("src/lib.rs", &(with_new_api(base) + tests))],
        )
    };

    for tests in [tests, &broken_in_signature(tests)] {
        assert_eq!(
            head(tests),
            vec!["src/lib.rs::tests::is_enabled missing_symbol"]
        );
    }
    assert_eq!(
        head(&broken_constant(tests)),
        vec!["src/lib.rs::tests::is_enabled no_result"]
    );
}

// `other` has a helper of the same name, which stays.
#[test]
fn a_helper_that_hides_an_imported_name_is_told_apart_by_its_module() {
    let other = r#"#![cfg(test)]

mod other {
    use crate::defaults::*;

    fn enabled() -> bool {
        true
    }

    mod cases;
}
"#;
    let own = r#"
mod own {
    use crate::defaults::*;

    fn enabled() -> bool {
        crate::new_api();
        true
    }

    mod cases;
}
"#;
    let cases = "#[test]\nfn is_enabled() {\n    assert!(super::enabled());\n}\n";
    let mods = "#[cfg(test)]\nmod defaults;\n#[cfg(test)]\nmod support;\n";

    let head = |own: &str| {
        prove_verdicts(
            &[
                ("src/lib.rs", mods),
                (
                    "src/defaults.rs",
                    "pub fn enabled() -> bool {\n    false\n}\n",
                ),
                ("src/support.rs", "#![cfg(test)]\n"),
            ],
            &[
                ("src/lib.rs", &with_new_api(mods)),
                ("src/support.rs", &format!("{other}{own}")),
                ("src/support/other/cases.rs", cases),
                ("src/support/own/cases.rs", cases),
            ],
        )
    };

    for own in [own, &broken_in_signature(own)] {
        assert_eq!(
            head(own),
            vec![
                "src/support/other/cases.rs::is_enabled passes_on_base",
                "src/support/own/cases.rs::is_enabled missing_symbol",
            ]
        );
    }
    assert_eq!(
        head(&broken_constant(own)),
        vec![
            "src/support/other/cases.rs::is_enabled no_result",
            "src/support/own/cases.rs::is_enabled no_result",
        ]
    );
}

// Each test file has helpers of its own under the same names, and shares `common`.
#[test]
fn a_private_helper_goes_alone_when_only_unrelated_files_use_its_name() {
    let base = "pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n";
    let head = "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\npub fn new_api() {}\n";
    let common = "pub struct Dir;\n\nimpl Dir {\n    pub fn new() -> Dir {\n        Dir\n    }\n}\n\npub fn dir() -> Dir {\n    Dir::new()\n}\n";
    let test = |setup: &str| {
        format!(
            r#"mod common;
use demo::*;

struct Env;

impl Env {{
    fn new() -> Env {{
        {setup}
        Env
    }}
}}

fn setup() {{
    {setup}
}}

#[test]
fn starts() {{
    setup();
    let _ = Env::new();
}}

#[test]
fn adds() {{
    let _ = common::dir();
    assert_eq!(add(1, 2), 3);
}}
"#
        )
    };

    assert_eq!(
        prove_verdicts(
            &[("src/lib.rs", base), ("tests/common/mod.rs", common)],
            &[
                ("src/lib.rs", head),
                ("tests/a.rs", &test("new_api();")),
                ("tests/b.rs", &test("")),
            ],
        ),
        vec![
            "tests/a.rs::starts missing_symbol",
            "tests/a.rs::adds assertion",
            "tests/b.rs::starts passes_on_base",
            "tests/b.rs::adds assertion",
        ]
    );
}

// Most of these reach `ready` without failing by its panic.
#[test]
fn a_test_that_reaches_a_broken_helper_is_missing_a_symbol_whatever_its_result() {
    let base = "pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n";
    let head = "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\npub fn new_api() {}\n\npub const fn new_const_api() {}\n";
    let api = r#"mod helpers {
    use std::sync::{LazyLock, Mutex};

    pub static READY: LazyLock<bool> = LazyLock::new(ready);
    pub static FIXTURE: Mutex<()> = Mutex::new(());

    pub fn with_fixture() {
        let _guard = FIXTURE.lock();
        ready();
    }

    pub fn ready() -> bool {
        demo::new_api();
        true
    }

    pub const fn ready_at_compile_time() -> bool {
        demo::new_const_api();
        true
    }

    pub struct Cleanup<'a>(pub &'a mut bool);

    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            demo::new_api();
            *self.0 = true;
        }
    }

    type Job = Box<dyn FnOnce() + Send>;

    /// A worker that outlives the test that starts it.
    pub static WORKER: LazyLock<Mutex<std::sync::mpsc::Sender<Job>>> = LazyLock::new(|| {
        let (jobs, queue) = std::sync::mpsc::channel::<Job>();
        std::thread::spawn(move || {
            for job in queue {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
            }
        });
        Mutex::new(jobs)
    });

    pub fn on_worker(f: fn() -> bool) -> bool {
        let (done, result) = std::sync::mpsc::channel();
        let job = Box::new(move || done.send(f()).unwrap());
        WORKER.lock().unwrap().send(job).unwrap();
        result.recv().unwrap_or(false)
    }

    pub fn check(x: i32) {
        assert!(ready() && x > 0);
    }
}

#[test]
fn a_starts_the_worker() {
    assert!(helpers::on_worker(|| true));
}

#[test]
fn b_uses_the_worker() {
    assert!(helpers::on_worker(helpers::ready));
}

#[test]
fn cleans_up_after_a_panic() {
    let mut clean = false;
    let cleanup = helpers::Cleanup(&mut clean);
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _cleanup = cleanup;
        panic!("stop");
    }));
    assert!(clean);
}

#[test]
fn hides_const_panics() {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let result = std::panic::catch_unwind(|| helpers::ready_at_compile_time());
    std::panic::set_hook(hook);
    assert!(result.is_ok());
}

#[test]
fn a_reads_the_lock() {
    assert!(*helpers::READY);
}

#[test]
fn b_reads_the_poisoned_lock() {
    assert!(*helpers::READY);
}

#[test]
#[should_panic]
fn b_rejects_input_with_the_poisoned_lock() {
    assert!(!*helpers::READY);
}

#[test]
fn c_uses_the_fixture() {
    helpers::with_fixture();
}

// This panics on base only while the fixture is poisoned.
#[test]
#[should_panic]
fn d_rejects_input_with_the_fixture() {
    let _guard = helpers::FIXTURE.lock().unwrap();
    assert_eq!(demo::add(1, 2), -1);
}

#[test]
fn d_finds_the_fixture_clean() {
    assert!(helpers::FIXTURE.try_lock().is_ok());
}

#[test]
#[should_panic]
fn expects_a_panic() {
    helpers::check(0);
}

#[test]
fn hides_panics() {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let result = std::panic::catch_unwind(helpers::ready);
    std::panic::set_hook(hook);
    assert!(result.is_ok());
}

#[test]
fn joins_a_thread() {
    assert!(std::thread::spawn(|| helpers::check(1)).join().is_ok());
}

#[test]
fn adds() {
    assert_eq!(demo::add(1, 2), 3);
}

#[test]
fn does_not_overflow() {
    assert_eq!(demo::add(0, 0), 0);
}
"#;
    // A panic cannot leave a C function, so it aborts the test binary.
    let aborts = r#"mod helpers {
    pub extern "C" fn ready() -> bool {
        demo::new_api();
        true
    }

    pub fn panics() {
        demo::new_api();
        panic!();
    }
}

#[test]
#[should_panic]
fn a_passes_before_the_crash() {
    demo::add(1, 1);
    helpers::panics();
}

#[test]
fn b_fails_before_the_crash() {
    assert_eq!(demo::add(1, 2), 3);
}

#[test]
fn calls_back() {
    assert!(helpers::ready());
}
"#;

    assert_eq!(
        prove_verdicts(
            &[("src/lib.rs", base)],
            &[
                ("src/lib.rs", head),
                ("tests/api.rs", api),
                ("tests/callback.rs", aborts),
            ],
        ),
        vec![
            "tests/api.rs::a_starts_the_worker passes_on_base",
            "tests/api.rs::b_uses_the_worker missing_symbol",
            "tests/api.rs::cleans_up_after_a_panic missing_symbol",
            "tests/api.rs::hides_const_panics missing_symbol",
            "tests/api.rs::a_reads_the_lock missing_symbol",
            "tests/api.rs::b_reads_the_poisoned_lock missing_symbol",
            "tests/api.rs::b_rejects_input_with_the_poisoned_lock missing_symbol",
            "tests/api.rs::c_uses_the_fixture missing_symbol",
            "tests/api.rs::d_rejects_input_with_the_fixture no_result",
            "tests/api.rs::d_finds_the_fixture_clean passes_on_base",
            "tests/api.rs::expects_a_panic missing_symbol",
            "tests/api.rs::hides_panics missing_symbol",
            "tests/api.rs::joins_a_thread missing_symbol",
            "tests/api.rs::adds assertion",
            "tests/api.rs::does_not_overflow passes_on_base",
            "tests/callback.rs::a_passes_before_the_crash missing_symbol",
            "tests/callback.rs::b_fails_before_the_crash assertion",
            "tests/callback.rs::calls_back missing_symbol",
        ]
    );
}

// The library calls another `get`.
#[test]
fn a_broken_method_leaves_the_tests_of_its_types_other_methods_their_verdicts() {
    let first = "pub fn first(xs: &[u8]) -> Option<&u8> {\n    xs.get(0)\n}\n";
    let base = format!("{first}\npub fn fixed() -> bool {{\n    false\n}}\n");
    let support = r#"
#[cfg(test)]
mod support {
    pub struct Fixture;

    impl Fixture {
        pub fn get(&self) -> bool {
            crate::new_api();
            true
        }

        pub fn existing(&self) -> bool {
            crate::fixed()
        }
    }

    #[test]
    fn new_behavior() {
        assert!(Fixture.get());
    }

    #[test]
    fn existing_behavior() {
        assert!(Fixture.existing());
    }
}
"#;

    let lib = with_new_api(&base.replace("false", "true"));
    for get in ["crate::new_api();", ""] {
        let mut support = support.replace("crate::new_api();", get);
        if get.is_empty() {
            support = support.replace("get(&self) -> bool", "get(&self) -> crate::Flag");
        }
        assert_eq!(
            prove_verdicts(
                &[("src/lib.rs", &base)],
                &[("src/lib.rs", &format!("{lib}{support}"))],
            ),
            vec![
                "src/lib.rs::support::new_behavior missing_symbol",
                "src/lib.rs::support::existing_behavior assertion",
            ]
        );
    }
}

// Cargo builds `tests/*.rs` as separate crates, but `src/tests` is a module like any other.
#[test]
fn a_broken_method_in_a_tests_module_of_the_library_is_never_taken_from_other_files() {
    let support = r#"use crate::named::Named;

pub struct Settings;

impl Named for Settings {}

impl Settings {
    pub fn name(&self) -> &str {
        crate::new_api();
        "own"
    }
}

pub fn settings() -> Settings {
    Settings
}
"#;
    let cases = r#"use crate::named::Named;

#[test]
fn has_its_own_name() {
    assert_eq!(super::support::settings().name(), "own");
}
"#;
    let mods = "pub mod named;\n#[cfg(test)]\nmod tests;\n";

    assert_eq!(
        prove_verdicts(
            &[
                ("src/lib.rs", mods),
                ("src/named.rs", NAMED),
                ("src/tests/mod.rs", "\n"),
            ],
            &[
                ("src/lib.rs", &with_new_api(mods)),
                ("src/tests/mod.rs", "mod cases;\nmod support;\n"),
                ("src/tests/support.rs", &broken_in_signature(support)),
                ("src/tests/cases.rs", cases),
            ],
        ),
        vec!["src/tests/cases.rs::has_its_own_name missing_symbol"]
    );
}
