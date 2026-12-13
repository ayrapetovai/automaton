//! MCP client (stage 6, GRILLING 6.2–6.4): stdio servers configured in
//! `mcp.toml`; JSON-RPC 2.0 messages newline-delimited over the subprocess
//! stdin/stdout (MCP spec 2025-06-18).

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};

use crate::llm::types::{ToolDef, ToolFunction};

/// One `[[server]]` entry of an mcp.toml file.
#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct McpFile {
    #[serde(default)]
    server: Vec<ServerConfig>,
}

/// Per-call JSON-RPC timeout (GRILLING 6.3).
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// The MCP protocol version automaton announces (servers negotiate down if
/// they do not support it).
const PROTOCOL_VERSION: &str = "2025-06-18";

/// The user-level mcp.toml path: `<config>/automaton/mcp.toml` (GRILLING
/// 6.2; the `dirs` crate — XDG_CONFIG_HOME or ~/.config on Linux).
pub fn user_config_path() -> Option<std::path::PathBuf> {
    crate::config::automaton_config_dir().map(|dir| dir.join("mcp.toml"))
}

/// Loads the server configs: the user level first, the project level
/// (`.automaton/mcp.toml` under `project_dir`) second; on a name collision
/// the project entry wins (GRILLING 6.2). Missing files are simply empty.
pub fn load_configs(user_path: Option<&Path>, project_dir: &Path) -> Result<Vec<ServerConfig>> {
    let mut configs: Vec<ServerConfig> = Vec::new();
    if let Some(path) = user_path {
        configs.extend(load_file(path)?);
    }
    configs.extend(load_file(&project_dir.join(".automaton").join("mcp.toml"))?);

    // Project wins on a name collision; the first occurrence's position is kept.
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut result: Vec<ServerConfig> = Vec::with_capacity(configs.len());
    for config in configs {
        match seen.get(&config.name) {
            Some(&index) => result[index] = config,
            None => {
                seen.insert(config.name.clone(), result.len());
                result.push(config);
            }
        }
    }
    Ok(result)
}

fn load_file(path: &Path) -> Result<Vec<ServerConfig>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()));
        }
    };
    let file: McpFile =
        toml::from_str(&text).with_context(|| format!("invalid mcp config {}", path.display()))?;
    Ok(file.server)
}

/// One tool of an MCP server (a `tools/list` entry).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// The JSON Schema of the tool's arguments (spec: `inputSchema`).
    pub input_schema: Value,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolsPage {
    #[serde(default)]
    tools: Vec<McpTool>,
    #[serde(default)]
    next_cursor: Option<String>,
}

/// The outcome of an MCP tool call.
#[derive(Debug)]
pub struct CallOutcome {
    /// The concatenated text content of the result.
    pub text: String,
    /// Whether the server reported the call as an error (`isError`).
    pub is_error: bool,
}

/// The prefix of an OpenAI-facing MCP tool name (GRILLING 6.4).
pub const TOOL_PREFIX: &str = "mcp__";

/// The OpenAI-facing name of an MCP tool: `mcp__<server>__<tool>`, sanitized
/// to `[A-Za-z0-9_-]` and truncated to the 64-character limit (GRILLING 6.4).
pub fn tool_name(server: &str, tool: &str) -> String {
    let raw = format!("{TOOL_PREFIX}{server}__{tool}");
    let sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    sanitized.chars().take(64).collect()
}

/// The JSON-RPC error the client sends for a server-initiated request: the
/// MVP does not carry out server requests (GRILLING 6.3), but JSON-RPC
/// expects a reply — `-32601 Method not found`.
fn unsupported_request_error(id: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": -32601, "message": "the client does not support server requests" },
    })
}

/// A running MCP server subprocess with its initialized session.
pub struct Server {
    config: ServerConfig,
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    tools: Vec<McpTool>,
}

