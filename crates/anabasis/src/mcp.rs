//! Native Model Context Protocol (MCP) server over stdio JSON-RPC 2.0 (`anabasis mcp`).
//!
//! Pure Rust implementation using only `std::io` + `serde_json` (zero extra crates).
//! Supports both newline-delimited JSON (MCP stdio standard) and LSP-style
//! `Content-Length: N\r\n\r\n` framing automatically per incoming message.
//!
//! The tools are the ones of the daily cycle (check, explore, validate, run, pair, down);
//! everything else is a command. They dispatch directly in-process to the underlying Rust
//! modules (zero shell invocation / command concatenation), and all textual outputs
//! are scrubbed through [`crate::redact`].

use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::cli::{
    self, EXIT_INVALID_INPUT, EXIT_OK, RunReport, RunRequest, load_workbench, run_target,
};
use crate::explore::{
    AllowUnanswered, DEFAULT_EXPLORE_CONCURRENCY, DEFAULT_EXPLORE_ITERATIONS,
    DEFAULT_EXPLORE_MAX_BUGS, DEFAULT_EXPLORE_MAX_DEPTH, DEFAULT_EXPLORE_SEED,
    DEFAULT_EXPLORE_SHRINK_BUDGET, ExploreOptions,
};
use crate::redact;
use crate::removed;
use anabasis_runner::mutant_suite::spec_parent_dir;

/// MCP protocol version advertised during `initialize`.
pub const PROTOCOL_VERSION: &str = "2024-11-05";

/// Maximum accepted single JSON-RPC message body size (16 MiB).
const MAX_MCP_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// JSON-RPC 2.0 standard error codes.
const ERR_PARSE_ERROR: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;

/// The tools exposed by `anabasis mcp`, in the order of the work.
pub const TOOL_NAMES: &[&str] = &[
    "anabasis_check",
    "anabasis_explore",
    "anabasis_validate",
    "anabasis_run",
    "anabasis_pair",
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
    let req_id = id?;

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
        Err(ToolDispatchError::UnknownTool(name)) => {
            let message = removed::tool_message(&name)
                .unwrap_or_else(|| format!("invalid params: unknown tool '{name}'"));
            jsonrpc_error(id, ERR_INVALID_PARAMS, &message)
        }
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
// Typed argument structs (deny_unknown_fields -> -32602)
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
    #[serde(default)]
    parallel: Option<u8>,
    #[serde(default)]
    budget_min: Option<u64>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    list: bool,
    #[serde(default)]
    names: Vec<String>,
    #[serde(default)]
    tries: Option<usize>,
    #[serde(default)]
    until_s: Option<u64>,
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
    name: Option<String>,
    #[serde(default)]
    source: Option<String>,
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
    swarm: bool,
    #[serde(default)]
    require: Vec<String>,
    #[serde(default)]
    budget_min: Option<u64>,
    #[serde(default)]
    allow_unanswered: AllowUnanswered,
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
    max_memory_mb: Option<u64>,
    #[serde(default)]
    budget_min: Option<u64>,
    #[serde(default)]
    deadlock: bool,
    #[serde(default)]
    no_reuse: bool,
    #[serde(default)]
    out: Option<PathBuf>,
}

fn default_check_jobs() -> usize {
    1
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
        "anabasis_validate" => {
            let args: ValidateArgs = parse_args(args_val)?;
            Ok(finish_tool(exec_validate(args)))
        }
        "anabasis_run" => {
            let args: RunArgs = parse_args(args_val)?;
            Ok(finish_tool(exec_run(args)))
        }
        "anabasis_pair" => {
            let args: PairArgs = parse_args(args_val)?;
            Ok(finish_tool(exec_pair(args)))
        }
        "anabasis_explore" => {
            let args: ExploreArgs = parse_args(args_val)?;
            Ok(finish_tool(exec_explore(args)))
        }
        "anabasis_check" => {
            let args: CheckArgs = parse_args(args_val)?;
            Ok(finish_tool(exec_check(args)))
        }
        "anabasis_down" => {
            let args: DownArgs = parse_args(args_val)?;
            Ok(finish_tool(exec_down(args)))
        }
        unknown => Err(ToolDispatchError::UnknownTool(unknown.to_string())),
    }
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

