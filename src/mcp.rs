//! `titer mcp`: serve `check` as a tool to MCP clients, as newline-delimited JSON-RPC 2.0
//! over stdio.

use std::fs::File;
use std::io::{BufRead, BufWriter, Write};
use std::os::fd::FromRawFd;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::check::{self, CheckOptions};
use crate::report::{GateStatus, Tier};
use crate::summary::Outputs;

/// Protocol versions this server speaks, newest first.
const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

const TOOL: &str = "check";

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// The `check` tool's arguments. Each one is the `titer check` flag of the same name; the
/// result is always the JSON report.
#[derive(Deserialize, JsonSchema, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct CheckParams {
    /// The base ref. Defaults to `base` in titer.toml, then the remote default branch.
    pub base: Option<String>,
    /// Run only these tiers.
    pub only: Option<Vec<Tier>>,
    /// Check only these runners from titer.toml and return a partial report for `titer merge`.
    pub runner: Option<Vec<String>>,
    /// Deadline for each runner's mutation, counted from the start of its pass, for example
    /// 120s or 3m. Canary, mutant, and follow-up runs stop at it. The head and base runs keep
    /// their own timeouts.
    pub budget: Option<String>,
    /// Mutation workers. Defaults to a value sized from cores and memory.
    pub workers: Option<u32>,
    /// Agent-written mutants as JSON lines.
    pub mutants: Option<PathBuf>,
    /// A coverage file for CRAP: lcov, cobertura XML, or coverage.py JSON.
    pub coverage: Option<PathBuf>,
    /// Also write a Markdown summary to this file, for a CI job summary or PR comment.
    pub markdown: Option<PathBuf>,
    /// Link file locations in the Markdown summary under this URL, such as
    /// https://github.com/owner/repo/blob/<sha>. Requires markdown.
    pub link_base: Option<String>,
    /// The commit the Markdown summary describes, named in its heading. Requires markdown.
    pub commit: Option<String>,
    /// Also write GitHub workflow commands that annotate the diff to this file.
    pub annotations: Option<PathBuf>,
}

impl CheckParams {
    fn into_options(self) -> Result<(CheckOptions, Outputs), String> {
        if self.markdown.is_none() {
            for (name, value) in [("link_base", &self.link_base), ("commit", &self.commit)] {
                if value.is_some() {
                    return Err(format!("{name} requires markdown"));
                }
            }
        }
        let budget = self
            .budget
            .map(|text| {
                humantime::parse_duration(&text)
                    .map_err(|e| format!("invalid budget {text:?}: {e}"))
            })
            .transpose()?;
        let options = CheckOptions {
            base: self.base,
            tiers: self.only.unwrap_or_else(|| Tier::ALL.to_vec()),
            budget,
            workers: self.workers,
            mutants: self.mutants,
            coverage: self.coverage,
            runners: self.runner.unwrap_or_default(),
        };
        let outputs = Outputs {
            markdown: self.markdown,
            link_base: self.link_base,
            commit: self.commit,
            annotations: self.annotations,
        };
        Ok((options, outputs))
    }
}

/// Serves requests from stdin until it closes. Checks run in the current directory.
pub fn serve() -> anyhow::Result<()> {
    let protocol = take_stdout()?;
    let cwd = std::env::current_dir().context("cannot read the current directory")?;
    let stdin = std::io::stdin().lock();
    let mut out = BufWriter::new(protocol);
    for line in stdin.lines() {
        let line = line.context("cannot read stdin")?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(response) = handle(&cwd, &line) {
            serde_json::to_writer(&mut out, &response)?;
            out.write_all(b"\n")?;
            out.flush()?;
        }
    }
    Ok(())
}

/// Moves the real stdout to a private descriptor and points fd 1 at stderr, so that a
/// stray print or an inherited child stdout cannot corrupt the protocol stream.
fn take_stdout() -> anyhow::Result<File> {
    std::io::stdout().flush()?;
    // SAFETY: dup and dup2 on the standard descriptors; the File owns the new descriptor.
    unsafe {
        let fd = libc::dup(1);
        if fd < 0 || libc::dup2(2, 1) < 0 {
            return Err(std::io::Error::last_os_error()).context("cannot redirect stdout");
        }
        Ok(File::from_raw_fd(fd))
    }
}