impl Server {
    /// Spawns the server, performs the initialize handshake, and lists its
    /// tools (GRILLING 6.3).
    pub async fn start(config: ServerConfig) -> Result<Server> {
        let mut builder = tokio::process::Command::new(&config.command);
        builder
            .args(&config.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // The spec: stderr is server logging only (GRILLING 6.2).
            .stderr(Stdio::null())
            // If the session ends abnormally the Server is dropped without
            // shutdown(); without this the subprocess would be orphaned.
            .kill_on_drop(true)
            .envs(&config.env);
        let mut child = builder
            .spawn()
            .with_context(|| format!("failed to spawn the MCP server `{}`", config.command))?;
        let stdin = child
            .stdin
            .take()
            .context("the MCP server stdin is missing")?;
        let stdout = child
            .stdout
            .take()
            .context("the MCP server stdout is missing")?;
        let mut server = Server {
            config,
            child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
            tools: Vec::new(),
        };
        server.initialize().await?;
        server.tools = server.list_all_tools().await?;
        Ok(server)
    }

    /// The initialize request + the initialized notification (MCP lifecycle).
    async fn initialize(&mut self) -> Result<()> {
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "automaton", "version": env!("CARGO_PKG_VERSION") },
        });
        self.request("initialize", params).await?;
        // The initialized notification expects no response.
        self.notify("notifications/initialized").await
    }

    /// Sends one JSON-RPC request and waits for the matching response, with
    /// the call timeout (GRILLING 6.3).
    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.write_message(&message).await?;
        tokio::time::timeout(CALL_TIMEOUT, self.read_response(id))
            .await
            .with_context(|| {
                format!("the MCP server `{}` timed out on `{method}`", self.config.name)
            })?
    }

    /// Sends a notification (no id, no response expected).
    async fn notify(&mut self, method: &str) -> Result<()> {
        self.write_message(&json!({ "jsonrpc": "2.0", "method": method }))
            .await
    }

    async fn write_message(&mut self, message: &Value) -> Result<()> {
        // Newline-delimited JSON; the spec forbids embedded newlines (serde
        // output cannot contain them anyway).
        let mut line =
            serde_json::to_string(message).context("failed to serialize an MCP message")?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .await
            .with_context(|| format!("failed to write to the MCP server `{}`", self.config.name))?;
        self.stdin.flush().await.ok();
        Ok(())
    }

    /// Reads lines until the response to `id` arrives; anything else
    /// (notifications, unparsable lines) is skipped. A server-initiated
    /// request is answered with a JSON-RPC error: the MVP does not carry out
    /// server requests, but JSON-RPC expects a reply, and silence would make
    /// the server wait forever.
    async fn read_response(&mut self, id: u64) -> Result<Value> {
        let mut line = String::new();
        loop {
            line.clear();
            let read = self
                .stdout
                .read_line(&mut line)
                .await
                .with_context(|| format!("failed to read from the MCP server `{}`", self.config.name))?;
            if read == 0 {
                bail!("the MCP server `{}` closed its stdout", self.config.name);
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let message: Value = match serde_json::from_str(trimmed) {
                Ok(value) => value,
                Err(_) => continue,
            };
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(error) = message.get("error") {
                    bail!("the MCP server returned an error: {error}");
                }
                return Ok(message.get("result").cloned().unwrap_or(Value::Null));
            }
            // A request to the client (an id plus a method): refuse it so the
            // server does not block waiting for a reply that never comes.
            if message.get("method").is_some() && message.get("id").is_some() {
                let error = unsupported_request_error(&message["id"]);
                // A failed write only means the server is gone; the next read
                // surfaces the real error.
                let _ = self.write_message(&error).await;
            }
        }
    }

    /// tools/list with pagination followed via `nextCursor` (GRILLING 6.3).
    async fn list_all_tools(&mut self) -> Result<Vec<McpTool>> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = match &cursor {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let result = self.request("tools/list", params).await?;
            let page: ToolsPage = serde_json::from_value(result)
                .context("the MCP server returned an invalid tools/list result")?;
            tools.extend(page.tools);
            match page.next_cursor.filter(|next| !next.is_empty()) {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        Ok(tools)
    }

    /// tools/call: invokes the tool and concatenates its text content.
    pub async fn call_tool(&mut self, name: &str, arguments: Value) -> Result<CallOutcome> {
        let result = self
            .request("tools/call", json!({ "name": name, "arguments": arguments }))
            .await?;
        let content = result
            .get("content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut parts = Vec::new();
        for item in &content {
            if item.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(text) = item.get("text").and_then(Value::as_str) {
                    parts.push(text.to_string());
                }
            }
        }
        Ok(CallOutcome {
            text: parts.join("\n"),
            is_error: result.get("isError").and_then(Value::as_bool).unwrap_or(false),
        })
    }

    /// The server's tools (cached from tools/list).
    pub fn tools(&self) -> &[McpTool] {
        &self.tools
    }

    pub fn name(&self) -> &str {
        &self.config.name
    }

    /// Kills the server subprocess (session end, GRILLING 6.3).
    pub async fn shutdown(&mut self) {
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
    }
}

/// The session's MCP servers: all start together at session start; a server
/// that fails is reported and skipped — never fatal (GRILLING 6.3).
#[derive(Default)]
pub struct Manager {
    servers: Vec<Server>,
}

