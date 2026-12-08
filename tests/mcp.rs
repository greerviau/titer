mod common;

use std::io::Write;
use std::process::Stdio;

use common::{Fixture, assert_schema_valid, fixture_python};
use serde_json::{Value, json};

const BASE: &str = "def clamp(x, hi):\n    return x\n";
const HEAD: &str = "def clamp(x, hi):\n    if x > hi:\n        return hi\n    return x\n";

fn repo() -> Fixture {
    let repo = Fixture::new();
    repo.write(
        "titer.toml",
        &format!(
            "[[runner]]\nkind = \"pytest\"\ncommand = [\"{}\", \"-m\", \"pytest\"]\n",
            fixture_python()
        ),
    )
    .write("app.py", BASE)
    .write(
        "test_old.py",
        "from app import clamp\n\n\ndef test_low():\n    assert clamp(1, 3) == 1\n",
    );
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write("app.py", HEAD);
    repo
}

/// Sends `requests` to `titer mcp` in the fixture, closes stdin, and returns every line it
/// wrote to stdout, parsed. Panics if a line is not a JSON-RPC message.
fn session(repo: &Fixture, requests: &[Value]) -> Vec<Value> {
    let mut child = repo
        .titer_cmd()
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        for request in requests {
            writeln!(stdin, "{request}").unwrap();
        }
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| {
            let message: Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("stdout line is not JSON ({e}): {line}"));
            assert_eq!(message["jsonrpc"], "2.0", "{line}");
            message
        })
        .collect()
}

fn initialize() -> Vec<Value> {
    vec![
        json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "test", "version": "0"},
        }}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    ]
}

/// Calls the check tool and returns its result.
fn call(repo: &Fixture, arguments: Value) -> Value {
    let mut requests = initialize();
    requests.push(
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
            "name": "check", "arguments": arguments,
        }}),
    );
    let replies = session(repo, &requests);
    assert_eq!(replies.len(), 2, "{replies:#?}");
    assert_eq!(replies[1]["id"], 1);
    assert!(replies[1].get("error").is_none(), "{:#}", replies[1]);
    replies[1]["result"].clone()
}

/// The report in a tool result, checked against the schema and against its text content.
fn report(result: &Value) -> Value {
    let report = result["structuredContent"].clone();
    assert_schema_valid(&report);
    let text: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text, report);
    report
}

#[test]
fn tools_list_offers_check_with_its_flags_as_arguments() {
    let repo = Fixture::new();
    let mut requests = initialize();
    requests.push(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));

    let replies = session(&repo, &requests);

    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(replies[0]["result"]["serverInfo"]["name"], "titer");
    let tools = replies[1]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "check");
    let input = &tools[0]["inputSchema"];
    assert_eq!(input["type"], "object");
    assert_eq!(input["additionalProperties"], false);
    let properties: Vec<&str> = input["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        properties,
        [
            "base",
            "only",
            "runner",
            "budget",
            "workers",
            "mutants",
            "coverage",
            "markdown",
            "link_base",
            "commit",
            "annotations"
        ]
    );
    assert_eq!(
        input["$defs"]["Tier"]["enum"],
        json!(["scan", "prove", "mutate", "crap"])
    );
    let published: Value = serde_json::from_str(
        &std::fs::read_to_string(common::repo_root().join("schema/report.schema.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        tools[0]["outputSchema"]["properties"],
        published["properties"]
    );
}

#[test]
fn a_proven_change_returns_a_passing_report() {
    let repo = repo();
    repo.write(
        "test_new.py",
        "from app import clamp\n\n\ndef test_high():\n    assert clamp(5, 3) == 3\n",
    );
    let markdown = repo.scratch().join("summary.md");

    let result = call(
        &repo,
        json!({"markdown": markdown, "commit": "abc1234", "only": ["scan", "prove", "mutate"]}),
    );

    assert_eq!(result["isError"], false);
    let report = report(&result);
    assert_eq!(report["gate"]["status"], "pass", "{report:#}");
    assert_eq!(report["gate"]["exit_code"], 0);
    assert_eq!(report["tests"][0]["verdict"], "assertion");
    assert_eq!(report["tiers"], json!(["scan", "prove", "mutate"]));
    let summary = std::fs::read_to_string(&markdown).unwrap();
    assert!(summary.contains("abc1234"), "{summary}");
}

#[test]
fn a_failing_gate_returns_the_report_not_an_error() {
    let repo = repo();
    repo.write(
        "test_new.py",
        "import app\n\n\ndef test_exists():\n    assert callable(app.clamp)\n",
    );

    let result = call(&repo, json!({}));

    assert_eq!(result["isError"], false);
    let report = report(&result);
    assert_eq!(report["gate"]["status"], "fail", "{report:#}");
    assert_eq!(report["gate"]["exit_code"], 1);
}

#[test]
fn a_check_that_cannot_run_returns_the_error_report() {
    let repo = Fixture::new();
    repo.write("app.py", "x = 1\n");
    repo.commit_all("init");

    let result = call(&repo, json!({}));

    assert_eq!(result["isError"], true);
    let report = report(&result);
    assert_eq!(report["gate"]["status"], "error");
    assert_eq!(report["gate"]["exit_code"], 2);
    assert!(
        report["gate"]["reasons"][0]
            .as_str()
            .unwrap()
            .contains("titer init"),
        "{report:#}"
    );
}

#[test]
fn the_server_handles_several_calls_in_one_session() {
    let repo = repo();
    repo.write(
        "test_new.py",
        "from app import clamp\n\n\ndef test_high():\n    assert clamp(5, 3) == 3\n",
    );
    let mut requests = initialize();
    for id in 1..=2 {
        requests.push(
            json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {
                "name": "check", "arguments": {"only": ["scan"]},
            }}),
        );
    }

    let replies = session(&repo, &requests);

    assert_eq!(replies.len(), 3);
    for reply in &replies[1..] {
        assert_eq!(
            reply["result"]["structuredContent"]["gate"]["status"],
            "pass"
        );
    }
}
