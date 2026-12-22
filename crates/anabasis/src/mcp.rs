//! Native Model Context Protocol (MCP) server over stdio JSON-RPC 2.0 (`anabasis mcp`).
//!
//! Pure Rust implementation using only `std::io` + `serde_json` (zero extra crates).
//! Supports both newline-delimited JSON (MCP stdio standard) and LSP-style
//! `Content-Length: N\r\n\r\n` framing automatically per incoming message.
//!
//! All 13 `anabasis_*` tools dispatch directly in-process to the underlying Rust
//! modules (zero shell invocation / command concatenation), and all textual outputs
//! are scrubbed through [`crate::redact`].

use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::cli::{
    self, EXIT_FAIL, EXIT_INVALID_INPUT, EXIT_OK, load_workbench, resolve_synthesize_context,
    spec_parent_dir,
};
use crate::explore::{
    DEFAULT_EXPLORE_CONCURRENCY, DEFAULT_EXPLORE_ITERATIONS, DEFAULT_EXPLORE_MAX_BUGS,
    DEFAULT_EXPLORE_MAX_DEPTH, DEFAULT_EXPLORE_SEED, DEFAULT_EXPLORE_SHRINK_BUDGET, ExploreOptions,
};
use crate::lifecycle::RunOnceOptions;
use crate::mutant_suite::MutantSuiteOptions;
use crate::pr_proof::{self, PrProofOptions};
use crate::redact;
use crate::setup::{AgentsTarget, SetupOptions};
use crate::spec::ReproductionSpec;
use crate::suite::SuiteOptions;
use crate::synthesize::{
    DEFAULT_SYNTH_MAX_DEPTH, DEFAULT_SYNTH_MAX_STATES, SynthesizeMode, SynthesizeOptions,
};

/// MCP protocol version advertised during `initialize`.
pub const PROTOCOL_VERSION: &str = "2024-11-05";

/// Maximum accepted single JSON-RPC message body size (16 MiB).
const MAX_MCP_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// JSON-RPC 2.0 standard error codes.
const ERR_PARSE_ERROR: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;

/// Canonical list of all 13 MCP tool names exposed by `anabasis mcp`.
pub const TOOL_NAMES: &[&str] = &[
    "anabasis_doctor",
    "anabasis_validate",
    "anabasis_setup",
    "anabasis_run",
    "anabasis_suite",
    "anabasis_pair",
    "anabasis_mutant",
    "anabasis_mutant_suite",
    "anabasis_synthesize",
    "anabasis_explore",
    "anabasis_check",
    "anabasis_pr_proof",
    "anabasis_down",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Framing {
    Newline,
    ContentLength,
}

enum ReadOutcome {
    Eof,
    Message(Framing, String),
    ParseError(Framing, String),
}

/// Runs the native MCP stdio JSON-RPC 2.0 server until clean EOF on stdin.
pub fn run_stdio() -> Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();
    serve(&mut reader, &mut writer)
}

/// Serves MCP JSON-RPC 2.0 requests from `reader` and writes responses to `writer`.
pub fn serve<R: BufRead, W: Write>(reader: &mut R, writer: &mut W) -> Result<()> {
    loop {
        match read_frame(reader)? {
            ReadOutcome::Eof => return Ok(()),
            ReadOutcome::ParseError(framing, detail) => {
                let err_resp = jsonrpc_error(Value::Null, ERR_PARSE_ERROR, &detail);
                write_frame(writer, framing, &err_resp)?;
            }
            ReadOutcome::Message(framing, raw) => {
                if let Some(resp) = handle_raw_message(&raw) {
                    write_frame(writer, framing, &resp)?;
                }
            }
        }
    }
}

fn read_frame<R: BufRead>(reader: &mut R) -> Result<ReadOutcome> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .context("failed to read from MCP stdin")?;
        if n == 0 {
            return Ok(ReadOutcome::Eof);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.trim().is_empty() {
            continue;
        }
        if trimmed.len() > MAX_MCP_MESSAGE_BYTES {
            return Ok(ReadOutcome::ParseError(
                Framing::Newline,
                format!("message exceeds maximum size of {MAX_MCP_MESSAGE_BYTES} bytes"),
            ));
        }

        let leading = trimmed.trim_start();
        if leading.starts_with('{') || leading.starts_with('[') {
            return Ok(ReadOutcome::Message(Framing::Newline, leading.to_string()));
        }

        // Check for LSP-style `Content-Length: N\r\n\r\n` header block.
        if let Some((header_name, header_val)) = trimmed.split_once(':') {
            let mut content_length: Option<usize> = None;
            let mut parse_err: Option<String> = None;

            if header_name.trim().eq_ignore_ascii_case("content-length") {
                match header_val.trim().parse::<usize>() {
                    Ok(v) => content_length = Some(v),
                    Err(_) => {
                        parse_err = Some(format!(
                            "invalid Content-Length header value '{}'",
                            header_val.trim()
                        ));
                    }
                }
            } else if !header_name.trim().eq_ignore_ascii_case("content-type") {
                // Not a recognized framing header; pass through so JSON parser emits -32700.
                return Ok(ReadOutcome::Message(Framing::Newline, trimmed.to_string()));
            }

            // Read remaining header lines until empty separator line.
            loop {
                line.clear();
                let h = reader
                    .read_line(&mut line)
                    .context("failed to read MCP header line")?;
                if h == 0 {
                    return Ok(ReadOutcome::Eof);
                }
                let hdr = line.trim_end_matches(['\r', '\n']);
                if hdr.is_empty() {
                    break;
                }
                if let Some((k, v)) = hdr.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    match v.trim().parse::<usize>() {
                        Ok(val) => content_length = Some(val),
                        Err(_) => {
                            parse_err = Some(format!(
                                "invalid Content-Length header value '{}'",
                                v.trim()
                            ));
                        }
                    }
                }
            }

            if let Some(err_msg) = parse_err {
                return Ok(ReadOutcome::ParseError(Framing::ContentLength, err_msg));
            }
            let Some(len) = content_length else {
                return Ok(ReadOutcome::ParseError(
                    Framing::ContentLength,
                    "missing Content-Length header".to_string(),
                ));
            };
            if len > MAX_MCP_MESSAGE_BYTES {
                return Ok(ReadOutcome::ParseError(
                    Framing::ContentLength,
                    format!(
                        "Content-Length {len} exceeds maximum size of {MAX_MCP_MESSAGE_BYTES} bytes"
                    ),
                ));
            }

            let mut buf = vec![0u8; len];
            if let Err(err) = reader.read_exact(&mut buf) {
                if err.kind() == io::ErrorKind::UnexpectedEof {
                    return Ok(ReadOutcome::Eof);
                }
                return Err(err).context("failed to read Content-Length payload");
            }
            match String::from_utf8(buf) {
                Ok(body) => return Ok(ReadOutcome::Message(Framing::ContentLength, body)),
                Err(err) => {
                    return Ok(ReadOutcome::ParseError(
                        Framing::ContentLength,
                        format!("invalid UTF-8 in JSON-RPC payload: {err}"),
                    ));
                }
            }
        }

        // Unrecognized non-JSON line: emit JSON-RPC parse error.
        return Ok(ReadOutcome::Message(Framing::Newline, trimmed.to_string()));
    }
}

