//! JSON-RPC 2.0 framing and the MCP lifecycle / tools / resources methods.

use std::io::{BufRead, Write};

use serde_json::{Value, json};

use std::sync::Arc;

use cadcraft_engine::file_access::{self, Root};

use crate::backend::Backend;
use crate::compact;
use crate::tools::{call_tool, tool_definitions};

pub const PROTOCOL_VERSION: &str = "2025-06-18";
const SUPPORTED: &[&str] = &[PROTOCOL_VERSION, "2025-03-26", "2024-11-05"];

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

const INSTRUCTIONS: &str = "CADCraft makes and edits CAD drawings. To make a new drawing, call drawing_create. When the user attaches \
a drawing, its absolute path is provided in context: open that exact path with CADCraft, inspect and edit what was asked, save under \
a new name, then call file_attach so the user can download it. Never write Python or other code to create, read or edit a drawing. \
To give the user any file a tool wrote, call file_attach with its path. drawing_create places \
text and dimensions exactly where you put them: render the result and move anything that overlaps. Opening reports `warnings` (what reading left out): tell the \
user about them. CADCraft is a 2D/3D CAD drafting app (an AutoCAD clone). Coordinates are drawing units, \
y up. Fastest path: command_line with AutoCAD syntax, e.g. `line 0,0 10,0 10,5 c`, `circle 5,2.5 1`, \
`rectang 0,0 4,3`, `offset 1` then pick, `zoom e`. Or execute with JSON (list_commands shows ids and params). \
Verify with inspect_drawing / query_entities and look with render.";

/// What to do with a file dropped into a chat that keeps it off this computer's disk.
const DROPPED: &str = " A file dropped into the chat is not on this computer's disk: call find_files with its name and open the path found; \
if it can't be found and is small, send it to open as `data` (base64) with its `name`.";

pub struct Server {
    backend: Box<dyn Backend>,
    initialized: bool,
    /// `--compact`: the core tools plus `tool_search` and `tool_call`.
    compact: bool,
    /// `--root`: the working folder every tool call is confined to.
    root: Option<Arc<Root>>,
    /// `--root` without confinement: where relative paths and new drawings go.
    folder: Option<std::path::PathBuf>,
}

fn response(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}
fn error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message.into()}})
}

impl Server {
    pub fn new(backend: Box<dyn Backend>) -> Self {
        Self { backend, initialized: false, compact: false, root: None, folder: None }
    }
    /// Offer the compact tool list ([`compact`]).
    pub fn with_compact(mut self, compact: bool) -> Self {
        self.compact = compact;
        self
    }
    /// Confine every tool call to `root` (on the serving thread; the CLI also confines the whole
    /// process and makes the root the working directory).
    pub fn with_root(mut self, root: Option<Arc<Root>>) -> Self {
        self.root = root;
        self
    }
    /// Name the unconfined working folder in the instructions.
    pub fn with_folder(mut self, folder: Option<std::path::PathBuf>) -> Self {
        self.folder = folder;
        self
    }
    /// The tools `tools/list` offers.
    pub fn tools(&self) -> Vec<Value> {
        if self.compact { compact::definitions() } else { tool_definitions(self.backend.has_ui())["tools"].as_array().cloned().unwrap_or_default() }
    }
    /// The `initialize` instructions.
    pub fn instructions(&self) -> String {
        let mut s = format!("{INSTRUCTIONS} Backend: {}.", self.backend.describe());
        if let Some(root) = &self.root {
            if root.reads_anywhere() && !self.compact {
                s.push_str(&format!(
                    " Drawings can be opened from anywhere on this computer; everything is saved in the working folder {} (relative paths are \
inside it) and saving never replaces a file there.{DROPPED}",
                    root.path().display()
                ));
            } else {
                s.push_str(&format!(
                    " Files are confined to the working folder {}: relative paths are inside it, and saving never replaces a file there.",
                    root.path().display()
                ));
            }
        }
        if let (None, Some(folder)) = (&self.root, &self.folder) {
            s.push_str(&format!(
                " Relative paths and new drawings are in the working folder {}; files anywhere else can be opened and saved too.",
                folder.display()
            ));
            if !self.compact {
                s.push_str(DROPPED);
            }
        }
        if crate::plans::configured() {
            s.push_str(" The company's base floor plans: list_plans gives each plan's specs and path; answer plan questions from it, and save edits of a plan in the working folder.");
        }
        if self.compact {
            s.push_str(" More tools: tool_search, then tool_call.");
        }
        s
    }
    /// Run one tool, as `tools/call` does (`tool_call` included), inside the working folder.
    pub fn call_tool(&mut self, name: &str, args: &Value) -> Result<Value, String> {
        let backend = self.backend.as_mut();
        let compact = self.compact;
        let mut run = move || -> Result<Value, String> {
            if !compact {
                return call_tool(backend, name, args);
            }
            match name {
                "tool_search" => Ok(match compact::search(args) {
                    Ok(v) => json!({"content": [{"type": "text", "text": serde_json::to_string_pretty(&v).unwrap_or_default()}]}),
                    Err(e) => json!({"content": [{"type": "text", "text": e}], "isError": true}),
                }),
                "tool_call" => {
                    let inner = args.get("name").and_then(Value::as_str).ok_or("tool_call needs the tool `name`")?;
                    if compact::META.contains(&inner) {
                        return Err(format!("tool_call can't run {inner}"));
                    }
                    if inner == "find_files" {
                        return Err("find_files isn't offered in compact mode".into());
                    }
                    call_tool(backend, inner, args.get("arguments").unwrap_or(&Value::Null))
                }
                _ if compact::CORE.contains(&name) => call_tool(backend, name, args),
                _ => Err(format!("unknown tool `{name}` (in compact mode, run it with tool_call)")),
            }
        };
        match &self.root {
            Some(root) => file_access::confine(root, run),
            None => run(),
        }
    }
    pub fn backend(&mut self) -> &mut dyn Backend {
        self.backend.as_mut()
    }
    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// Serve newline-delimited JSON-RPC until `input` closes (logs to stderr only).
    pub fn serve(&mut self, input: impl BufRead, mut output: impl Write) -> std::io::Result<()> {
        for line in input.lines() {
            let line = line?;
            if let Some(reply) = self.handle_line(&line) {
                output.write_all(reply.as_bytes())?;
                output.write_all(b"\n")?;
                output.flush()?;
            }
        }
        Ok(())
    }

