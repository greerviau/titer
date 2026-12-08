//! Go: tests, subtests, and functions.
//!
//! `go test` runs `TestXxx(t *testing.T)` functions from `_test.go` files, which the
//! runner's test globs pick out; this module reads whatever file it is given.
//!
//! Subtest discovery reads names and scopes, not types or control flow, so it is a
//! heuristic: a skip or a binding that only flow analysis could see can be misread.

use tree_sitter::Node;

use super::{FunctionDef, TestDef, children, end_line_of, line_of, text};

const SKIP_METHODS: &[&str] = &["Skip", "SkipNow", "Skipf"];

pub fn find_tests(root: Node, source: &str) -> Vec<TestDef> {
    let mut out = Vec::new();
    for func in children(root) {
        if func.kind() != "function_declaration" || func.child_by_field_name("result").is_some() {
            continue;
        }
        let name = name_of(func, source);
        if !is_test_name(name) || func.child_by_field_name("type_parameters").is_some() {
            continue;
        }
        let Some(t) = testing_t_param(func, source) else {
            continue;
        };
        let Some(body) = func.child_by_field_name("body") else {
            continue;
        };
        let skip = skips_at_top(body, t, source);
        out.push(test_def(Vec::new(), name, func, func, skip));
        let test_t = Binding {
            name: t,
            suite: vec![name.to_string()],
            skip,
            home: body_scope(body),
        };
        find_subtests(body, &bindings_with(&[], test_t), &[], source, &mut out);
    }
    out
}

/// `go test` treats `Testing` as a helper, not a test, so the rest must not start
/// lowercase.
fn is_test_name(name: &str) -> bool {
    name.strip_prefix("Test")
        .is_some_and(|rest| !rest.starts_with(|c: char| c.is_lowercase()))
}

/// The name of a function's only parameter when its type is `*testing.T`, under any
/// import name for the package, or "" when the parameter is unnamed.
fn testing_t_param<'a>(func: Node, source: &'a str) -> Option<&'a str> {
    let params = func.child_by_field_name("parameters")?;
    let [param] = children(params)
        .into_iter()
        .filter(|p| p.kind() != "comment")
        .collect::<Vec<_>>()[..]
    else {
        return None;
    };
    let ty = param.child_by_field_name("type")?;
    let pointee = (ty.kind() == "pointer_type")
        .then(|| children(ty).into_iter().next())
        .flatten()?;
    let is_t = pointee.kind() == "qualified_type"
        && pointee
            .child_by_field_name("name")
            .is_some_and(|n| text(n, source) == "T");
    let names: Vec<Node> = {
        let mut cursor = param.walk();
        param.children_by_field_name("name", &mut cursor).collect()
    };
    // An unnamed parameter gives no name that a `Run` or `Skip` call could use.
    match names[..] {
        [name] if is_t => Some(text(name, source)),
        [] if is_t => Some(""),
        _ => None,
    }
}

fn test_def(suite: Vec<String>, name: &str, span: Node, func: Node, skip: bool) -> TestDef {
    TestDef {
        suite,
        name: name.to_string(),
        line: line_of(span),
        end_line: end_line_of(span),
        report_line: line_of(func),
        skip,
        parametrized: false,
        start_byte: span.start_byte(),
        end_byte: span.end_byte(),
    }
}

/// A `*testing.T` in scope: its name, the suite its subtests join, whether its test is
/// skipped, and the statement list of the body that declares it.
#[derive(Clone)]
struct Binding<'a> {
    name: &'a str,
    suite: Vec<String>,
    skip: bool,
    home: usize,
}

/// `outer` with `inner` added, hiding any binding of the same name. An unnamed parameter
/// adds nothing, since no call can use it.
fn bindings_with<'a>(outer: &[Binding<'a>], inner: Binding<'a>) -> Vec<Binding<'a>> {
    let mut out: Vec<Binding> = outer
        .iter()
        .filter(|b| b.name != inner.name)
        .cloned()
        .collect();
    if !inner.name.is_empty() {
        out.push(inner);
    }
    out
}