fn write_frame<W: Write>(writer: &mut W, framing: Framing, payload: &Value) -> Result<()> {
    let encoded = serde_json::to_string(payload).context("failed to serialize MCP response")?;
    match framing {
        Framing::Newline => {
            writer
                .write_all(encoded.as_bytes())
                .context("failed to write MCP response")?;
            writer
                .write_all(b"\n")
                .context("failed to write MCP newline")?;
        }
        Framing::ContentLength => {
            write!(writer, "Content-Length: {}\r\n\r\n", encoded.len())
                .context("failed to write MCP Content-Length header")?;
            writer
                .write_all(encoded.as_bytes())
                .context("failed to write MCP payload")?;
        }
    }
    writer.flush().context("failed to flush MCP stdout")?;
    Ok(())
}

/// Processes a single raw JSON-RPC 2.0 message string and returns an optional response.
/// Returns `None` for notifications (messages without an `"id"` field).
pub fn handle_raw_message(raw: &str) -> Option<Value> {
    let parsed: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(err) => {
            return Some(jsonrpc_error(
                Value::Null,
                ERR_PARSE_ERROR,
                &format!("parse error: {err}"),
            ));
        }
    };

    let Some(obj) = parsed.as_object() else {
        return Some(jsonrpc_error(
            Value::Null,
            ERR_INVALID_REQUEST,
            "invalid request: JSON-RPC message must be an object",
        ));
    };

    let id = obj.get("id").cloned();

    let jsonrpc = obj.get("jsonrpc").and_then(Value::as_str);
    if jsonrpc != Some("2.0") {
        return id.map(|req_id| {
            jsonrpc_error(
                req_id,
                ERR_INVALID_REQUEST,
                "invalid request: 'jsonrpc' must be \"2.0\"",
            )
        });
    }

    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return id.map(|req_id| {
            jsonrpc_error(
                req_id,
                ERR_INVALID_REQUEST,
                "invalid request: missing string 'method'",
            )
        });
    };

    let params = obj.get("params").cloned().unwrap_or(Value::Null);

    // Notifications (no `id`) never produce a response under JSON-RPC 2.0.
    let Some(req_id) = id else {
        // Known notifications (`notifications/initialized`, `notifications/cancelled`, etc.)
        // are accepted silently.
        let _ = (method, params);
        return None;
    };

    match method {
        "initialize" => Some(jsonrpc_result(
            req_id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "anabasis",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        )),
        "notifications/initialized" => Some(jsonrpc_result(req_id, json!({}))),
        "ping" => Some(jsonrpc_result(req_id, json!({}))),
        "tools/list" => Some(jsonrpc_result(
            req_id,
            json!({
                "tools": list_tools()
            }),
        )),
        "tools/call" => Some(handle_tools_call(req_id, params)),
        other => Some(jsonrpc_error(
            req_id,
            ERR_METHOD_NOT_FOUND,
            &format!("method not found: '{other}'"),
        )),
    }
}

fn jsonrpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": redact::redact_text(message)
        }
    })
}

fn handle_tools_call(id: Value, params: Value) -> Value {
    let Some(params_obj) = params.as_object() else {
        return jsonrpc_error(
            id,
            ERR_INVALID_PARAMS,
            "invalid params: 'params' must be an object with 'name' and optional 'arguments'",
        );
    };

    let Some(tool_name) = params_obj.get("name").and_then(Value::as_str) else {
        return jsonrpc_error(
            id,
            ERR_INVALID_PARAMS,
            "invalid params: missing string 'name'",
        );
    };

    let args_val = match params_obj.get("arguments") {
        None | Some(Value::Null) => Value::Object(serde_json::Map::new()),
        Some(v @ Value::Object(_)) => v.clone(),
        Some(_) => {
            return jsonrpc_error(
                id,
                ERR_INVALID_PARAMS,
                "invalid params: 'arguments' must be a JSON object",
            );
        }
    };

    match dispatch_tool(tool_name, args_val) {
        Err(ToolDispatchError::UnknownTool(name)) => jsonrpc_error(
            id,
            ERR_INVALID_PARAMS,
            &format!("invalid params: unknown tool '{name}'"),
        ),
        Err(ToolDispatchError::InvalidArgs(msg)) => jsonrpc_error(
            id,
            ERR_INVALID_PARAMS,
            &format!("invalid params for '{tool_name}': {msg}"),
        ),
        Ok(outcome) => {
            let envelope = match outcome {
                ToolExecution::Completed { exit_code, payload } => json!({
                    "tool": tool_name,
                    "exit_code": exit_code,
                    "result": payload
                }),
                ToolExecution::Failed { exit_code, error } => json!({
                    "tool": tool_name,
                    "exit_code": exit_code,
                    "error": error
                }),
            };
            let exit_code = envelope["exit_code"]
                .as_u64()
                .unwrap_or(EXIT_INVALID_INPUT as u64);
            let safe_envelope = redact::value(&envelope, &[]);
            let rendered = serde_json::to_string_pretty(&safe_envelope)
                .unwrap_or_else(|e| format!("{{\"error\": \"serialization error: {e}\"}}"));
            let safe_text = redact::redact_text(&rendered);

            jsonrpc_result(
                id,
                json!({
                    "content": [
                        {
                            "type": "text",
                            "text": safe_text
                        }
                    ],
                    "isError": exit_code != 0
                }),
            )
        }
    }
}

