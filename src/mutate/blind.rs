//! Where coverage may be blind. Coverage misses code run from source text and code in
//! processes or realms it does not measure, so a mutant that coverage shows no changed test
//! runs is skipped only when head's files of its language name none of the blind words of
//! [`coverage::blind_spots`] in a form that can run such code.

use regex::Regex;
use tree_sitter::Node;

use crate::check::Context;
use crate::coverage;
use crate::lang::{Lang, text};

/// Why coverage cannot spare mutants in files of `lang`'s language, or None when it can:
/// the first file of head that holds a blind word, and the word.
pub fn reason(ctx: &Context, lang: Lang) -> Option<String> {
    let (pattern, globs) = coverage::blind_spots(lang)?;
    let git = &ctx.session.git;
    let tree = &ctx.session.head_tree;
    let mut files = match git.grep_files(tree, &pattern, globs) {
        Ok(files) => files,
        Err(e) => return Some(format!("titer cannot search head's files: {e}")),
    };
    files.sort();
    let words = words(&pattern);
    for file in files {
        let Some(bytes) = git.read_blob(tree, &file).ok().flatten() else {
            return Some(format!("titer cannot read {file}"));
        };
        let source = String::from_utf8_lossy(&bytes);
        if let Some(word) = first_word(&words, Lang::of(&file), &source) {
            return Some(format!(
                "{file} contains `{word}`, which can run code that coverage does not count"
            ));
        }
    }
    None
}

/// The blind-spot `pattern` for Rust's regex. Rust's `[[:space:]]` is ASCII only, so it
/// becomes `\s`, which matches every whitespace that git grep's locale and Node can count.
fn words(pattern: &str) -> Regex {
    Regex::new(&format!("(?m){}", pattern.replace("[[:space:]]", r"\s")))
        .expect("the blind-spot pattern compiles")
}

/// The first blind word in `source` that can run hidden code: words in comments, a class
/// `constructor` definition, and `re.compile` of the `re` module cannot. A file that does
/// not parse cleanly keeps every word, and so does one with a line break other than `\n`:
/// Python and JavaScript end a comment at a bare `\r`, and JavaScript also at U+2028 and
/// U+2029, where tree-sitter may not.
pub fn first_word(words: &Regex, lang: Option<Lang>, source: &str) -> Option<String> {
    let tree = lang
        .filter(|_| !source.contains(['\r', '\u{2028}', '\u{2029}']))
        .filter(|l| !l.is_python() || utf8_python(source))
        .and_then(|l| l.parse(source))
        .filter(|t| !t.root_node().has_error());
    let mut at = 0;
    while let Some(caps) = words.captures_at(source, at) {
        let whole = caps.get(0).expect("a match has group 0");
        let (word, start, end) = match caps.get(2) {
            Some(m) => (m.as_str().to_string(), m.start(), m.end()),
            None => ("import(".to_string(), whole.start(), whole.end()),
        };
        at = end.max(at + 1);
        let exempt = tree.as_ref().is_some_and(|t| {
            t.root_node()
                .descendant_for_byte_range(start, end)
                .is_some_and(|node| harmless(node, &word, source))
        });
        if !exempt {
            return Some(word);
        }
    }
    None
}

fn harmless(node: Node, word: &str, source: &str) -> bool {
    if node.kind() == "comment" {
        return true;
    }
    let Some(parent) = node.parent() else {
        return false;
    };
    match word {
        "constructor" => {
            parent.kind() == "method_definition" && parent.child_by_field_name("name") == Some(node)
        }
        "compile" => {
            parent.kind() == "attribute"
                && parent.child_by_field_name("attribute") == Some(node)
                && parent
                    .child_by_field_name("object")
                    .is_some_and(|o| o.kind() == "identifier" && text(o, source) == "re")
                && re_is_the_module(node, source)
        }
        _ => false,
    }
}

/// Whether a Python file's source is the text Python runs: it has no coding cookie, or one
/// that names UTF-8. Under another encoding, such as UTF-7, a comment can decode to code.
fn utf8_python(source: &str) -> bool {
    static COOKIE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"^[ \t\f]*#.*?coding[:=][ \t]*([-\w.]+)").expect("the cookie regex compiles")
    });
    source.lines().take(2).all(|line| {
        COOKIE.captures(line).is_none_or(|c| {
            let name = c[1].to_ascii_lowercase().replace('_', "-");
            name == "utf-8" || name == "utf8"
        })
    })
}

/// Whether the file imports `re` and never binds the name, or one of its attributes, to
/// anything else: every other `re` is the object of an attribute that is only read. A
/// non-ASCII file can spell `re` in letters that Python folds to it, and a star import can
/// rebind it, so neither counts. Code that rebinds it through `globals()` or `sys.modules`
/// is not caught.
fn re_is_the_module(node: Node, source: &str) -> bool {
    if !source.is_ascii() {
        return false;
    }
    let mut root = node;
    while let Some(p) = root.parent() {
        root = p;
    }
    let mut imported = false;
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        stack.extend(crate::lang::children(n));
        if n.kind() == "wildcard_import" {
            return false;
        }
        if n.kind() != "identifier" || text(n, source) != "re" {
            continue;
        }
        let Some(parent) = n.parent() else {
            return false;
        };
        let attribute_object = parent.kind() == "attribute"
            && parent.child_by_field_name("object") == Some(n)
            && !written(parent);
        let plain_import = parent.kind() == "dotted_name"
            && text(parent, source) == "re"
            && parent
                .parent()
                .is_some_and(|g| g.kind() == "import_statement");
        imported |= plain_import;
        if !attribute_object && !plain_import {
            return false;
        }
    }
    imported
}