    pub fn handle_line(&mut self, line: &str) -> Option<String> {
        let line = line.trim();
        if line.is_empty() {
            return None;
        }
        let reply = match serde_json::from_str::<Value>(line) {
            // JSON-RPC 2.0: an empty batch is one Invalid Request, not silence.
            Ok(Value::Array(batch)) if batch.is_empty() => Some(error(Value::Null, INVALID_REQUEST, "empty batch")),
            Ok(Value::Array(batch)) => {
                let replies: Vec<Value> = batch.into_iter().filter_map(|m| self.handle(m)).collect();
                (!replies.is_empty()).then_some(Value::Array(replies))
            }
            Ok(msg) => self.handle(msg),
            Err(e) => Some(error(Value::Null, PARSE_ERROR, format!("parse error: {e}"))),
        };
        reply.map(|r| r.to_string())
    }

    pub fn handle(&mut self, msg: Value) -> Option<Value> {
        let Value::Object(o) = &msg else { return Some(error(Value::Null, INVALID_REQUEST, "message must be an object")) };
        let id = o.get("id").cloned();
        let Some(method) = o.get("method").and_then(Value::as_str) else {
            if o.contains_key("result") || o.contains_key("error") {
                return None;
            }
            return Some(error(id.unwrap_or(Value::Null), INVALID_REQUEST, "missing `method`"));
        };
        let params = o.get("params").cloned().unwrap_or(Value::Null);
        let Some(id) = id else {
            if method == "notifications/initialized" {
                self.initialized = true;
            }
            return None;
        };
        Some(match self.request(method, &params) {
            Ok(r) => response(id, r),
            Err((code, m)) => error(id, code, m),
        })
    }

    fn request(&mut self, method: &str, params: &Value) -> Result<Value, (i64, String)> {
        match method {
            "initialize" => {
                let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOL_VERSION);
                let version = if SUPPORTED.contains(&asked) { asked } else { PROTOCOL_VERSION };
                Ok(json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {"listChanged": false}, "resources": {"listChanged": false}},
                    "serverInfo": {"name": "cadcraft", "title": "CADCraft", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": self.instructions(),
                }))
            }
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": self.tools()})),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).ok_or((INVALID_PARAMS, "missing tool `name`".to_string()))?;
                let args = params.get("arguments").unwrap_or(&Value::Null);
                self.call_tool(name, args).map_err(|m| (INVALID_PARAMS, m))
            }
            "resources/list" => Ok(json!({"resources": [
                {"uri": "cadcraft://drawing", "name": "Active drawing", "mimeType": "application/json"},
                {"uri": "cadcraft://commands", "name": "Command catalog", "mimeType": "application/json"},
            ]})),
            "resources/read" => {
                let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
                let backend = self.backend.as_mut();
                let mut read = || match uri {
                    "cadcraft://drawing" => backend.call("drawing.inspect", json!({})).map_err(|e| (-32603, e)),
                    "cadcraft://commands" => backend.call("engine.commands", json!({})).map_err(|e| (-32603, e)),
                    _ => Err((-32002, format!("unknown resource `{uri}`"))),
                };
                let v = match &self.root {
                    Some(root) => file_access::confine(root, read)?,
                    None => read()?,
                };
                Ok(json!({"contents": [{"uri": uri, "mimeType": "application/json", "text": v.to_string()}]}))
            }
            _ => Err((METHOD_NOT_FOUND, format!("method `{method}` not found"))),
        }
    }
}