impl Manager {
    pub async fn start(configs: Vec<ServerConfig>) -> Manager {
        let mut servers = Vec::new();
        for config in configs {
            let name = config.name.clone();
            match Server::start(config).await {
                Ok(server) => {
                    println!(
                        "[mcp] `{name}`: {} tool(s)",
                        server.tools().len()
                    );
                    servers.push(server);
                }
                Err(error) => {
                    eprintln!(
                        "mcp: server `{name}` failed to start ({error:#}); its tools are unavailable"
                    );
                }
            }
        }
        Manager { servers }
    }

    /// The OpenAI tool definitions of all registered MCP tools; on a name
    /// collision after sanitization the first definition wins (GRILLING 6.4).
    pub fn tool_defs(&self) -> Vec<ToolDef> {
        let mut defs = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for server in &self.servers {
            for tool in &server.tools {
                let name = tool_name(server.name(), &tool.name);
                if !seen.insert(name.clone()) {
                    continue;
                }
                defs.push(ToolDef {
                    kind: "function",
                    function: ToolFunction {
                        name,
                        description: format!(
                            "{} [MCP server `{}`]",
                            tool.description,
                            server.name()
                        ),
                        parameters: tool.input_schema.clone(),
                    },
                });
            }
        }
        defs
    }

    /// Resolves a fully-qualified tool name `mcp__<server>__<tool>` to the
    /// server name and the tool's original name (for dispatch and journaling).
    pub fn resolve(&self, full_name: &str) -> Option<(String, String)> {
        for server in &self.servers {
            let target = server
                .tools()
                .iter()
                .find(|tool| tool_name(server.name(), &tool.name) == full_name)
                .map(|tool| tool.name.clone());
            if let Some(name) = target {
                return Some((server.name().to_string(), name));
            }
        }
        None
    }

    /// Calls a resolved tool (see [`Manager::resolve`]); the caller journals
    /// the outcome — every call to a known tool is journaled, successful or
    /// not (GRILLING 6.5, 6.7).
    pub async fn call_resolved(
        &mut self,
        server: &str,
        tool: &str,
        arguments: Value,
    ) -> Result<CallOutcome> {
        for candidate in &mut self.servers {
            if candidate.name() == server {
                return candidate.call_tool(tool, arguments).await;
            }
        }
        bail!("unknown MCP server `{server}`")
    }

    /// Kills all server subprocesses.
    pub async fn shutdown(&mut self) {
        for server in &mut self.servers {
            server.shutdown().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("automaton_mcp_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn tool_names_are_sanitized_and_truncated() {
        assert_eq!(tool_name("semantic-memory", "code_search"), "mcp__semantic-memory__code_search");
        assert_eq!(tool_name("srv", "weird name!"), "mcp__srv__weird_name_");
        let long = tool_name("s", &"x".repeat(100));
        assert_eq!(long.len(), 64);
    }

    #[test]
    fn server_requests_get_a_json_rpc_error_reply() {
        // The id is echoed back as-is (it may be a string); the code is the
        // JSON-RPC "method not found".
        let error = unsupported_request_error(&json!("srv-1"));
        assert_eq!(error["jsonrpc"], "2.0");
        assert_eq!(error["id"], json!("srv-1"));
        assert_eq!(error["error"]["code"], -32601);
    }

    #[test]
    fn configs_load_and_project_wins_on_collision() {
        let user_dir = temp_dir("user");
        let project = temp_dir("project");
        std::fs::write(
            user_dir.join("mcp.toml"),
            r#"
[[server]]
name = "alpha"
command = "user-alpha"

[[server]]
name = "beta"
command = "user-beta"
"#,
        )
        .unwrap();
        std::fs::create_dir_all(project.join(".automaton")).unwrap();
        std::fs::write(
            project.join(".automaton").join("mcp.toml"),
            r#"
[[server]]
name = "beta"
command = "project-beta"

[[server]]
name = "gamma"
command = "gamma"
args = ["--flag"]
"#,
        )
        .unwrap();

        let configs = load_configs(Some(&user_dir.join("mcp.toml")), &project).unwrap();
        let names: Vec<_> = configs.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["alpha", "beta", "gamma"]);
        assert_eq!(configs[1].command, "project-beta"); // project won
        assert_eq!(configs[2].args, ["--flag"]);
        std::fs::remove_dir_all(&user_dir).unwrap();
        std::fs::remove_dir_all(&project).unwrap();
    }

    #[test]
    fn missing_config_files_are_empty() {
        let project = temp_dir("empty");
        let configs = load_configs(None, &project).unwrap();
        assert!(configs.is_empty());
        std::fs::remove_dir_all(&project).unwrap();
    }

    #[test]
    fn invalid_config_is_an_error() {
        let dir = temp_dir("invalid");
        let path = dir.join("mcp.toml");
        std::fs::write(&path, "not = [toml").unwrap();
        assert!(load_configs(Some(&path), &dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn server_entries_parse_with_defaults() {
        let configs: McpFile = toml::from_str(
            r#"
[[server]]
name = "s"
command = "cmd"
env = { KEY = "value" }
"#,
        )
        .unwrap();
        assert_eq!(configs.server.len(), 1);
        assert!(configs.server[0].args.is_empty());
        assert_eq!(configs.server[0].env.get("KEY").map(String::as_str), Some("value"));
    }

    #[test]
    fn tools_page_parses_camel_case() {
        let page: ToolsPage = serde_json::from_value(json!({
            "tools": [{
                "name": "code_search",
                "description": "Search the code",
                "inputSchema": { "type": "object", "properties": { "query": { "type": "string" } } }
            }],
            "nextCursor": "page-2"
        }))
        .unwrap();
        assert_eq!(page.tools.len(), 1);
        assert_eq!(page.tools[0].name, "code_search");
        assert_eq!(page.tools[0].input_schema["type"], "object");
        assert_eq!(page.next_cursor.as_deref(), Some("page-2"));
    }

    /// A mock MCP server written in sh: serves two pages of tools (the
    /// second only after `nextCursor` was followed) and answers
    /// `tools/call` with a fixed text result.
    #[cfg(unix)]
    fn paged_mock_script() -> &'static str {
        r#"
pages=0
while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/^{"id":\([0-9]*\),.*/\1/p')
    case "$line" in
        *'"method":"initialize"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"mock","version":"0"}}}\n' "$id"
            ;;
        *'"method":"tools/list"'*)
            pages=$((pages+1))
            if [ "$pages" -eq 1 ]; then
                printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"alpha","description":"","inputSchema":{}}],"nextCursor":"page-2"}}\n' "$id"
            else
                printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"beta","description":"","inputSchema":{}}]}}\n' "$id"
            fi
            ;;
        *'"method":"tools/call"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"mock result"}]}}\n' "$id"
            ;;
    esac