/// Each `t.Run("name", func(t *testing.T) { ... })` under `node` on a visible `*testing.T`,
/// named by a string literal. A callback still sees the enclosing tests' `t`s it does not
/// hide. A subtest whose name is computed, as in a table loop, has no static name.
/// `exclude` holds nodes already searched with the bindings that were visible there.
fn find_subtests(
    node: Node,
    bindings: &[Binding],
    exclude: &[usize],
    source: &str,
    out: &mut Vec<TestDef>,
) {
    let mut live = bindings.to_vec();
    for child in children(node) {
        if live.is_empty() {
            return;
        }
        if exclude.contains(&child.id()) {
            continue;
        }
        // A header that declares a name, as in `for t := range xs`, hides it for its
        // statement; a statement that declares one hides it for the rest of its block.
        let here: Vec<Binding> = live
            .iter()
            .filter(|b| !header_binds(child, b.name, source))
            .cloned()
            .collect();
        if here.len() < live.len() {
            // The values a header declares from run before the new name exists.
            let values = header_values(child);
            for value in &values {
                find_subtests(*value, &live, exclude, source, out);
            }
            let mut skipped = exclude.to_vec();
            skipped.extend(values.iter().map(|v| v.id()));
            find_subtests(child, &here, &skipped, source, out);
            continue;
        }
        // `t, err := ...` in the block that declares `t` assigns to it; Go allows no
        // redeclaration there.
        let hidden: Vec<&str> = here
            .iter()
            .filter(|b| {
                let reuses = child.kind() == "short_var_declaration" && node.id() == b.home;
                binds(child, b.name, source) && !reuses
            })
            .map(|b| b.name)
            .collect();
        if !hidden.is_empty() {
            find_subtests(child, &here, exclude, source, out);
            live.retain(|b| !hidden.contains(&b.name));
            continue;
        }
        if let Some((b, (name, func, inner_t))) = here
            .iter()
            .find_map(|b| subtest(child, b.name, source).map(|found| (b, found)))
        {
            let body = func.child_by_field_name("body");
            let skip = b.skip || body.is_some_and(|body| skips_at_top(body, inner_t, source));
            out.push(test_def(b.suite.clone(), &name, child, func, skip));
            if let Some(body) = body {
                let mut suite = b.suite.clone();
                suite.push(name);
                let inner = Binding {
                    name: inner_t,
                    suite,
                    skip,
                    home: body_scope(body),
                };
                // Nothing in a skipped callback runs, whichever test's `t` it calls.
                let outer: Vec<Binding> = here
                    .iter()
                    .map(|o| Binding {
                        skip: o.skip || skip,
                        ..o.clone()
                    })
                    .collect();
                find_subtests(body, &bindings_with(&outer, inner), exclude, source, out);
            }
            continue;
        }
        // Subtests inside one with a computed name have no static full name either.
        let unnamed_run = child.kind() == "call_expression"
            && here
                .iter()
                .any(|b| method_on(child, b.name, source) == Some("Run"));
        if unnamed_run {
            continue;
        }
        let visible: Vec<Binding> = here
            .into_iter()
            .filter(|b| !shadows(child, b.name, source))
            .collect();
        find_subtests(child, &visible, exclude, source, out);
    }
}

/// The expressions in a statement's header that run before the names it declares exist:
/// the right side of an initializer, range clause, or receive, and a type switch's value.
fn header_values(node: Node) -> Vec<Node> {
    fn field<'t>(n: Node<'t>, name: &str) -> Option<Node<'t>> {
        n.child_by_field_name(name)
    }
    let header = match node.kind() {
        "if_statement" | "expression_switch_statement" | "type_switch_statement" => {
            field(node, "initializer")
        }
        "for_statement" => children(node)
            .into_iter()
            .find(|c| matches!(c.kind(), "for_clause" | "range_clause"))
            .and_then(|c| match c.kind() {
                "for_clause" => field(c, "initializer"),
                _ => Some(c),
            }),
        "communication_case" => field(node, "communication"),
        _ => None,
    };
    let mut out: Vec<Node> = header.and_then(|h| field(h, "right")).into_iter().collect();
    if node.kind() == "type_switch_statement" {
        out.extend(field(node, "value"));
    }
    out
}

/// The id of the statement list of a function body, the block its parameters belong to.
fn body_scope(body: Node) -> usize {
    children(body)
        .into_iter()
        .find(|c| c.kind() == "statement_list")
        .map_or(usize::MAX, |l| l.id())
}

