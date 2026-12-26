//! `kvistdb mcp`: branch and SQL tools for AI agents, over the Model Context Protocol.
//!
//! Messages are JSON-RPC 2.0, one per line on standard input and output. Protected branches (`main`
//! of a local server, and whatever is protected on a remote one) can be read and copied, but not
//! changed or deleted.

use std::io::{BufRead, Read, Write};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::{Backend, Branch, parse_ttl};

/// Newest first.
const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const DEFAULT_ROWS: usize = 100;
const MAX_ROWS: usize = 1000;
/// Longest message, in bytes.
const MAX_MESSAGE: usize = 16 << 20;
/// Most messages in one batch.
const MAX_BATCH: usize = 1000;

const PARSE_ERROR: i32 = -32700;
const INVALID_REQUEST: i32 = -32600;
const METHOD_NOT_FOUND: i32 = -32601;
const INVALID_PARAMS: i32 = -32602;

const INSTRUCTIONS: &str = "\
Kvist is a Postgres-compatible database that branches instantly. A branch is a full copy of the \
data that you can change or break without affecting any other branch. Do not experiment on `main`: \
create a branch with a `ttl`, work there with `query_sql` or its connection string, check the \
result with `schema_diff`, and delete the branch when you are done.";

pub struct McpServer {
    backend: Box<dyn Backend>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoArgs {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NameArgs {
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateArgs {
    name: String,
    from: Option<String>,
    at: Option<String>,
    ttl: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResetArgs {
    name: String,
    from: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QueryArgs {
    branch: String,
    sql: String,
    #[serde(default)]
    read_only: bool,
    max_rows: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SchemaDiffArgs {
    branch: String,
    base: Option<String>,
}

struct RpcError {
    code: i32,
    message: String,
}

impl RpcError {
    fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// The description of a tool. Properties are (name, JSON type, description), with `*` after the
/// name if required.
fn tool(
    name: &str,
    title: &str,
    description: &str,
    properties: &[(&str, &str, &str)],
    read_only: bool,
    destructive: bool,
) -> Value {
    let mut fields = serde_json::Map::new();
    let mut required = Vec::new();
    for (name, kind, description) in properties {
        let key = name.trim_end_matches('*');
        if key != *name {
            required.push(key);
        }
        let mut field = json!({ "type": kind, "description": description });
        if *kind == "integer" {
            field["minimum"] = json!(1);
            field["maximum"] = json!(MAX_ROWS);
            field["default"] = json!(DEFAULT_ROWS);
        }
        fields.insert(key.into(), field);
    }
    json!({
        "name": name,
        "title": title,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": fields,
            "required": required,
            "additionalProperties": false,
        },
        "annotations": {
            "readOnlyHint": read_only,
            "destructiveHint": destructive,
            "openWorldHint": false,
        },
    })
}

fn tools() -> Value {
    json!([
        tool(
            "list_branches",
            "List branches",
            "List all branches with their creation and expiry times.",
            &[],
            true,
            false,
        ),
        tool(
            "create_branch",
            "Create branch",
            "Create a branch: a full, isolated copy of another branch, ready at once whatever its size. Returns its connection string.",
            &[
                (
                    "name*",
                    "string",
                    "Name of the new branch: letters, numbers, - and _"
                ),
                ("from", "string", "Branch to copy. Default: main"),
                (
                    "at",
                    "string",
                    "Copy the branch as it was at this time: -5m, -2h or an RFC 3339 timestamp"
                ),
                (
                    "ttl",
                    "string",
                    "Delete the branch after this time: 30m, 2h or 1d. Set this for temporary work. Default: keep it"
                ),
            ],
            false,
            false,
        ),
        tool(
            "delete_branch",
            "Delete branch",
            "Delete a branch and its data. Refused for main and protected branches.",
            &[("name*", "string", "Branch to delete")],
            false,
            true,
        ),
        tool(
            "reset_branch",
            "Reset branch",
            "Throw away all changes on a branch and make it a fresh copy again. Its connection string stays the same. Refused for main and protected branches.",
            &[
                ("name*", "string", "Branch to reset"),
                (
                    "from",
                    "string",
                    "Branch to copy. Default: main, or the parent on a remote server"
                ),
            ],
            false,
            true,
        ),
        tool(
            "branch_info",
            "Branch details",
            "Get one branch, with its connection string unless it is protected.",
            &[("name*", "string", "Branch to look up")],
            true,
            false,
        ),
        tool(
            "query_sql",
            "Run SQL",
            "Run PostgreSQL SQL on a branch and get the rows of the last statement that returns any. On main and protected branches only plain reads are allowed; create a branch to change data.",
            &[
                ("branch*", "string", "Branch to run on"),
                ("sql*", "string", "One or more SQL statements"),
                (
                    "read_only",
                    "boolean",
                    "Refuse SQL that could change something. Default: false"
                ),
                ("max_rows", "integer", "Most rows to return"),
            ],
            false,
            true,
        ),
        tool(
            "schema_diff",
            "Compare schemas",
            "Show how the tables of a branch differ from those of another branch.",
            &[
                ("branch*", "string", "Branch with the changes"),
                (
                    "base",
                    "string",
                    "Branch to compare with. Default: main, or the parent on a remote server"
                ),
            ],
            true,
            false,
        ),
    ])
}

fn args<T: DeserializeOwned>(value: Value) -> Result<T, String> {
    let value = if value.is_null() { json!({}) } else { value };
    // Serde would take the fields of a struct from a list as well.
    if !value.is_object() {
        return Err("invalid arguments: not an object".into());
    }
    serde_json::from_value(value).map_err(|e| format!("invalid arguments: {e}"))
}

impl McpServer {
    pub fn new(backend: Box<dyn Backend>) -> Self {
        Self { backend }
    }

    /// Answer messages until the input ends.
    pub fn serve(&self, mut input: impl BufRead, mut output: impl Write) -> std::io::Result<()> {
        let mut line = Vec::new();
        while let Some(whole) = read_message(&mut input, &mut line)? {
            if line.trim_ascii().is_empty() {
                continue;
            }
            let answer = match whole {
                true => self.handle(&line),
                false => Some(refuse(format!("longer than {MAX_MESSAGE} bytes"))),
            };
            if let Some(answer) = answer {
                // Serialized JSON has no line breaks, which would end the message.
                writeln!(output, "{answer}")?;
                output.flush()?;
            }
        }
        Ok(())
    }

    /// Handle one line: a message or a batch of them. Notifications have no answer.
    pub fn handle(&self, line: &[u8]) -> Option<Value> {
        match serde_json::from_slice(line) {
            Ok(Value::Array(batch)) if batch.len() > MAX_BATCH => {
                Some(refuse(format!("more than {MAX_BATCH} messages in a batch")))
            }
            Ok(Value::Array(batch)) if !batch.is_empty() => {
                let answers: Vec<Value> =
                    batch.into_iter().filter_map(|m| self.message(m)).collect();
                (!answers.is_empty()).then_some(Value::Array(answers))
            }
            Ok(message) => self.message(message),
            Err(e) => Some(answer(
                Value::Null,
                Err(RpcError::new(PARSE_ERROR, format!("parse error: {e}"))),
            )),
        }
    }

    fn message(&self, mut message: Value) -> Option<Value> {
        let invalid = |id: Value, why: &str| {
            let error = RpcError::new(INVALID_REQUEST, format!("invalid request: {why}"));
            Some(answer(id, Err(error)))
        };
        let Some(fields) = message.as_object_mut() else {
            return invalid(Value::Null, "not an object");
        };
        let id = fields.remove("id");
        let usable_id = match &id {
            Some(Value::String(_) | Value::Number(_)) => id.clone().unwrap_or_default(),
            _ => Value::Null,
        };
        if fields.get("jsonrpc") != Some(&json!("2.0")) {
            return invalid(usable_id, "jsonrpc must be \"2.0\"");
        }
        let method = match fields.remove("method") {
            Some(Value::String(method)) => method,
            // An answer to a request. This server sends none.
            None if fields.contains_key("result") || fields.contains_key("error") => return None,
            _ => return invalid(usable_id, "method must be a string"),
        };
        // Without an id it is a notification.
        id.as_ref()?;
        if usable_id.is_null() {
            return invalid(Value::Null, "id must be a string or a number");
        }
        let params = fields.remove("params").unwrap_or_default();
        Some(answer(usable_id, self.request(&method, params)))
    }

    fn request(&self, method: &str, mut params: Value) -> Result<Value, RpcError> {
        match method {
            "initialize" => {
                let wanted = params["protocolVersion"].as_str().unwrap_or_default();
                let version = PROTOCOL_VERSIONS
                    .into_iter()
                    .find(|v| *v == wanted)
                    .unwrap_or(PROTOCOL_VERSIONS[0]);
                Ok(json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "kvistdb",
                        "title": "Kvist",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "instructions": INSTRUCTIONS,
                }))
            }
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools() })),
            "tools/call" => {
                let name = params["name"]
                    .as_str()
                    .ok_or_else(|| RpcError::new(INVALID_PARAMS, "the tool name is missing"))?
                    .to_string();
                let arguments = params
                    .get_mut("arguments")
                    .map(Value::take)
                    .unwrap_or_default();
                let known = tools();
                let known = known.as_array().into_iter().flatten();
                if !known.into_iter().any(|t| t["name"] == name.as_str()) {
                    return Err(RpcError::new(
                        INVALID_PARAMS,
                        format!("unknown tool: {name}"),
                    ));
                }
                // The agent can read and act on these errors, unlike protocol errors.
                Ok(match self.call(&name, arguments) {
                    Ok(value) => json!({
                        "content": [{ "type": "text", "text": value.to_string() }],
                        "structuredContent": value,
                        "isError": false,
                    }),
                    Err(message) => json!({
                        "content": [{ "type": "text", "text": message }],
                        "isError": true,
                    }),
                })
            }
            _ => Err(RpcError::new(
                METHOD_NOT_FOUND,
                format!("method not found: {method}"),
            )),
        }
    }

    /// The branch, if it may be changed.
    fn changeable(&self, name: &str, action: &str) -> Result<Branch, String> {
        let branch = self.backend.info(name)?;
        if branch.protected {
            return Err(format!(
                "{} is protected, so this tool does not {action} it. Create a branch from it instead.",
                branch.name
            ));
        }
        Ok(branch)
    }

    fn call(&self, tool: &str, arguments: Value) -> Result<Value, String> {
        let backend = self.backend.as_ref();
        match tool {
            "list_branches" => {
                let NoArgs {} = args(arguments)?;
                Ok(json!({ "branches": backend.list()? }))
            }
            "create_branch" => {
                let a: CreateArgs = args(arguments)?;
                let ttl = a.ttl.as_deref().map(parse_ttl).transpose()?;
                let branch = backend.create(&a.name, a.from.as_deref(), a.at.as_deref(), ttl)?;
                Ok(json!(branch))
            }
            "delete_branch" => {
                let a: NameArgs = args(arguments)?;
                let branch = self.changeable(&a.name, "delete")?;
                backend.delete(&branch.name, Some(&branch.id))?;
                Ok(json!({ "name": branch.name, "deleted": true }))
            }
            "reset_branch" => {
                let a: ResetArgs = args(arguments)?;
                let branch = self.changeable(&a.name, "reset")?;
                Ok(json!(backend.reset(&branch.name, a.from.as_deref())?))
            }
            "branch_info" => {
                let a: NameArgs = args(arguments)?;
                let mut branch = backend.info(&a.name)?;
                if branch.protected {
                    // It would allow the writes that `query_sql` refuses.
                    branch.url = None;
                }
                Ok(json!(branch))
            }
            "query_sql" => {
                let a: QueryArgs = args(arguments)?;
                let max_rows = a.max_rows.unwrap_or(DEFAULT_ROWS);
                if !(1..=MAX_ROWS).contains(&max_rows) {
                    return Err(format!("max_rows must be from 1 to {MAX_ROWS}"));
                }
                let branch = backend.info(&a.branch)?;
                let read_only = a.read_only || branch.protected;
                if read_only && crate::is_mutating_sql(&a.sql) {
                    crate::check_syntax(&a.sql).map_err(|e| e.to_string())?;
                    let why = if a.read_only {
                        "read_only is set".to_string()
                    } else {
                        format!(
                            "{} is protected; create a branch to change data",
                            branch.name
                        )
                    };
                    return Err(format!("this SQL is not a plain read, and {why}"));
                }
                let mut result = backend.query(&branch.name, &a.sql, read_only)?;
                let truncated = result.truncated || result.rows.len() > max_rows;
                result.rows.truncate(max_rows);
                Ok(json!({
                    "columns": result.columns,
                    "rows": result.rows,
                    "rowCount": result.row_count,
                    "truncated": truncated,
                    "command": result.command,
                }))
            }
            "schema_diff" => {
                let a: SchemaDiffArgs = args(arguments)?;
                let diff = backend.schema_diff(&a.branch, a.base.as_deref())?;
                Ok(json!({
                    "branch": diff.target_label,
                    "base": diff.base_label,
                    "identical": diff.identical,
                    "diff": diff.unified_diff,
                }))
            }
            _ => Err(format!("unknown tool: {tool}")),
        }
    }
}

/// Read the next line into `line`. Returns whether it is all of it, or `None` when the input ended.
/// The rest of a line that is too long is thrown away.
fn read_message(input: &mut impl BufRead, line: &mut Vec<u8>) -> std::io::Result<Option<bool>> {
    line.clear();
    let limit = MAX_MESSAGE as u64 + 1;
    if input.by_ref().take(limit).read_until(b'\n', line)? == 0 {
        return Ok(None);
    }
    if line.ends_with(b"\n") || line.len() <= MAX_MESSAGE {
        return Ok(Some(true));
    }
    input.skip_until(b'\n')?;
    Ok(Some(false))
}

/// The answer to a message that was not looked at, so its id is not known.
fn refuse(why: String) -> Value {
    let error = RpcError::new(INVALID_REQUEST, format!("invalid request: {why}"));
    answer(Value::Null, Err(error))
}

fn answer(id: Value, result: Result<Value, RpcError>) -> Value {
    match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(e) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": e.code, "message": e.message },
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::super::Local;
    use super::*;

    fn server() -> McpServer {
        // No server runs here, so tools fail but the protocol works.
        McpServer::new(Box::new(Local::new("/nonexistent/kvistdb".into())))
    }

    fn ask(message: Value) -> Option<Value> {
        server().handle(message.to_string().as_bytes())
    }

    #[test]
    fn follows_json_rpc() {
        let code = |raw: &[u8]| server().handle(raw).unwrap()["error"]["code"].clone();
        assert_eq!(code(b"{nope"), PARSE_ERROR);
        assert_eq!(code(b"\xff"), PARSE_ERROR);
        for invalid in [
            "[]",
            "1",
            r#"{"id":1,"method":"ping"}"#,
            r#"{"jsonrpc":"2.0","id":1}"#,
            r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#,
        ] {
            assert_eq!(code(invalid.as_bytes()), INVALID_REQUEST, "{invalid}");
        }
        let unknown = ask(json!({ "jsonrpc": "2.0", "id": "a", "method": "nope" })).unwrap();
        assert_eq!(unknown["id"], "a");
        assert_eq!(unknown["error"]["code"], METHOD_NOT_FOUND);

        // Notifications and answers are not answered, whatever they say.
        for silent in [
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            json!({ "jsonrpc": "2.0", "method": "nope" }),
            json!({ "jsonrpc": "2.0", "id": 1, "result": {} }),
            json!([{ "jsonrpc": "2.0", "method": "nope" }]),
        ] {
            assert_eq!(ask(silent), None);
        }
        let batch = ask(json!([
            { "jsonrpc": "2.0", "id": 1, "method": "ping" },
            { "jsonrpc": "2.0", "method": "nope" },
            { "jsonrpc": "2.0", "id": 2, "method": "ping" },
        ]));
        assert_eq!(
            batch.unwrap(),
            json!([
                { "jsonrpc": "2.0", "id": 1, "result": {} },
                { "jsonrpc": "2.0", "id": 2, "result": {} },
            ])
        );
    }

    #[test]
    fn negotiates_the_version_and_describes_tools() {
        for (wanted, got) in [("2024-11-05", "2024-11-05"), ("1999-01-01", "2025-11-25")] {
            let params = json!({ "protocolVersion": wanted });
            let hello =
                ask(json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": params }));
            assert_eq!(hello.unwrap()["result"]["protocolVersion"], got);
        }
        let list = ask(json!({ "jsonrpc": "2.0", "id": 0, "method": "tools/list" })).unwrap();
        for tool in list["result"]["tools"].as_array().unwrap() {
            let schema = &tool["inputSchema"];
            assert_eq!(schema["additionalProperties"], false);
            for name in schema["required"].as_array().unwrap() {
                assert!(schema["properties"][name.as_str().unwrap()].is_object());
            }
            // Every tool that is listed can be called.
            let params = json!({ "name": tool["name"], "arguments": { "nope": 1 } });
            let call =
                ask(json!({ "jsonrpc": "2.0", "id": 0, "method": "tools/call", "params": params }));
            let result = &call.unwrap()["result"];
            assert_eq!(result["isError"], true);
            let text = result["content"][0]["text"].as_str().unwrap();
            assert!(text.starts_with("invalid arguments"), "{text}");
        }
        for params in [json!({}), json!({ "name": "nope" })] {
            let call =
                ask(json!({ "jsonrpc": "2.0", "id": 0, "method": "tools/call", "params": params }));
            assert_eq!(call.unwrap()["error"]["code"], INVALID_PARAMS);
        }
    }
}