done
"#
    }

    #[cfg(unix)]
    fn mock_config(name: &str) -> ServerConfig {
        ServerConfig {
            name: name.to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), paged_mock_script().to_string()],
            env: Default::default(),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_server_request_is_answered_or_the_handshake_dies() {
        // The mock sends an unsolicited request at initialize and only then
        // answers initialize — after the client's reply to the request
        // arrives. Without the -32601 reply (GRILLING 6.3/6.8) the two sides
        // deadlock: the client times out and the handshake fails.
        let script = r#"
while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/^{"id":\([0-9]*\),.*/\1/p')
    case "$line" in
        *'"method":"initialize"'*)
            printf '{"jsonrpc":"2.0","id":"srv-1","method":"ping","params":{}}\n'
            IFS= read -r reply
            printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"mock","version":"0"}}}\n' "$id"
            ;;
        *'"method":"tools/list"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[]}}\n' "$id"
            ;;
    esac
done
"#;
        let config = ServerConfig {
            name: "strict".to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), script.to_string()],
            env: Default::default(),
        };
        let mut server = Server::start(config).await.unwrap();
        assert!(server.tools().is_empty());
        server.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tools_list_follows_pagination_and_calls_work() {
        let mut server = Server::start(mock_config("paged")).await.unwrap();
        // The second page is only fetched after the first `nextCursor`.
        let names: Vec<_> = server.tools().iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["alpha", "beta"]);

        let outcome = server.call_tool("alpha", json!({})).await.unwrap();
        assert_eq!(outcome.text, "mock result");
        assert!(!outcome.is_error);

        server.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn manager_deduplicates_collisions_and_resolves_calls() {
        // Two servers under the same name: every full tool name collides
        // after sanitization; the first definition wins (GRILLING 6.4).
        let mut manager = Manager::start(vec![
            mock_config("srv"),
            mock_config("srv"),
        ])
        .await;
        let defs = manager.tool_defs();
        let names: Vec<_> = defs
            .iter()
            .map(|def| def.function.name.as_str())
            .collect();
        assert_eq!(names, ["mcp__srv__alpha", "mcp__srv__beta"]);

        // resolve returns the server and the tool's original name.
        assert_eq!(
            manager.resolve("mcp__srv__alpha"),
            Some(("srv".to_string(), "alpha".to_string()))
        );
        assert_eq!(manager.resolve("mcp__nope__alpha"), None);

        let outcome = manager.call_resolved("srv", "alpha", json!({})).await.unwrap();
        assert_eq!(outcome.text, "mock result");

        manager.shutdown().await;
    }
}