/// Whether a declaration statement or clause declares `t`. A range clause or receive
/// with `=` assigns instead.
fn binds(node: Node, t: &str, source: &str) -> bool {
    let named =
        |n: Node| matches!(n.kind(), "identifier" | "type_identifier") && text(n, source) == t;
    let declares = || {
        let mut cursor = node.walk();
        node.children(&mut cursor).any(|c| c.kind() == ":=")
    };
    match node.kind() {
        "short_var_declaration" => node
            .child_by_field_name("left")
            .is_some_and(|l| children(l).into_iter().any(named)),
        "range_clause" | "receive_statement" => {
            declares()
                && node
                    .child_by_field_name("left")
                    .is_some_and(|l| children(l).into_iter().any(named))
        }
        "var_declaration" | "const_declaration" | "type_declaration" | "var_spec_list" => {
            children(node).into_iter().any(|c| binds(c, t, source))
        }
        "var_spec" | "const_spec" | "type_spec" | "type_alias" => {
            let mut cursor = node.walk();
            node.children_by_field_name("name", &mut cursor).any(named)
        }
        _ => false,
    }
}

/// Whether an `if`, `switch`, `for`, or `select` case declares `t` in its header, which
/// scopes `t` to that statement or case.
fn header_binds(node: Node, t: &str, source: &str) -> bool {
    let header = match node.kind() {
        "if_statement" | "expression_switch_statement" => node.child_by_field_name("initializer"),
        "type_switch_statement" => {
            let alias = node.child_by_field_name("alias");
            if alias.is_some_and(|a| children(a).into_iter().any(|n| text(n, source) == t)) {
                return true;
            }
            node.child_by_field_name("initializer")
        }
        "for_statement" => children(node)
            .into_iter()
            .find(|c| matches!(c.kind(), "for_clause" | "range_clause"))
            .and_then(|c| match c.kind() {
                "for_clause" => c.child_by_field_name("initializer"),
                _ => Some(c),
            }),
        "communication_case" => node.child_by_field_name("communication"),
        _ => None,
    };
    header.is_some_and(|h| binds(h, t, source))
}

/// A function literal with a parameter or named result `t`, whose `t.Run` calls belong to
/// some other test, if the literal runs at all.
fn shadows(node: Node, t: &str, source: &str) -> bool {
    node.kind() == "func_literal"
        && ["parameters", "result"]
            .into_iter()
            .filter_map(|f| node.child_by_field_name(f))
            .filter(|l| l.kind() == "parameter_list")
            .any(|list| {
                children(list).into_iter().any(|p| {
                    let mut cursor = p.walk();
                    p.children_by_field_name("name", &mut cursor)
                        .any(|n| text(n, source) == t)
                })
            })
}

/// A `t.Run` call on the test's `t`: the subtest's name, its function literal, and the
/// name that literal gives its own `*testing.T`.
fn subtest<'t, 'a>(
    call: Node<'t>,
    t: &str,
    source: &'a str,
) -> Option<(String, Node<'t>, &'a str)> {
    if call.kind() != "call_expression" || method_on(call, t, source)? != "Run" {
        return None;
    }
    let args: Vec<Node> = children(call.child_by_field_name("arguments")?)
        .into_iter()
        .filter(|a| a.kind() != "comment")
        .collect();
    let [title, func] = args[..] else {
        return None;
    };
    let name = string_literal(title, source)?;
    if func.kind() != "func_literal" {
        return None;
    }
    let inner_t = testing_t_param(func, source)?;
    Some((name, func, inner_t))
}

/// Only calls on the enclosing test's own `t` register subtests under it.
fn method_on<'a>(call: Node, t: &str, source: &'a str) -> Option<&'a str> {
    let callee = call.child_by_field_name("function")?;
    if callee.kind() != "selector_expression" {
        return None;
    }
    let operand = callee.child_by_field_name("operand")?;
    if operand.kind() != "identifier" || text(operand, source) != t {
        return None;
    }
    Some(text(callee.child_by_field_name("field")?, source))
}