/// Whether `node` is in a place Python writes to: the left side of an assignment, a `del`,
/// a `for` target, or an `as` target.
fn written(node: Node) -> bool {
    let inside = |outer: Option<Node>| {
        outer
            .is_some_and(|o| o.start_byte() <= node.start_byte() && node.end_byte() <= o.end_byte())
    };
    let mut at = node;
    while let Some(up) = at.parent() {
        let target = match up.kind() {
            "assignment" | "augmented_assignment" | "for_statement" | "for_in_clause" => {
                inside(up.child_by_field_name("left"))
            }
            "delete_statement" | "as_pattern_target" => true,
            _ => false,
        };
        if target {
            return true;
        }
        at = up;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(lang: Lang, source: &str) -> Option<String> {
        first_word(
            &words(&coverage::blind_spots(lang).unwrap().0),
            Some(lang),
            source,
        )
    }

    #[test]
    fn words_that_cannot_run_hidden_code_do_not_count() {
        for (lang, source) in [
            (
                Lang::TypeScript,
                "class A {\n  constructor(x: number) {}\n}\n",
            ),
            (
                Lang::TypeScript,
                "// eval and child_process\nconst x = 1;\n",
            ),
            (Lang::TypeScript, "/* new Function(src) */\n"),
            (Lang::Python, "import re\n\nWORD = re.compile(r\"\\w+\")\n"),
            (
                Lang::Python,
                "# -*- coding: utf-8 -*-\nimport re\n\nFLAGS = re.I\nWORD = re.compile(r\"\\w+\", FLAGS)  # exec\n",
            ),
            (Lang::Python, "x = 1  # exec(src)\n"),
        ] {
            assert_eq!(word(lang, source), None, "{source}");
        }
    }

    #[test]
    fn words_that_can_run_hidden_code_still_count() {
        for (lang, source, expected) in [
            (
                Lang::TypeScript,
                "const F = (() => {}).constructor;\n",
                "constructor",
            ),
            (
                Lang::TypeScript,
                "const m = require(\"child_process\");\n",
                "require",
            ),
            (Lang::TypeScript, "const s = \"eval\";\n", "eval"),
            (
                Lang::TypeScript,
                "const m = await import(path);\n",
                "import(",
            ),
            (
                Lang::Python,
                "code = compile(src, \"x\", \"exec\")\n",
                "compile",
            ),
            (
                Lang::Python,
                "import regex\nregex.compile(src)\nexec(src)\n",
                "compile",
            ),
            // A comment before the word does not hide it.
            (Lang::Python, "# exec\nimport subprocess\n", "subprocess"),
        ] {
            assert_eq!(word(lang, source).as_deref(), Some(expected), "{source}");
        }
        // A file that does not parse keeps every word.
        let python = words(&coverage::blind_spots(Lang::Python).unwrap().0);
        assert_eq!(
            first_word(&python, None, "# exec\n").as_deref(),
            Some("exec")
        );
    }

    #[test]
    fn a_comment_or_re_that_may_not_be_what_it_seems_still_counts() {
        for (lang, source, expected) in [
            // Python and JavaScript end a comment at a bare CR.
            (Lang::Python, "# note\rexec(src, ns)\n", "exec"),
            (Lang::TypeScript, "// note\reval(src);\n", "eval"),
            (Lang::TypeScript, "// note\u{2028}eval(src);\n", "eval"),
            // `re` bound to something else.
            (
                Lang::Python,
                "import code\n\nre = code.InteractiveInterpreter()\nre.runcode(re.compile(src))\n",
                "compile",
            ),
            (
                Lang::Python,
                "import code as re\nre.compile(src)\n",
                "compile",
            ),
            (
                Lang::Python,
                "def f(re):\n    return re.compile(src)\n",
                "compile",
            ),
            (Lang::Python, "re.compile(src)\n", "compile"),
            (
                Lang::Python,
                "import code\nimport re\n\nre.compile = code.compile_command\nre.compile(src)\n",
                "compile",
            ),
            (
                Lang::Python,
                "import re\nfrom helper import *\n\nre.compile(src)\n",
                "compile",
            ),
            (
                Lang::Python,
                "import re\n\n\u{ff52}\u{ff45} = 1\nre.compile(src)\n",
                "compile",
            ),
            // UTF-7 decodes `+AAo-` to a newline, so the comment ends before exec.
            (
                Lang::Python,
                "# coding: utf-7\n# x +AAo-exec(app)\n",
                "exec",
            ),
            // A file with a syntax error.
            (Lang::Python, "def f(:\n    pass  # exec\n", "exec"),
            // Whitespace that git grep and Node count but ASCII classes do not.
            (
                Lang::TypeScript,
                "const m = await import\u{2003}(path);\n",
                "import(",
            ),
        ] {
            assert_eq!(word(lang, source).as_deref(), Some(expected), "{source:?}");
        }
    }
}