enum ToolDispatchError {
    UnknownTool(String),
    InvalidArgs(String),
}

enum ToolExecution {
    Completed { exit_code: u8, payload: Value },
    Failed { exit_code: u8, error: String },
}

fn parse_args<T: for<'de> Deserialize<'de>>(
    val: Value,
) -> std::result::Result<T, ToolDispatchError> {
    serde_json::from_value(val).map_err(|e| ToolDispatchError::InvalidArgs(e.to_string()))
}

fn finish_tool(res: Result<(u8, Value)>) -> ToolExecution {
    match res {
        Ok((exit_code, payload)) => ToolExecution::Completed { exit_code, payload },
        Err(err) => ToolExecution::Failed {
            exit_code: EXIT_INVALID_INPUT,
            error: redact::redact_text(&format!("{err:#}")),
        },
    }
}

fn check_slots(slots: Option<u8>) -> Result<()> {
    if let Some(0) = slots {
        bail!("slots must be at least 1");
    }
    Ok(())
}

// -----------------------------------------------------------------------------
// Typed argument structs for all 13 tools (deny_unknown_fields -> -32602)
// -----------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkbenchArgs {
    #[serde(default)]
    config: Option<PathBuf>,
    #[serde(default)]
    workdir: Option<PathBuf>,
    #[serde(default)]
    repo: Option<PathBuf>,
    #[serde(default)]
    slots: Option<u8>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ValidateArgs {
    #[serde(flatten)]
    wb: WorkbenchArgs,
    #[serde(default)]
    target: Option<PathBuf>,
    #[serde(default)]
    no_formal: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetupArgs {
    #[serde(default)]
    dir: Option<PathBuf>,
    #[serde(default)]
    agents: Option<AgentsTarget>,
    #[serde(default)]
    mcp: bool,
    #[serde(default)]
    level: Option<u8>,
    #[serde(default)]
    force: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunArgs {
    #[serde(flatten)]
    wb: WorkbenchArgs,
    spec: PathBuf,
    #[serde(default)]
    sha: Option<String>,
    #[serde(default)]
    out: Option<PathBuf>,
    #[serde(default)]
    no_formal: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SuiteArgs {
    #[serde(flatten)]
    wb: WorkbenchArgs,
    dir: PathBuf,
    #[serde(default)]
    sha: Option<String>,
    #[serde(default = "default_parallel")]
    parallel: u8,
    #[serde(default)]
    budget_min: Option<u64>,
    #[serde(default)]
    out: Option<PathBuf>,
    #[serde(default)]
    no_formal: bool,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    list: bool,
}

fn default_parallel() -> u8 {
    1
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PairArgs {
    #[serde(flatten)]
    wb: WorkbenchArgs,
    spec: PathBuf,
    before: String,
    after: String,
    #[serde(default)]
    source: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MutantArgs {
    #[serde(flatten)]
    wb: WorkbenchArgs,
    spec: PathBuf,
    mutant: PathBuf,
    #[serde(default)]
    sha: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MutantSuiteArgs {
    #[serde(flatten)]
    wb: WorkbenchArgs,
    spec: PathBuf,
    mutants: PathBuf,
    #[serde(default)]
    sha: Option<String>,
    #[serde(default)]
    out: Option<PathBuf>,
    #[serde(default)]
    min_formal_score: Option<f64>,
    #[serde(default)]
    min_score: Option<f64>,
    #[serde(default)]
    budget_min: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SynthesizeArgs {
    #[serde(default)]
    config: Option<PathBuf>,
    #[serde(default)]
    repo: Option<PathBuf>,
    #[serde(default)]
    spec: Option<PathBuf>,
    #[serde(default)]
    cfg: Option<PathBuf>,
    map: PathBuf,
    #[serde(default)]
    out: Option<PathBuf>,
    #[serde(default)]
    mode: Option<SynthesizeMode>,
    #[serde(default)]
    target_action: Option<String>,
    #[serde(default)]
    suite: Option<PathBuf>,
    #[serde(default = "default_synth_max_states")]
    max_states: usize,
    #[serde(default = "default_synth_max_depth")]
    max_depth: usize,
    #[serde(default)]
    concurrent: bool,
}

fn default_synth_max_states() -> usize {
    DEFAULT_SYNTH_MAX_STATES
}

fn default_synth_max_depth() -> usize {
    DEFAULT_SYNTH_MAX_DEPTH
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExploreArgs {
    #[serde(flatten)]
    wb: WorkbenchArgs,
    spec: PathBuf,
    #[serde(default)]
    cfg: Option<PathBuf>,
    map: PathBuf,
    #[serde(default)]
    sha: Option<String>,
    #[serde(default = "default_explore_iterations")]
    iterations: usize,
    #[serde(default = "default_explore_max_depth")]
    max_depth: usize,
    #[serde(default = "default_explore_seed")]
    seed: u64,
    #[serde(default = "default_explore_concurrency")]
    concurrency: f64,
    #[serde(default = "default_explore_max_bugs")]
    max_bugs: usize,
    #[serde(default = "default_explore_shrink_budget")]
    shrink_budget: usize,
    #[serde(default)]
    interleave: usize,
    #[serde(default)]
    out: Option<PathBuf>,
}

fn default_explore_iterations() -> usize {
    DEFAULT_EXPLORE_ITERATIONS
}
fn default_explore_max_depth() -> usize {
    DEFAULT_EXPLORE_MAX_DEPTH
}
fn default_explore_seed() -> u64 {
    DEFAULT_EXPLORE_SEED
}
fn default_explore_concurrency() -> f64 {
    DEFAULT_EXPLORE_CONCURRENCY
}
fn default_explore_max_bugs() -> usize {
    DEFAULT_EXPLORE_MAX_BUGS
}
fn default_explore_shrink_budget() -> usize {
    DEFAULT_EXPLORE_SHRINK_BUDGET
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckArgs {
    #[serde(default)]
    spec: Option<PathBuf>,
    #[serde(default)]
    cfg: Option<PathBuf>,
    #[serde(default)]
    manifest: Option<PathBuf>,
    #[serde(default)]
    names: Vec<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    exclude_tags: Vec<String>,
    #[serde(default)]
    dirs: Vec<String>,
    #[serde(default)]
    shard: Option<String>,
    #[serde(default = "default_check_jobs")]
    jobs: usize,
    #[serde(default)]
    workers: Option<usize>,
    #[serde(default)]
    timeout_s: Option<u64>,
    #[serde(default)]
    max_states: Option<u64>,
    #[serde(default)]
    budget_min: Option<u64>,
    #[serde(default)]
    deadlock: bool,
    #[serde(default)]
    out: Option<PathBuf>,
}

fn default_check_jobs() -> usize {
    1
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PrProofArgs {
    #[serde(default)]
    verify: Option<PathBuf>,
    #[serde(default)]
    suite: Option<PathBuf>,
    #[serde(default)]
    baseline_suite: Option<PathBuf>,
    #[serde(default)]
    pairs: Vec<PathBuf>,
    #[serde(default)]
    mutants: Vec<PathBuf>,
    #[serde(default)]
    mutant_suites: Vec<PathBuf>,
    #[serde(default)]
    explore: Option<PathBuf>,
    #[serde(default)]
    sha: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    no_formal_regression: bool,
    #[serde(default)]
    out: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DownArgs {
    #[serde(flatten)]
    wb: WorkbenchArgs,
    #[serde(default)]
    slot: Option<u8>,
}

// -----------------------------------------------------------------------------
// In-process tool dispatcher
// -----------------------------------------------------------------------------

fn dispatch_tool(
    name: &str,
    args_val: Value,
) -> std::result::Result<ToolExecution, ToolDispatchError> {
    match name {
        "anabasis_doctor" => {
            let args: WorkbenchArgs = parse_args(args_val)?;
            Ok(finish_tool(exec_doctor(args)))
        }
        "anabasis_validate" => {
            let args: ValidateArgs = parse_args(args_val)?;
            Ok(finish_tool(exec_validate(args)))
        }
        "anabasis_setup" => {
            let args: SetupArgs = parse_args(args_val)?;
            Ok(finish_tool(exec_setup(args)))
        }
        "anabasis_run" => {
            let args: RunArgs = parse_args(args_val)?;
            Ok(finish_tool(exec_run(args)))
        }
        "anabasis_suite" => {
            let args: SuiteArgs = parse_args(args_val)?;
            Ok(finish_tool(exec_suite(args)))
        }
        "anabasis_pair" => {
            let args: PairArgs = parse_args(args_val)?;
            Ok(finish_tool(exec_pair(args)))
        }
        "anabasis_mutant" => {
            let args: MutantArgs = parse_args(args_val)?;
            Ok(finish_tool(exec_mutant(args)))
        }
        "anabasis_mutant_suite" => {
            let args: MutantSuiteArgs = parse_args(args_val)?;
            Ok(finish_tool(exec_mutant_suite(args)))
        }
        "anabasis_synthesize" => {
            let args: SynthesizeArgs = parse_args(args_val)?;
            Ok(finish_tool(exec_synthesize(args)))
        }
        "anabasis_explore" => {
            let args: ExploreArgs = parse_args(args_val)?;
            Ok(finish_tool(exec_explore(args)))
        }
        "anabasis_check" => {
            let args: CheckArgs = parse_args(args_val)?;
            Ok(finish_tool(exec_check(args)))
        }
        "anabasis_pr_proof" => {
            let args: PrProofArgs = parse_args(args_val)?;
            Ok(finish_tool(exec_pr_proof(args)))
        }
        "anabasis_down" => {
            let args: DownArgs = parse_args(args_val)?;
            Ok(finish_tool(exec_down(args)))
        }
        unknown => Err(ToolDispatchError::UnknownTool(unknown.to_string())),
    }
}

fn exec_doctor(args: WorkbenchArgs) -> Result<(u8, Value)> {
    check_slots(args.slots)?;
    let config_path = args
        .config
        .clone()
        .unwrap_or_else(|| PathBuf::from("anabasis.yaml"));
    let workbench = load_workbench(args.config, args.workdir, args.repo, args.slots)?;
    let report = cli::run_doctor(&workbench, &config_path);
    let code = if report.healthy { EXIT_OK } else { EXIT_FAIL };
    let val = serde_json::to_value(&report).context("failed to serialize doctor report")?;
    Ok((code, val))
}

fn exec_validate(args: ValidateArgs) -> Result<(u8, Value)> {
    check_slots(args.wb.slots)?;
    let config_path = args
        .wb
        .config
        .clone()
        .unwrap_or_else(|| PathBuf::from("anabasis.yaml"));
    let workbench = load_workbench(args.wb.config, args.wb.workdir, args.wb.repo, args.wb.slots)?;
    let summary = cli::validate_target(
        &workbench,
        &config_path,
        args.target.as_deref(),
        args.no_formal,
    )?;
    let val = serde_json::to_value(&summary).context("failed to serialize validate summary")?;
    Ok((EXIT_OK, val))
}

fn exec_setup(args: SetupArgs) -> Result<(u8, Value)> {
    let opts = SetupOptions {
        dir: args.dir.unwrap_or_else(|| PathBuf::from(".")),
        agents: args.agents.unwrap_or_default(),
        mcp: args.mcp,
        level: args.level.unwrap_or(1),
        force: args.force,
    };
    let summary = crate::setup::setup_project(&opts)?;
    let val = serde_json::to_value(&summary).context("failed to serialize setup summary")?;
    Ok((EXIT_OK, val))
}

fn exec_run(args: RunArgs) -> Result<(u8, Value)> {
    check_slots(args.wb.slots)?;
    let workbench = load_workbench(args.wb.config, args.wb.workdir, args.wb.repo, args.wb.slots)?;
    if let Some(sha_ref) = &args.sha
        && workbench.repo.is_none()
    {
        bail!(
            "'anabasis_run' with sha '{sha_ref}' requires Level 2 configuration with 'repo' (or repo parameter)"
        );
    }
    let spec = ReproductionSpec::load(&args.spec)?;
    spec.validate_against_config(&workbench.config)?;
    let spec_dir = spec_parent_dir(&args.spec);
    let result = workbench.run_once(
        &spec,
        RunOnceOptions {
            sha: args.sha.as_deref(),
            out_dir: args.out.as_deref(),
            spec_dir: Some(spec_dir),
            skip_formal: args.no_formal,
            ..RunOnceOptions::default()
        },
    )?;
    let code = result.outcome.exit_code();
    let val = serde_json::to_value(&result).context("failed to serialize run result")?;
    Ok((code, val))
}

fn exec_suite(args: SuiteArgs) -> Result<(u8, Value)> {
    check_slots(args.wb.slots)?;
    if args.parallel == 0 {
        bail!("parallel must be at least 1");
    }
    let workbench = load_workbench(args.wb.config, args.wb.workdir, args.wb.repo, args.wb.slots)?;
    if args.list {
        let listed = crate::suite::list_suite_specs(&workbench, &args.dir, &args.tags)?;
        let val = serde_json::to_value(&listed).context("failed to serialize suite list")?;
        return Ok((EXIT_OK, val));
    }
    let output = crate::suite::run_suite(
        &workbench,
        &args.dir,
        SuiteOptions {
            sha: args.sha.as_deref(),
            parallel: args.parallel,
            budget_min: args.budget_min,
            budget_override: None,
            out_dir: args.out.as_deref(),
            skip_formal: args.no_formal,
            tags: &args.tags,
        },
    )?;
    let code = output.exit_code();
    let val = serde_json::to_value(&output).context("failed to serialize suite output")?;
    Ok((code, val))
}

fn exec_pair(args: PairArgs) -> Result<(u8, Value)> {
    check_slots(args.wb.slots)?;
    let workbench = load_workbench(args.wb.config, args.wb.workdir, args.wb.repo, args.wb.slots)?;
    if workbench.repo.is_none() {
        bail!("'anabasis_pair' requires Level 2 configuration with 'repo' (or repo parameter)");
    }
    let spec = ReproductionSpec::load(&args.spec)?;
    spec.validate_against_config(&workbench.config)?;
    let spec_dir = spec_parent_dir(&args.spec);
    let output = crate::pair::run_pair(
        &workbench,
        &spec,
        &args.before,
        &args.after,
        args.source.as_deref(),
        Some(spec_dir),
    )?;
    let code = output.verdict.exit_code();
    let val = serde_json::to_value(&output).context("failed to serialize pair output")?;
    Ok((code, val))
}

fn exec_mutant(args: MutantArgs) -> Result<(u8, Value)> {
    check_slots(args.wb.slots)?;
    let workbench = load_workbench(args.wb.config, args.wb.workdir, args.wb.repo, args.wb.slots)?;
    let repo = workbench.repo.clone().ok_or_else(|| {
        anyhow::anyhow!(
            "'anabasis_mutant' requires Level 2 configuration with 'repo' (or repo parameter)"
        )
    })?;
    let spec = ReproductionSpec::load(&args.spec)?;
    spec.validate_against_config(&workbench.config)?;
    let validated_patch =
        crate::mutant::read_and_validate_patch(&args.mutant, &repo, &workbench.config.mutant)?;
    let spec_dir = spec_parent_dir(&args.spec);
    let output = crate::mutant::run_mutant(
        &workbench,
        &spec,
        args.sha.as_deref(),
        validated_patch,
        Some(spec_dir),
    )?;
    let code = output.verdict.exit_code();
    let val = serde_json::to_value(&output).context("failed to serialize mutant output")?;
    Ok((code, val))
}

fn exec_mutant_suite(args: MutantSuiteArgs) -> Result<(u8, Value)> {
    check_slots(args.wb.slots)?;
    let workbench = load_workbench(args.wb.config, args.wb.workdir, args.wb.repo, args.wb.slots)?;
    let output = crate::mutant_suite::run_mutant_suite(
        &workbench,
        &args.spec,
        &args.mutants,
        MutantSuiteOptions {
            sha: args.sha.as_deref(),
            out_dir: args.out.as_deref(),
            min_score: args.min_score,
            min_formal_score: args.min_formal_score,
            budget_min: args.budget_min,
            budget_override: None,
        },
    )?;
    let code = output.exit_code();
    let val = serde_json::to_value(&output).context("failed to serialize mutant suite output")?;
    Ok((code, val))
}

fn exec_synthesize(args: SynthesizeArgs) -> Result<(u8, Value)> {
    let resolved_mode = match args.mode {
        Some(m) => m,
        None if args.suite.is_some() => SynthesizeMode::SuiteUncovered,
        None if args.target_action.is_some() => SynthesizeMode::Action,
        None => SynthesizeMode::Counterexample,
    };
    let (formal_defaults, search_roots) = resolve_synthesize_context(args.config, args.repo)?;
    let report = crate::synthesize::synthesize(&SynthesizeOptions {
        spec: args.spec.as_deref(),
        cfg: args.cfg.as_deref(),
        map: &args.map,
        out: args.out.as_deref(),
        mode: resolved_mode,
        target_action: args.target_action.as_deref(),
        suite: args.suite.as_deref(),
        max_states: args.max_states,
        max_depth: args.max_depth,
        concurrent: args.concurrent,
        formal_defaults: &formal_defaults,
        search_roots: &search_roots,
    })?;
    let val = serde_json::to_value(&report).context("failed to serialize synthesize report")?;
    Ok((EXIT_OK, val))
}

fn exec_explore(args: ExploreArgs) -> Result<(u8, Value)> {
    check_slots(args.wb.slots)?;
    let workbench = load_workbench(args.wb.config, args.wb.workdir, args.wb.repo, args.wb.slots)?;
    let report = crate::explore::run_explore(
        &workbench,
        ExploreOptions {
            spec: &args.spec,
            cfg: args.cfg.as_deref(),
            map: &args.map,
            sha: args.sha.as_deref(),
            iterations: args.iterations,
            max_depth: args.max_depth,
            seed: args.seed,
            concurrency: args.concurrency,
            max_bugs: args.max_bugs,
            shrink_budget: args.shrink_budget,
            interleave: args.interleave,
            out_dir: args.out.as_deref(),
        },
    )?;
    let code = report.exit_code();
    let val = serde_json::to_value(&report).context("failed to serialize explore report")?;
    Ok((code, val))
}

fn exec_check(args: CheckArgs) -> Result<(u8, Value)> {
    let selecting = !args.names.is_empty()
        || !args.tags.is_empty()
        || !args.exclude_tags.is_empty()
        || !args.dirs.is_empty()
        || args.shard.is_some();
    let options = crate::tla_check::CheckOptions {
        selection: crate::tla_check::Selection {
            names: args.names,
            tags: args.tags,
            exclude_tags: args.exclude_tags,
            dirs: args.dirs,
            shard: args
                .shard
                .as_deref()
                .map(crate::tla_check::Shard::parse)
                .transpose()?,
        },
        jobs: args.jobs,
        workers: args.workers,
        timeout_s: args.timeout_s,
        max_states: args.max_states,
        deadlock: args.deadlock,
        budget_min: args.budget_min,
        progress: false,
        budget_override: None,
    };
    let mut output = match (&args.spec, &args.manifest) {
        (Some(spec), None) => {
            if selecting {
                bail!("names, tags, exclude_tags, dirs and shard need a manifest");
            }
            crate::tla_check::run_single(spec, args.cfg.as_deref(), &options)?
        }
        (None, Some(manifest)) => {
            if args.cfg.is_some() {
                bail!("cfg belongs to a single spec, not to a manifest");
            }
            crate::tla_check::run_manifest(manifest, &options)?
        }
        _ => bail!("give either a .tla spec or a manifest"),
    };
    if let Some(dir) = &args.out {
        output.out_dir = Some(dir.clone());
        crate::tla_check::write_outputs(dir, &output)?;
    }
    let code = output.exit_code();
    let val = serde_json::to_value(&output).context("failed to serialize check report")?;
    Ok((code, val))
}

fn exec_pr_proof(args: PrProofArgs) -> Result<(u8, Value)> {
    if let Some(verify_path) = args.verify {
        if args.suite.is_some()
            || args.baseline_suite.is_some()
            || !args.pairs.is_empty()
            || !args.mutants.is_empty()
            || !args.mutant_suites.is_empty()
            || args.explore.is_some()
            || args.sha.is_some()
            || args.title.is_some()
            || args.no_formal_regression
            || args.out.is_some()
        {
            bail!("'verify' cannot be combined with pr-proof build parameters");
        }
        let verification = pr_proof::verify_pr_proof(&verify_path)?;
        let code = verification.exit_code();
        let val = serde_json::to_value(&verification)
            .context("failed to serialize pr-proof verification")?;
        return Ok((code, val));
    }

    let bundle = pr_proof::build_pr_proof(&PrProofOptions {
        suite: args.suite,
        baseline_suite: args.baseline_suite,
        pairs: args.pairs,
        mutants: args.mutants,
        mutant_suites: args.mutant_suites,
        explore: args.explore,
        sha: args.sha,
        title: args.title,
        out_dir: args
            .out
            .unwrap_or_else(|| PathBuf::from(".anabasis/pr-proof")),
        no_formal_regression: args.no_formal_regression,
    })?;
    let code = bundle.exit_code();
    let val = serde_json::to_value(&bundle).context("failed to serialize pr-proof bundle")?;
    Ok((code, val))
}

fn exec_down(args: DownArgs) -> Result<(u8, Value)> {
    check_slots(args.wb.slots)?;
    let workbench = load_workbench(args.wb.config, args.wb.workdir, args.wb.repo, args.wb.slots)?;
    let lines = workbench.down_slots(args.slot)?;
    Ok((
        EXIT_OK,
        json!({
            "torn_down": lines,
        }),
    ))
}

// -----------------------------------------------------------------------------
// Tool catalog & JSON Schemas for `tools/list`
// -----------------------------------------------------------------------------

/// Returns the MCP `tools/list` definitions for all 13 Anabasis tools.
pub fn list_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "anabasis_doctor",
            "description": "Diagnose environment health without mutating state (config, git, Docker, ports, live services, AWS endpoint).",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "config": { "type": "string", "description": "Path to anabasis.yaml (default: ./anabasis.yaml)." },
                    "workdir": { "type": "string", "description": "Override working directory for worktrees, slot locks, and evidence." },
                    "repo": { "type": "string", "description": "Override git repository path (Level 2)." },
                    "slots": { "type": "integer", "minimum": 1, "maximum": 16, "description": "Override maximum concurrent slots." }
                }
            }
        }),
        json!({
            "name": "anabasis_validate",
            "description": "Validate anabasis.yaml, an optional spec file or suite directory, and referenced TLA+ models offline.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "config": { "type": "string", "description": "Path to anabasis.yaml (default: ./anabasis.yaml)." },
                    "workdir": { "type": "string", "description": "Override working directory." },
                    "repo": { "type": "string", "description": "Override git repository path (Level 2)." },
                    "slots": { "type": "integer", "minimum": 1, "maximum": 16 },
                    "target": { "type": "string", "description": "Optional path to a single *.yaml spec file or suite directory." },
                    "no_formal": { "type": "boolean", "description": "Skip compiling/validating referenced TLA+ models." }
                }
            }
        }),
        json!({
            "name": "anabasis_setup",
            "description": "Auto-detect repository stack and initialize anabasis.yaml, specs/health.yaml, .gitignore, coding-agent SKILL.md, and optional .mcp.json.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "dir": { "type": "string", "description": "Target repository directory (default: '.')." },
                    "agents": { "type": "string", "enum": ["auto", "agents", "claude", "both", "none"], "description": "Where to install the Anabasis SKILL.md (default: auto)." },
                    "mcp": { "type": "boolean", "description": "Create or merge the anabasis MCP server entry into .mcp.json." },
                    "level": { "type": "integer", "enum": [1, 2], "description": "Configuration level: 1 (plug-and-play) or 2 (worktree/slot isolation)." },
                    "force": { "type": "boolean", "description": "Overwrite existing config, skills, starter spec, or conflicting .mcp.json entry." }
                }
            }
        }),
        json!({
            "name": "anabasis_run",
            "description": "Execute a single Anabasis reproduction YAML spec from clean state and optionally check TLA+ trace conformance.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["spec"],
                "properties": {
                    "spec": { "type": "string", "description": "Path to the reproduction YAML spec file." },
                    "config": { "type": "string" },
                    "workdir": { "type": "string" },
                    "repo": { "type": "string" },
                    "slots": { "type": "integer", "minimum": 1, "maximum": 16 },
                    "sha": { "type": "string", "description": "Git commit/ref to test (Level 2)." },
                    "out": { "type": "string", "description": "Output directory for evidence and replay files." },
                    "no_formal": { "type": "boolean", "description": "Skip TLA+ formal conformance checking." }
                }
            }
        }),
        json!({
            "name": "anabasis_suite",
            "description": "Run all *.yaml reproduction specs in a directory (or list matching specs), computing TLA+ action coverage and uncovered witnesses.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["dir"],
                "properties": {
                    "dir": { "type": "string", "description": "Directory containing *.yaml reproduction specs." },
                    "config": { "type": "string" },
                    "workdir": { "type": "string" },
                    "repo": { "type": "string" },
                    "slots": { "type": "integer", "minimum": 1, "maximum": 16 },
                    "sha": { "type": "string" },
                    "parallel": { "type": "integer", "minimum": 1, "description": "Number of specs to execute concurrently (default: 1)." },
                    "budget_min": { "type": "integer", "minimum": 1, "description": "Time budget in minutes." },
                    "out": { "type": "string", "description": "Directory for suite.json, suite.md, and failed replays." },
                    "no_formal": { "type": "boolean" },
                    "tags": { "type": "array", "items": { "type": "string" }, "description": "Filter specs matching any tag." },
                    "list": { "type": "boolean", "description": "List matching valid specs without executing." }
                }
            }
        }),
        json!({
            "name": "anabasis_pair",
            "description": "Validate a bug reproduction against a before/after commit pair (2x each side, Level 2).",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["spec", "before", "after"],
                "properties": {
                    "spec": { "type": "string", "description": "Path to the reproduction YAML spec file." },
                    "before": { "type": "string", "description": "Git commit containing the bug." },
                    "after": { "type": "string", "description": "Git commit containing the fix." },
                    "source": { "type": "string", "description": "Optional rule/finding source override." },
                    "config": { "type": "string" },
                    "workdir": { "type": "string" },
                    "repo": { "type": "string" },
                    "slots": { "type": "integer", "minimum": 1, "maximum": 16 }
                }
            }
        }),
        json!({
            "name": "anabasis_mutant",
            "description": "Validate a reproduction spec against a clean commit and a single mutant diff patch (2x each side, Level 2).",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["spec", "mutant"],
                "properties": {
                    "spec": { "type": "string", "description": "Path to the reproduction YAML spec file." },
                    "mutant": { "type": "string", "description": "Path to unified git diff patch." },
                    "sha": { "type": "string", "description": "Git commit/ref to test (defaults to HEAD)." },
                    "config": { "type": "string" },
                    "workdir": { "type": "string" },
                    "repo": { "type": "string" },
                    "slots": { "type": "integer", "minimum": 1, "maximum": 16 }
                }
            }
        }),
        json!({
            "name": "anabasis_mutant_suite",
            "description": "Evaluate a directory of *.diff mutant patches against a spec or spec directory, computing concrete, formal (TLA+), and combined mutation scores.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["spec", "mutants"],
                "properties": {
                    "spec": { "type": "string", "description": "Path to a reproduction YAML file or directory of *.yaml specs." },
                    "mutants": { "type": "string", "description": "Directory containing *.diff mutant patches." },
                    "sha": { "type": "string" },
                    "out": { "type": "string" },
                    "min_formal_score": { "type": "number", "minimum": 0, "maximum": 100 },
                    "min_score": { "type": "number", "minimum": 0, "maximum": 100 },
                    "budget_min": { "type": "integer", "minimum": 1 },
                    "config": { "type": "string" },
                    "workdir": { "type": "string" },
                    "repo": { "type": "string" },
                    "slots": { "type": "integer", "minimum": 1, "maximum": 16 }
                }
            }
        }),
        json!({
            "name": "anabasis_synthesize",
            "description": "Synthesize runnable reproduction YAML specs from TLA+ counterexamples, minimal action witnesses, or suite.json uncovered gaps.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["map"],
                "properties": {
                    "map": { "type": "string", "description": "Path to action_map.yaml." },
                    "spec": { "type": "string", "description": "Path to TLA+ .tla file (required for counterexample/action modes)." },
                    "cfg": { "type": "string", "description": "Optional path to TLA+ .cfg file." },
                    "out": { "type": "string", "description": "Output YAML file path or directory (suite-uncovered mode)." },
                    "mode": { "type": "string", "enum": ["counterexample", "action", "suite-uncovered"] },
                    "target_action": { "type": "string", "description": "Target TLA+ action name for action mode." },
                    "suite": { "type": "string", "description": "Path to suite.json for suite-uncovered mode." },
                    "max_states": { "type": "integer", "minimum": 1 },
                    "max_depth": { "type": "integer", "minimum": 1 },
                    "concurrent": { "type": "boolean", "description": "Group consecutive HTTP actions into http_concurrent steps." },
                    "config": { "type": "string" },
                    "repo": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "anabasis_explore",
            "description": "Run model-guided concurrency fuzzing against a live API with automatic YAML shrinking.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["spec", "map"],
                "properties": {
                    "spec": { "type": "string", "description": "Path to TLA+ .tla specification." },
                    "map": { "type": "string", "description": "Path to action_map.yaml." },
                    "cfg": { "type": "string", "description": "Optional path to TLA+ .cfg file." },
                    "sha": { "type": "string" },
                    "iterations": { "type": "integer", "minimum": 1 },
                    "max_depth": { "type": "integer", "minimum": 1 },
                    "seed": { "type": "integer", "minimum": 0 },
                    "concurrency": { "type": "number", "minimum": 0, "maximum": 1 },
                    "max_bugs": { "type": "integer", "minimum": 1 },
                    "shrink_budget": { "type": "integer", "minimum": 0 },
                    "interleave": { "type": "integer", "minimum": 0, "description": "Schedules to try per run, controlling the order of each concurrent burst in Postgres (0 = off)." },
                    "out": { "type": "string" },
                    "config": { "type": "string" },
                    "workdir": { "type": "string" },
                    "repo": { "type": "string" },
                    "slots": { "type": "integer", "minimum": 1, "maximum": 16 }
                }
            }
        }),
        json!({
            "name": "anabasis_check",
            "description": "Model-check a TLA+ spec (or a checks.yaml manifest of specs) on the built-in checker and hold each result against its expectation: a model that must hold, or must be violated by a named invariant. Exit 0 as expected, 1 differs, 2 a time/state limit stopped a check, 3 invalid input.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "spec": { "type": "string", "description": "A .tla model that must hold (omit when using manifest)." },
                    "cfg": { "type": "string", "description": "Configuration for spec (default: spec with .cfg)." },
                    "manifest": { "type": "string", "description": "Path to checks.yaml." },
                    "names": { "type": "array", "items": { "type": "string" }, "description": "Check names or patterns with `*`." },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "exclude_tags": { "type": "array", "items": { "type": "string" } },
                    "dirs": { "type": "array", "items": { "type": "string" }, "description": "Spec folders, relative to the manifest." },
                    "shard": { "type": "string", "description": "K/N deterministic slice, e.g. 2/8." },
                    "jobs": { "type": "integer", "minimum": 1, "description": "Checks running at the same time (default 1)." },
                    "workers": { "type": "integer", "minimum": 1, "description": "Workers in all, shared by the running checks (default: the machine's cores). They change the duration, not the result." },
                    "timeout_s": { "type": "integer", "minimum": 1 },
                    "max_states": { "type": "integer", "minimum": 1 },
                    "budget_min": { "type": "integer", "minimum": 1 },
                    "deadlock": { "type": "boolean" },
                    "out": { "type": "string", "description": "Directory for check.json and check.md." }
                }
            }
        }),
        json!({
            "name": "anabasis_pr_proof",
            "description": "Build a tamper-evident Proof-Carrying PR Bundle (pr-proof.json + pr-proof.md) from evidence artifacts, or verify an existing pr-proof.json.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "verify": { "type": "string", "description": "Verify an existing pr-proof.json (or directory containing it). Mutually exclusive with build options." },
                    "suite": { "type": "string", "description": "Path to suite.json." },
                    "baseline_suite": { "type": "string", "description": "Optional baseline suite.json for TLA+ coverage deltas." },
                    "pairs": { "type": "array", "items": { "type": "string" }, "description": "Paths to pair.json evidence files." },
                    "mutants": { "type": "array", "items": { "type": "string" }, "description": "Paths to mutant.json evidence files." },
                    "mutant_suites": { "type": "array", "items": { "type": "string" }, "description": "Paths to mutant_suite.json evidence files." },
                    "explore": { "type": "string", "description": "Path to explore.json." },
                    "sha": { "type": "string", "description": "Explicit commit SHA." },
                    "title": { "type": "string", "description": "Optional bundle/PR title." },
                    "no_formal_regression": { "type": "boolean", "description": "Fail the bundle if formal coverage regresses vs baseline_suite." },
                    "out": { "type": "string", "description": "Output directory for pr-proof.json and pr-proof.md." }
                }
            }
        }),
        json!({
            "name": "anabasis_down",
            "description": "Stop running managed services/providers and tear down idle slot infrastructure.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "slot": { "type": "integer", "minimum": 0, "description": "Optional specific slot number to tear down." },
                    "config": { "type": "string" },
                    "workdir": { "type": "string" },
                    "repo": { "type": "string" },
                    "slots": { "type": "integer", "minimum": 1, "maximum": 16 }
                }
            }
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn lists_all_thirteen_tools_with_valid_schemas() {
        let tools = list_tools();
        assert_eq!(tools.len(), 13);
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, TOOL_NAMES);
        for tool in &tools {
            assert!(tool["description"].as_str().is_some_and(|d| !d.is_empty()));
            assert_eq!(tool["inputSchema"]["type"], "object");
            assert!(tool["inputSchema"]["properties"].is_object());
        }
    }

    #[test]
    fn supports_newline_and_content_length_framing_and_notifications() {
        let req1 = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;
        let notif = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let req2 = r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#;

        let mut input = String::new();
        input.push_str(req1);
        input.push('\n');
        input.push_str(notif);
        input.push('\n');
        input.push_str(&format!("Content-Length: {}\r\n\r\n{}", req2.len(), req2));

        let mut reader = Cursor::new(input.into_bytes());
        let mut out = Vec::new();
        serve(&mut reader, &mut out).unwrap();

        let rendered = String::from_utf8(out).unwrap();
        let (first_line, rest) = rendered.split_once('\n').unwrap();
        let resp1: Value = serde_json::from_str(first_line).unwrap();
        assert_eq!(resp1["id"], 1);
        assert_eq!(resp1["result"]["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(resp1["result"]["serverInfo"]["name"], "anabasis");

        // Second response must use Content-Length framing and match id=2 (notification produced no reply).
        assert!(rest.starts_with("Content-Length: "), "{rest}");
        let (_, body2) = rest.split_once("\r\n\r\n").unwrap();
        let resp2: Value = serde_json::from_str(body2).unwrap();
        assert_eq!(resp2["id"], 2);
        assert_eq!(resp2["result"], json!({}));
    }

    #[test]
    fn returns_jsonrpc_errors_for_parse_method_and_params() {
        let parse_err = handle_raw_message("{not valid json").unwrap();
        assert_eq!(parse_err["error"]["code"], ERR_PARSE_ERROR);

        let method_err = handle_raw_message(
            r#"{"jsonrpc":"2.0","id":"m1","method":"unknown/method","params":{}}"#,
        )
        .unwrap();
        assert_eq!(method_err["id"], "m1");
        assert_eq!(method_err["error"]["code"], ERR_METHOD_NOT_FOUND);

        let unknown_tool = handle_raw_message(
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"nope","arguments":{}}}"#,
        )
        .unwrap();
        assert_eq!(unknown_tool["error"]["code"], ERR_INVALID_PARAMS);

        let bad_args = handle_raw_message(
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"anabasis_setup","arguments":{"bogus":123}}}"#,
        )
        .unwrap();
        assert_eq!(bad_args["error"]["code"], ERR_INVALID_PARAMS);
    }

    #[test]
    fn redacts_jwt_in_tool_error_output() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.signature123";
        let req = json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "anabasis_validate",
                "arguments": {
                    "config": format!("/nonexistent/{jwt}/anabasis.yaml")
                }
            }
        });
        let resp = handle_raw_message(&req.to_string()).unwrap();
        assert_eq!(resp["result"]["isError"], true);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains(jwt), "JWT leaked: {text}");
        assert!(
            text.contains("<redacted-jwt>"),
            "expected redaction: {text}"
        );
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["exit_code"], 3);
    }
}