/// The value of an interpreted or raw string literal. Go drops carriage returns from raw
/// strings.
fn string_literal(node: Node, source: &str) -> Option<String> {
    let raw = text(node, source);
    match node.kind() {
        "raw_string_literal" => Some(raw.get(1..raw.len() - 1)?.replace('\r', "")),
        "interpreted_string_literal" => unescape(raw.get(1..raw.len() - 1)?),
        _ => None,
    }
}

/// Decodes Go escapes; None for an invalid escape or bytes that are not UTF-8.
fn unescape(body: &str) -> Option<String> {
    let mut out: Vec<u8> = Vec::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            let mut buf = [0; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            continue;
        }
        match chars.next()? {
            'a' => out.push(0x07),
            'b' => out.push(0x08),
            'f' => out.push(0x0c),
            'n' => out.push(b'\n'),
            'r' => out.push(b'\r'),
            't' => out.push(b'\t'),
            'v' => out.push(0x0b),
            '\\' => out.push(b'\\'),
            '"' => out.push(b'"'),
            'x' => out.push(u8::try_from(hex(&mut chars, 2)?).ok()?),
            'u' => push_char(&mut out, hex(&mut chars, 4)?)?,
            'U' => push_char(&mut out, hex(&mut chars, 8)?)?,
            first @ '0'..='7' => {
                let rest: String = chars.by_ref().take(2).collect();
                if rest.len() != 2 {
                    return None;
                }
                let value = u32::from_str_radix(&format!("{first}{rest}"), 8).ok()?;
                out.push(u8::try_from(value).ok()?);
            }
            _ => return None,
        }
    }
    String::from_utf8(out).ok()
}

fn hex(chars: &mut std::str::Chars, n: usize) -> Option<u32> {
    let digits: String = chars.take(n).collect();
    if digits.len() != n {
        return None;
    }
    u32::from_str_radix(&digits, 16).ok()
}

fn push_char(out: &mut Vec<u8>, code: u32) -> Option<()> {
    let mut buf = [0; 4];
    out.extend_from_slice(char::from_u32(code)?.encode_utf8(&mut buf).as_bytes());
    Some(())
}

/// Whether the body opens with `t.Skip`, `t.SkipNow`, or `t.Skipf`, after any
/// `t.Parallel` or `t.Helper` calls.
fn skips_at_top(body: Node, t: &str, source: &str) -> bool {
    let statements = children(body)
        .into_iter()
        .find(|c| c.kind() == "statement_list")
        .map(children)
        .unwrap_or_default();
    for statement in statements {
        if statement.kind() == "comment" {
            continue;
        }
        let method = (statement.kind() == "expression_statement")
            .then(|| children(statement).into_iter().next())
            .flatten()
            .filter(|c| c.kind() == "call_expression")
            .and_then(|c| method_on(c, t, source));
        match method {
            Some(m) if SKIP_METHODS.contains(&m) => return true,
            Some("Parallel" | "Helper") => {}
            _ => return false,
        }
    }
    false
}

fn name_of<'a>(node: Node, source: &'a str) -> &'a str {
    node.child_by_field_name("name")
        .map(|n| text(n, source))
        .unwrap_or_default()
}

/// Functions, and methods qualified by their receiver's type: `Server.Start` for
/// `func (s *Server) Start()` and for `func (s Server[T]) Start()`.
pub fn find_functions(root: Node, source: &str, out: &mut Vec<FunctionDef>) {
    for child in children(root) {
        let name = match child.kind() {
            "function_declaration" => name_of(child, source).to_string(),
            "method_declaration" => {
                let receiver = child
                    .child_by_field_name("receiver")
                    .and_then(|r| {
                        children(r)
                            .into_iter()
                            .find(|p| p.kind() == "parameter_declaration")
                    })
                    .and_then(|p| p.child_by_field_name("type"))
                    .map_or_else(|| "<receiver>".to_string(), |t| receiver_name(t, source));
                format!("{receiver}.{}", name_of(child, source))
            }
            _ => continue,
        };
        out.push(FunctionDef {
            name,
            line: line_of(child),
            end_line: end_line_of(child),
            start_byte: child.start_byte(),
            end_byte: child.end_byte(),
        });
    }
}