/// The response to one message, or None for a notification.
pub fn handle(cwd: &Path, line: &str) -> Option<Value> {
    let message: Value = match serde_json::from_str(line) {
        Ok(message) => message,
        Err(e) => return Some(error(Value::Null, PARSE_ERROR, format!("parse error: {e}"))),
    };
    let id = message.get("id").cloned();
    // MCP ids are strings or numbers; any other id cannot be echoed back.
    let valid_id = id
        .as_ref()
        .filter(|id| id.is_string() || id.is_number())
        .cloned();
    let method = message.get("method").and_then(Value::as_str);
    // A response from the client, which this server never asks for, needs no reply.
    if method.is_none()
        && valid_id.is_some()
        && (message.get("result").is_some() || message.get("error").is_some())
    {
        return None;
    }
    let invalid = |reason: &str| {
        let id = valid_id.clone().unwrap_or(Value::Null);
        Some(error(
            id,
            INVALID_REQUEST,
            format!("invalid request: {reason}"),
        ))
    };
    if !message.is_object() {
        return invalid("not a JSON object");
    }
    if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return invalid("jsonrpc must be \"2.0\"");
    }
    if id.is_some() && valid_id.is_none() {
        return invalid("id must be a string or a number");
    }
    let Some(method) = method else {
        return invalid("method must be a string");
    };
    let id = valid_id?;
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        "initialize" => Ok(initialize(&params)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": [tool()] })),
        "tools/call" => call(cwd, params),
        _ => Err((METHOD_NOT_FOUND, format!("method not found: {method}"))),
    };
    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message)) => error(id, code, message),
    })
}

fn error(id: Value, code: i64, message: String) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn initialize(params: &Value) -> Value {
    let requested = params.get("protocolVersion").and_then(Value::as_str);
    let version = PROTOCOL_VERSIONS
        .into_iter()
        .find(|v| Some(*v) == requested)
        .unwrap_or(PROTOCOL_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": { "name": "titer", "version": env!("CARGO_PKG_VERSION") },
    })
}

/// The `check` tool's definition.
pub fn tool() -> Value {
    let mut input = serde_json::to_value(schemars::schema_for!(CheckParams)).expect("schema");
    if let Some(input) = input.as_object_mut() {
        input.remove("$schema");
        input.remove("title");
        input.remove("description");
    }
    let mut output = crate::report::schema();
    if let Some(output) = output.as_object_mut() {
        output.remove("$schema");
    }
    json!({
        "name": TOOL,
        "title": "titer check",
        "description": "Check whether the tests in the change against the base ref test the change. \
            Returns the JSON report; gate.exit_code is 0 when the gate passes, 1 when it fails, \
            and 2 when the check could not run.",
        "inputSchema": input,
        "outputSchema": output,
    })
}

fn call(cwd: &Path, params: Value) -> Result<Value, (i64, String)> {
    let name = params.get("name").and_then(Value::as_str);
    if name != Some(TOOL) {
        return Err((
            INVALID_PARAMS,
            format!("unknown tool: {}", name.unwrap_or("<none>")),
        ));
    }
    let arguments = match params.get("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(arguments) => arguments.clone(),
    };
    let parsed = serde_json::from_value::<CheckParams>(arguments)
        .map_err(|e| format!("invalid arguments: {e}"))
        .and_then(CheckParams::into_options);
    let (options, outputs) = match parsed {
        Ok(parsed) => parsed,
        Err(message) => return Ok(tool_error(message)),
    };
    let report = check::report(cwd, &options);
    if let Err(e) = outputs.write(&report) {
        return Ok(tool_error(format!("{e:#}")));
    }
    let text = serde_json::to_string_pretty(&report).expect("report serializes");
    Ok(json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": report,
        "isError": report.gate.status == GateStatus::Error,
    }))
}