fn exec_run(args: RunArgs) -> Result<(u8, Value)> {
    check_slots(args.wb.slots)?;
    let workbench = load_workbench(args.wb.config, args.wb.workdir, args.wb.repo, args.wb.slots)?;
    let report = run_target(
        &workbench,
        &RunRequest {
            target: &args.spec,
            sha: args.sha.as_deref(),
            out: args.out.as_deref(),
            no_formal: args.no_formal,
            parallel: args.parallel,
            budget_min: args.budget_min,
            tags: &args.tags,
            list: args.list,
            names: &args.names,
            tries: args.tries,
            until_s: args.until_s,
        },
    )?;
    match report {
        RunReport::Spec(result) => {
            let val = serde_json::to_value(&result).context("failed to serialize run result")?;
            Ok((result.outcome.exit_code(), val))
        }
        RunReport::Folder(output) => {
            let val = serde_json::to_value(&output).context("failed to serialize suite output")?;
            Ok((output.exit_code(), val))
        }
        RunReport::Flow(output) => {
            let val = serde_json::to_value(&output).context("failed to serialize flow run")?;
            Ok((output.exit_code, val))
        }
        RunReport::List(listed) => {
            let val = serde_json::to_value(&listed).context("failed to serialize spec list")?;
            Ok((EXIT_OK, val))
        }
    }
}

fn exec_pair(args: PairArgs) -> Result<(u8, Value)> {
    check_slots(args.wb.slots)?;
    let workbench = load_workbench(args.wb.config, args.wb.workdir, args.wb.repo, args.wb.slots)?;
    if workbench.repo.is_none() {
        bail!("'anabasis_pair' requires Level 2 configuration with 'repo' (or repo parameter)");
    }
    let spec = crate::suite::load_one(&args.spec, &workbench.config, args.name.as_deref())?;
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
            swarm: args.swarm,
            require: &args.require,
            budget_min: args.budget_min,
            allow_unanswered: args.allow_unanswered,
            out_dir: args.out.as_deref(),
        },
    )?;
    let code = report.exit_code();
    let val = serde_json::to_value(&report).context("failed to serialize explore report")?;
    Ok((code, val))
}

fn exec_check(args: CheckArgs) -> Result<(u8, Value)> {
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
        max_memory_mb: args.max_memory_mb,
        deadlock: args.deadlock,
        budget_min: args.budget_min,
        progress: false,
        reuse: crate::tla_check::Reuse::of_user()
            .filter(|_| !args.no_reuse)
            .map(std::sync::Arc::new),
        budget_override: None,
    };
    let mut output = match (&args.spec, &args.manifest) {
        (Some(spec), None) => {
            if crate::flow::api_test::is_api_test(spec) {
                bail!(
                    "'{}' is a file of tests, with no model to search: use anabasis_validate",
                    spec.display()
                );
            }
            crate::tla_check::run_single(spec, args.cfg.as_deref(), &options)?
        }
        (None, Some(manifest)) => {
            if args.cfg.is_some() {
                bail!("cfg belongs to a single spec, not to a manifest");
            }
            crate::tla_check::run_manifest(manifest, &options)?
        }
        _ => bail!("give either a spec (.tla, or a .ts flow file) or a manifest"),
    };
    if let Some(dir) = &args.out {
        output.out_dir = Some(dir.clone());
        crate::tla_check::write_outputs(dir, &output)?;
    }
    let code = output.exit_code();
    let val = serde_json::to_value(&output).context("failed to serialize check report")?;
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