/// A receiver's type without the pointer or type arguments: `Server` for `*Server[T]`.
fn receiver_name(ty: Node, source: &str) -> String {
    match ty.kind() {
        "pointer_type" | "parenthesized_type" => children(ty).into_iter().next().map_or_else(
            || text(ty, source).to_string(),
            |t| receiver_name(t, source),
        ),
        "generic_type" => ty.child_by_field_name("type").map_or_else(
            || text(ty, source).to_string(),
            |t| receiver_name(t, source),
        ),
        _ => text(ty, source).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Lang, PythonStyle, find_functions, find_tests};
    use super::*;

    const SOURCE: &str = r#"package calc

import (
	"testing"

	tt "testing"
)

func TestAdd(t *testing.T) {
	if Add(1, 2) != 3 {
		t.Fatal("bad")
	}
}

// Doc comment.
func TestSubtests(t *testing.T) {
	t.Run("positive", func(t *testing.T) {
		t.Run(`nested name`, func(st *testing.T) {
			st.Parallel()
		})
	})
	t.Run("skipped", func(t *testing.T) {
		t.Parallel()
		t.Skipf("later %d", 1)
	})
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) { t.Run("in table", func(t *testing.T) {}) })
	}
	other.Run("not a subtest", func(t *testing.T) {})
}

func TestSkipped(t *tt.T) {
	// Waiting on a fix.
	t.Skip("flaky")
	t.Run("inner", func(t *testing.T) {})
}

func TestLaterSkip(t *testing.T) {
	Add(1, 2)
	t.SkipNow()
}

func Test(t *testing.T) {}

func Testlower(t *testing.T) {}

func TestHelper(t *testing.T, n int) {}

func TestResult(t *testing.T) error { return nil }

func TestGeneric[T any](t *testing.T) {}

func BenchmarkAdd(b *testing.B) {}

func ExampleAdd() {}

func FuzzAdd(f *testing.F) {}