fn tool_error(message: String) -> Value {
    json!({ "content": [{ "type": "text", "text": message }], "isError": true })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(line: &str) -> Value {
        handle(Path::new("."), line).expect("a response")
    }

    #[test]
    fn initialize_echoes_a_supported_version_and_offers_tools() {
        let r = reply(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
        );
        assert_eq!(r["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(r["result"]["capabilities"], json!({ "tools": {} }));
    }

    #[test]
    fn initialize_offers_the_newest_version_for_an_unknown_one() {
        let r = reply(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
        );
        assert_eq!(r["result"]["protocolVersion"], PROTOCOL_VERSIONS[0]);
    }

    #[test]
    fn notifications_and_client_responses_get_no_reply() {
        let cwd = Path::new(".");
        assert!(
            handle(
                cwd,
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#
            )
            .is_none()
        );
        assert!(handle(cwd, r#"{"jsonrpc":"2.0","id":7,"result":{}}"#).is_none());
    }

    #[test]
    fn protocol_errors_use_json_rpc_codes() {
        assert_eq!(reply("{not json")["error"]["code"], PARSE_ERROR);
        assert_eq!(reply(r#"[1]"#)["error"]["code"], INVALID_REQUEST);
        assert_eq!(
            reply(r#"{"jsonrpc":"2.0","id":2,"method":"resources/list"}"#)["error"]["code"],
            METHOD_NOT_FOUND
        );
        let r = reply(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"x"}}"#);
        assert_eq!(r["error"]["code"], INVALID_PARAMS);
    }

    #[test]
    fn malformed_envelopes_are_invalid_requests() {
        let cases = [
            (r#"{"id":1,"method":"ping"}"#, json!(1)),
            (r#"{"jsonrpc":"9.0","id":"a","method":"ping"}"#, json!("a")),
            (r#"{"jsonrpc":2,"id":1,"method":"ping"}"#, json!(1)),
            (r#"{"jsonrpc":"9.0","id":{},"method":"ping"}"#, Value::Null),
            (r#"{"jsonrpc":"2.0","id":{},"method":"ping"}"#, Value::Null),
            (r#"{"jsonrpc":"2.0","id":[1],"method":"ping"}"#, Value::Null),
            (
                r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#,
                Value::Null,
            ),
            (
                r#"{"jsonrpc":"2.0","id":true,"method":"ping"}"#,
                Value::Null,
            ),
            (r#"{"jsonrpc":"2.0","id":1,"method":7}"#, json!(1)),
            (
                r#"{"jsonrpc":"2.0","method":"notifications/initialized","id":{}}"#,
                Value::Null,
            ),
            (r#"{"method":"notifications/initialized"}"#, Value::Null),
        ];
        for (line, id) in cases {
            let r = reply(line);
            assert_eq!(r["error"]["code"], INVALID_REQUEST, "{line}: {r}");
            assert_eq!(r["id"], id, "{line}: {r}");
            assert_eq!(r["jsonrpc"], "2.0");
            assert!(r.get("result").is_none(), "{line}: {r}");
        }
    }

    #[test]
    fn string_and_number_ids_are_echoed() {
        assert_eq!(
            reply(r#"{"jsonrpc":"2.0","id":"x","method":"ping"}"#)["id"],
            "x"
        );
        assert_eq!(
            reply(r#"{"jsonrpc":"2.0","id":4.5,"method":"ping"}"#)["id"],
            4.5
        );
    }

    #[test]
    fn link_base_and_commit_require_markdown() {
        for field in ["link_base", "commit"] {
            let params: CheckParams =
                serde_json::from_value(json!({ field: "x" })).expect("parses");
            assert_eq!(
                params.into_options().unwrap_err(),
                format!("{field} requires markdown")
            );
        }
        let params: CheckParams =
            serde_json::from_value(json!({ "markdown": "m.md", "commit": "abc" })).unwrap();
        assert!(params.into_options().is_ok());
    }

    #[test]
    fn arguments_map_onto_check_options() {
        let params: CheckParams = serde_json::from_value(json!({
            "base": "main", "only": ["scan", "prove"], "runner": ["py"], "budget": "2m",
            "workers": 3,
        }))
        .unwrap();
        let (options, _) = params.into_options().unwrap();
        assert_eq!(options.base.as_deref(), Some("main"));
        assert_eq!(options.tiers, vec![Tier::Scan, Tier::Prove]);
        assert_eq!(options.runners, ["py"]);
        assert_eq!(options.budget, Some(std::time::Duration::from_secs(120)));
        assert_eq!(options.workers, Some(3));
    }

    #[test]
    fn invalid_arguments_are_a_tool_error_not_a_protocol_error() {
        for arguments in [json!({ "budget": "soon" }), json!({ "json": true })] {
            let r = call(
                Path::new("."),
                json!({ "name": "check", "arguments": arguments }),
            )
            .expect("a tool result");
            assert_eq!(r["isError"], true, "{r}");
        }
    }
}