/// Returns the MCP `tools/list` definitions.
pub fn list_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "anabasis_check",
            "description": "Model-check a TLA+ spec (or a checks.yaml manifest of specs) on the built-in checker and hold each result against its expectation: a model that must hold, or must be violated by a named invariant. Exit 0 as expected, 1 differs, 2 a time/state limit stopped a check, 3 invalid input.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "spec": { "type": "string", "description": "A .tla model that must hold, or a flow file in TypeScript (.ts, experimental). Omit when using manifest." },
                    "cfg": { "type": "string", "description": "Configuration for spec (default: spec with .cfg)." },
                    "manifest": { "type": "string", "description": "Path to checks.yaml." },
                    "names": { "type": "array", "items": { "type": "string" }, "description": "Check names or patterns with `*`, of a manifest or of a flow file." },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "exclude_tags": { "type": "array", "items": { "type": "string" } },
                    "dirs": { "type": "array", "items": { "type": "string" }, "description": "Spec folders, relative to the manifest." },
                    "shard": { "type": "string", "description": "K/N deterministic slice of a manifest or of a flow file, e.g. 2/8." },
                    "jobs": { "type": "integer", "minimum": 1, "description": "Checks running at the same time (default 1)." },
                    "workers": { "type": "integer", "minimum": 1, "description": "Workers in all, shared by the running checks (default: the machine's cores). They change the duration, not the result." },
                    "timeout_s": { "type": "integer", "minimum": 1 },
                    "max_states": { "type": "integer", "minimum": 1 },
                    "max_memory_mb": { "type": "integer", "minimum": 1 },
                    "budget_min": { "type": "integer", "minimum": 1 },
                    "deadlock": { "type": "boolean" },
                    "no_reuse": { "type": "boolean", "description": "Search again what an earlier check of the same flow file model already answered (see `reused` in the report)." },
                    "out": { "type": "string", "description": "Directory for check.json and check.md." }
                }
            }
        }),
        json!({
            "name": "anabasis_explore",
            "description": "Walk the TLA+ model against the running service, with concurrent requests and calls the model forbids, and shrink each difference to a small reproduction spec.",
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
                    "interleave": { "type": "integer", "minimum": 0, "description": "Schedules to try per run, controlling the order of each concurrent burst in the database (0 = off)." },
                    "swarm": { "type": "boolean", "description": "Each walk turns on only a random half of the actions." },
                    "require": { "type": "array", "items": { "type": "string" }, "description": "Actions the service has to be seen doing; if one is not, the exit code is 4." },
                    "budget_min": { "type": "integer", "minimum": 1, "description": "Minutes after which no walk starts." },
                    "allow_unanswered": { "type": "string", "description": "Walks that may go without an answer and the result still be green: a number (\"2\") or a share (\"5%\"). Default \"0\": any of them, with no bug, is exit code 2." },
                    "out": { "type": "string" },
                    "config": { "type": "string" },
                    "workdir": { "type": "string" },
                    "repo": { "type": "string" },
                    "slots": { "type": "integer", "minimum": 1, "maximum": 16 }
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
            "name": "anabasis_run",
            "description": "Run a reproduction spec, or every *.yaml of a folder, from a clean state, and hold what happened to the TLA+ model the spec names. A file runs once; a folder repeats once what did not pass and reports the action coverage of each model. A flow file (.ts, experimental) makes each of its scenarios against the service.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["spec"],
                "properties": {
                    "spec": { "type": "string", "description": "A reproduction *.yaml, a file of tests (*.ts), a folder of them, or a flow file (*.ts)." },
                    "config": { "type": "string" },
                    "workdir": { "type": "string" },
                    "repo": { "type": "string" },
                    "slots": { "type": "integer", "minimum": 1, "maximum": 16 },
                    "sha": { "type": "string", "description": "Git commit/ref to test (Level 2)." },
                    "out": { "type": "string", "description": "Output directory: evidence and replay of a file, suite.json and suite.md of a folder." },
                    "no_formal": { "type": "boolean", "description": "Skip TLA+ formal conformance checking." },
                    "parallel": { "type": "integer", "minimum": 1, "description": "Folder or file of tests only: specs to run at the same time (default: 1)." },
                    "budget_min": { "type": "integer", "minimum": 1, "description": "Folder or file of tests only: time budget in minutes." },
                    "tags": { "type": "array", "items": { "type": "string" }, "description": "Folder or file of tests only: run the specs with any of these tags." },
                    "list": { "type": "boolean", "description": "Folder or file of tests only: list the specs without running them." },
                    "names": { "type": "array", "items": { "type": "string" }, "description": "Flow file or file of tests only: run the scenarios or tests with these names, as the report has them; `*` matches any text." },
                    "tries": { "type": "integer", "minimum": 1, "description": "Flow file only: clean runs of a scenario with a `together`, each in another order when Postgres can be ordered." },
                    "until_s": { "type": "integer", "minimum": 1, "description": "Flow file only: seconds that an `until` waits when it does not say `within` (default: 30)." }
                }
            }
        }),
        json!({
            "name": "anabasis_pair",
            "description": "Show that a spec fails on the commit with the bug and passes on the fix (2x each side, Level 2).",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["spec", "before", "after"],
                "properties": {
                    "spec": { "type": "string", "description": "Path to the reproduction YAML spec file, or to a file of tests (.ts)." },
                    "name": { "type": "string", "description": "File of tests only: the id of the one test to use, as `run` shows it; `*` matches any text. Not needed when the file has one test." },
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
    fn lists_the_tools_with_valid_schemas() {
        let tools = list_tools();
        assert!(tools.len() <= 6);
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, TOOL_NAMES);
        for tool in &tools {
            assert!(tool["description"].as_str().is_some_and(|d| !d.is_empty()));
            assert_eq!(tool["inputSchema"]["type"], "object");
            assert!(tool["inputSchema"]["properties"].is_object());
        }
    }

    #[test]
    fn check_says_which_tool_reads_a_file_of_tests() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.ts");
        std::fs::write(&file, "import { test } from 'anabasis'").unwrap();
        let args = serde_json::from_value(json!({ "spec": file })).unwrap();
        let why = exec_check(args).unwrap_err().to_string();
        assert!(why.contains("use anabasis_validate"), "{why}");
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
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"anabasis_validate","arguments":{"bogus":123}}}"#,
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