func TestMain(m *testing.M) {}
"#;

    fn summary(tests: &[TestDef]) -> Vec<String> {
        tests
            .iter()
            .map(|t| {
                let mut parts = t.suite.clone();
                parts.push(t.name.clone());
                format!(
                    "{} {}-{} func {}{}",
                    parts.join("/"),
                    t.line,
                    t.end_line,
                    t.report_line,
                    if t.skip { " skip" } else { "" }
                )
            })
            .collect()
    }

    #[test]
    fn finds_tests_subtests_and_skips() {
        let tests = find_tests(Lang::Go, SOURCE, PythonStyle::Pytest);
        assert_eq!(
            summary(&tests),
            vec![
                "TestAdd 9-13 func 9",
                "TestSubtests 16-30 func 16",
                "TestSubtests/positive 17-21 func 17",
                "TestSubtests/positive/nested name 18-20 func 18",
                "TestSubtests/skipped 22-25 func 22 skip",
                "TestSkipped 32-36 func 32 skip",
                "TestSkipped/inner 35-35 func 35 skip",
                "TestLaterSkip 38-41 func 38",
                "Test 43-43 func 43",
            ]
        );
        let add = &tests[0];
        assert_eq!(
            &SOURCE[add.start_byte..add.end_byte],
            "func TestAdd(t *testing.T) {\n\tif Add(1, 2) != 3 {\n\t\tt.Fatal(\"bad\")\n\t}\n}"
        );
        assert!(tests.iter().all(|t| !t.parametrized));
    }

    #[test]
    fn subtests_join_the_test_whose_t_runs_them() {
        let source = "package p\n\nfunc TestOuter(t *testing.T) {\n\tt.Run(\"a\", func(u *testing.T) {\n\t\tt.Run(\"parent t\", func(t *testing.T) {})\n\t\tu.Run(\"b\", func(v *testing.T) {})\n\t})\n\tt.Run(\"escaped\\tname\", func(t *testing.T) {})\n\tt.Run(\"no func\", helper)\n}\n";
        assert_eq!(
            summary(&find_tests(Lang::Go, source, PythonStyle::Pytest)),
            vec![
                "TestOuter 3-10 func 3",
                "TestOuter/a 4-7 func 4",
                "TestOuter/parent t 5-5 func 5",
                "TestOuter/a/b 6-6 func 6",
                "TestOuter/escaped\tname 8-8 func 8",
            ]
        );
    }

    #[test]
    fn unrelated_closure_is_not_a_subtest() {
        let source = "package p\n\nfunc TestOuter(t *testing.T) {\n\thelper := func(t *testing.T) {\n\t\tt.Run(\"other\", func(t *testing.T) {})\n\t}\n\t_ = helper\n}\n";
        let names: Vec<String> = find_tests(Lang::Go, source, PythonStyle::Pytest)
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(names, vec!["TestOuter"]);
    }

    #[test]
    fn local_declarations_shadow_the_test_t() {
        let source = r#"package p

func TestOuter(t *testing.T) {
	{
		t := runner{}
		t.Run("not a test", func(t *testing.T) {})
	}
	for _, t := range runners {
		t.Run("loop", func(t *testing.T) {})
	}
	if t := pick(); t != nil {
		t.Run("if", func(t *testing.T) {})
	}
	switch t := x.(type) {
	case runner:
		t.Run("switch", func(t *testing.T) {})
	}
	t.Run("real", func(t *testing.T) {
		{
			var t, u = other(), 1
			t.Run("after var", func(t *testing.T) {})
		}
	})
}
"#;
        let names: Vec<String> = find_tests(Lang::Go, source, PythonStyle::Pytest)
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(names, vec!["TestOuter", "real"]);
    }

    #[test]
    fn a_short_declaration_in_the_test_block_reuses_t() {
        let source = r#"package p

func TestOuter(t *testing.T) {
	t, err := t, error(nil)
	_ = err
	t.Run("real", func(u *testing.T) {
		u, n := u, 1
		_ = n
		u.Run("inner", func(t *testing.T) {})
	})
}
"#;
        let names: Vec<String> = find_tests(Lang::Go, source, PythonStyle::Pytest)
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(names, vec!["TestOuter", "real", "inner"]);
    }

    #[test]
    fn unnamed_t_parameters_still_make_tests() {
        let source = r#"package p

func TestUnnamed(*testing.T) {}

func TestNamed(t *testing.T) {
	t.Run("unnamed callback", func(*testing.T) {})
	t.Run("named", func(t *testing.T) {
		t.Skip()
	})
}
"#;
        assert_eq!(
            summary(&find_tests(Lang::Go, source, PythonStyle::Pytest)),
            vec![
                "TestUnnamed 3-3 func 3",
                "TestNamed 5-10 func 5",
                "TestNamed/unnamed callback 6-6 func 6",
                "TestNamed/named 7-9 func 7 skip",
            ]
        );
    }

    #[test]
    fn every_binding_construct_scopes_its_shadow() {
        let source = r#"package p

func TestOuter(t *testing.T) {
	{
		t := runner{}
		t.Run("short var", func(t *testing.T) {})
	}
	t.Run("after short var", func(t *testing.T) {})
	{
		var t runner
		t.Run("var", func(t *testing.T) {})
	}
	{
		const t = runner(0)
		t.Run("const", func(t *testing.T) {})
	}
	{
		type t = runner
		t.Run("type", func(t *testing.T) {})
	}
	for _, t := range runners {
		t.Run("range", func(t *testing.T) {})
	}
	for t := next(); t != nil; t = next() {
		t.Run("for init", func(t *testing.T) {})
	}
	if t := pick(); t != nil {
		t.Run("if init", func(t *testing.T) {})
	}
	switch t := pick(); t {
	default:
		t.Run("switch init", func(t *testing.T) {})
	}
	switch t := x.(type) {
	case runner:
		t.Run("type switch", func(t *testing.T) {})
	}
	select {
	case t := <-others:
		t.Run("select recv", func(t *testing.T) {})
	case v := <-values:
		_ = v
		t.Run("other case", func(t *testing.T) {})
	}
	use(func(t runner) { t.Run("param", func(t *testing.T) {}) })
	use(func(n int, t ...runner) { t.Run("variadic", func(t *testing.T) {}) })
	use(func() (t runner) { t.Run("result", func(t *testing.T) {}); return })
	t.Run("end", func(t *testing.T) {})
}
"#;
        let names: Vec<String> = find_tests(Lang::Go, source, PythonStyle::Pytest)
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(
            names,
            vec!["TestOuter", "after short var", "other case", "end"]
        );
    }

    #[test]
    fn callbacks_still_see_enclosing_t() {
        let source = r#"package p

func TestOuter(t *testing.T) {
	t.Run("a", func(*testing.T) {
		t.Run("sibling", func(*testing.T) {})
	})
	t.Run("b", func(u *testing.T) {
		u.Run("child", func(t *testing.T) {
			t.Run("grandchild", func(*testing.T) {})
			u.Run("child sibling", func(*testing.T) {})
		})
	})
}
"#;
        let names: Vec<String> = find_tests(Lang::Go, source, PythonStyle::Pytest)
            .into_iter()
            .map(|t| [t.suite, vec![t.name]].concat().join("/"))
            .collect();
        assert_eq!(
            names,
            vec![
                "TestOuter",
                "TestOuter/a",
                "TestOuter/sibling",
                "TestOuter/b",
                "TestOuter/b/child",
                "TestOuter/b/child/grandchild",
                "TestOuter/b/child sibling",
            ]
        );
    }

    #[test]
    fn header_values_run_before_the_header_declares_t() {
        let source = r#"package p

func TestOuter(t *testing.T) {
	if t := t.Run("if init", func(t *testing.T) {}); t {
		t.Run("hidden", func(t *testing.T) {})
	}
	switch t := t.Run("switch init", func(t *testing.T) {}); t {
	}
	for t := t.Run("for init", func(t *testing.T) {}); t; {
		break
	}
	t.Run("after", func(t *testing.T) {})
}
"#;
        let names: Vec<String> = find_tests(Lang::Go, source, PythonStyle::Pytest)
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(
            names,
            vec!["TestOuter", "if init", "switch init", "for init", "after"]
        );
    }

    #[test]
    fn a_skipped_callback_skips_calls_on_an_outer_t() {
        let source = r#"package p

func TestOuter(t *testing.T) {
	t.Run("skipped", func(u *testing.T) {
		u.Skip("later")
		t.Run("unreachable", func(v *testing.T) {})
	})
	t.Run("reachable", func(v *testing.T) {})
}
"#;
        assert_eq!(
            summary(&find_tests(Lang::Go, source, PythonStyle::Pytest)),
            vec![
                "TestOuter 3-9 func 3",
                "TestOuter/skipped 4-7 func 4 skip",
                "TestOuter/unreachable 6-6 func 6 skip",
                "TestOuter/reachable 8-8 func 8",
            ]
        );
    }

    #[test]
    fn subtest_names_decode_go_escapes() {
        let source = r#"package p

func TestEscapes(t *testing.T) {
	t.Run("a\tb \"q\" \\ \x41\101\u00e9\U0001F600", func(t *testing.T) {})
	t.Run(`raw\t`, func(t *testing.T) {})
	t.Run("bad \q", func(t *testing.T) {})
	t.Run("not utf-8 \xff", func(t *testing.T) {})
}
"#;
        let names: Vec<String> = find_tests(Lang::Go, source, PythonStyle::Pytest)
            .into_iter()
            .skip(1)
            .map(|t| t.name)
            .collect();
        assert_eq!(names, vec!["a\tb \"q\" \\ AA\u{e9}\u{1F600}", "raw\\t"]);
    }

    #[test]
    fn finds_functions_and_methods_qualified_by_receiver_type() {
        let source = r#"package server

func New() *Server { return &Server{} }

func (s *Server) Start() error {
	handler := func() {}
	handler()
	return nil
}

func (s Server) Name() string { return "s" }

func (c *Cache[K, V]) Get(k K) V {
	var v V
	return v
}

func (Cache[K, V]) Len() int { return 0 }

func Map[T, U any](xs []T, f func(T) U) []U {
	return nil
}
"#;
        let names: Vec<String> = find_functions(Lang::Go, source)
            .into_iter()
            .map(|f| format!("{} {}-{}", f.name, f.line, f.end_line))
            .collect();
        assert_eq!(
            names,
            vec![
                "New 3-3",
                "Server.Start 5-9",
                "Server.Name 11-11",
                "Cache.Get 13-16",
                "Cache.Len 18-18",
                "Map 20-22",
            ]
        );
    }
}
