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
    let words = Regex::new(&format!("(?m){pattern}")).expect("the blind-spot pattern compiles");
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

/// The first blind word in `source` that can run hidden code: words in comments, a class
/// `constructor` definition, and `re.compile` cannot. A file that does not parse keeps every
/// word.
pub fn first_word(words: &Regex, lang: Option<Lang>, source: &str) -> Option<String> {
    let tree = lang.and_then(|l| l.parse(source));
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
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(lang: Lang, source: &str) -> Option<String> {
        let words = Regex::new(&format!("(?m){}", coverage::blind_spots(lang).unwrap().0)).unwrap();
        first_word(&words, Some(lang), source)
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
        let words = Regex::new(&format!(
            "(?m){}",
            coverage::blind_spots(Lang::Python).unwrap().0
        ))
        .unwrap();
        assert_eq!(
            first_word(&words, None, "# exec\n").as_deref(),
            Some("exec")
        );
    }
}
