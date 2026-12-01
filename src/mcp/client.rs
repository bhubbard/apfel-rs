// ============================================================================
// client.rs — MCP subprocess client and manager
// Part of apfel-rs
// ============================================================================

use crate::core::error::ApfelError;
use crate::core::models::OpenAITool;
use crate::core::security::scrub_mcp_environment;
use crate::mcp::protocol::{MCPProtocol, McpConfig, McpServerConfig};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio::time::timeout;

/// Represents an active subprocess connection to an external MCP server.
pub struct MCPConnection {
    command_path: String,
    tools: Vec<OpenAITool>,
    stdin: Mutex<ChildStdin>,
    reader: Mutex<BufReader<ChildStdout>>,
    child: Mutex<Child>,
    next_id: AtomicUsize,
    timeout_duration: Duration,
}

impl std::fmt::Debug for MCPConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MCPConnection")
            .field("command_path", &self.command_path)
            .field("tools", &self.tools)
            .field("next_id", &self.next_id)
            .field("timeout_duration", &self.timeout_duration)
            .finish()
    }
}

pub fn parse_command_line(cmd: &str) -> Result<(String, Vec<String>), ApfelError> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return Err(ApfelError::MCP("Empty MCP command".to_string()));
    }
    // If the path exists as-is on the filesystem (even with spaces), treat as executable with no extra args
    if std::path::Path::new(trimmed).exists() {
        return Ok((trimmed.to_string(), Vec::new()));
    }

    // Parse shell-style tokens respecting single and double quotes
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut escaped = false;

    for ch in trimmed.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
        } else if ch == '\\' && !in_single_quote {
            escaped = true;
        } else if ch == '\'' && !in_double_quote {
            in_single_quote = !in_single_quote;
        } else if ch == '"' && !in_single_quote {
            in_double_quote = !in_double_quote;
        } else if ch.is_whitespace() && !in_single_quote && !in_double_quote {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }

    if tokens.is_empty() {
        return Err(ApfelError::MCP("Empty MCP command".to_string()));
    }

    let program = tokens.remove(0);
    Ok((program, tokens))
}

impl MCPConnection {
    pub async fn spawn(command_path: &str, timeout_secs: u64) -> Result<Self, ApfelError> {
        let mut cmd = if command_path.ends_with(".py") {
            let mut c = Command::new("python3");
            c.arg(command_path);
            c
        } else {
            let (program, args) = parse_command_line(command_path)?;
            let mut c = Command::new(program);
            for arg in args {
                c.arg(arg);
            }
            c
        };

        // Clean parent env to avoid leaking sensitive tokens
        let parent_env: HashMap<String, String> = std::env::vars().collect();
        let scrubbed = scrub_mcp_environment(&parent_env);
        cmd.env_clear();
        cmd.envs(scrubbed);

        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::null());

        let mut child = cmd.spawn().map_err(|e| {
            ApfelError::MCP(format!(
                "Failed to spawn MCP server '{}': {}",
                command_path, e
            ))
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| ApfelError::MCP("Failed to open child stdin".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ApfelError::MCP("Failed to open child stdout".to_string()))?;

        let reader = BufReader::new(stdout);
        let timeout_duration = Duration::from_secs(timeout_secs.max(1));

        let conn = Self {
            command_path: command_path.to_string(),
            tools: Vec::new(),
            stdin: Mutex::new(stdin),
            reader: Mutex::new(reader),
            child: Mutex::new(child),
            next_id: AtomicUsize::new(1),
            timeout_duration,
        };

        // Initialize handshake
        let mut conn = conn;
        conn.handshake().await?;
        Ok(conn)
    }

    pub async fn spawn_server(
        name: &str,
        config: &McpServerConfig,
        timeout_secs: u64,
    ) -> Result<Self, ApfelError> {
        let mut cmd = if config.command.ends_with(".py") {
            let mut c = Command::new("python3");
            c.arg(&config.command);
            for arg in &config.args {
                c.arg(arg);
            }
            c
        } else if !config.args.is_empty() {
            // When args are explicitly provided, command is the executable binary/path intact (preserving spaces)
            let trimmed = config.command.trim();
            if trimmed.is_empty() {
                return Err(ApfelError::MCP(format!(
                    "Empty command for MCP server '{}'",
                    name
                )));
            }
            let mut c = Command::new(trimmed);
            for arg in &config.args {
                c.arg(arg);
            }
            c
        } else {
            // Parse command string respecting spaces and shell quoting
            let (program, args) = parse_command_line(&config.command)
                .map_err(|_| ApfelError::MCP(format!("Empty command for MCP server '{}'", name)))?;
            let mut c = Command::new(program);
            for arg in args {
                c.arg(arg);
            }
            c
        };

        // Clean parent env to avoid leaking sensitive tokens
        let parent_env: HashMap<String, String> = std::env::vars().collect();
        let mut scrubbed = scrub_mcp_environment(&parent_env);
        for (k, v) in &config.env {
            scrubbed.insert(k.clone(), v.clone());
        }
        cmd.env_clear();
        cmd.envs(scrubbed);

        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::null());

        let mut child = cmd.spawn().map_err(|e| {
            ApfelError::MCP(format!(
                "Failed to spawn MCP server '{}' (command '{}'): {}",
                name, config.command, e
            ))
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| ApfelError::MCP("Failed to open child stdin".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ApfelError::MCP("Failed to open child stdout".to_string()))?;

        let reader = BufReader::new(stdout);
        let timeout_duration = Duration::from_secs(timeout_secs.max(1));

        let command_path = if config.args.is_empty() {
            config.command.clone()
        } else {
            format!("{} {}", config.command, config.args.join(" "))
        };

        let conn = Self {
            command_path,
            tools: Vec::new(),
            stdin: Mutex::new(stdin),
            reader: Mutex::new(reader),
            child: Mutex::new(child),
            next_id: AtomicUsize::new(1),
            timeout_duration,
        };

        let mut conn = conn;
        conn.handshake().await?;
        Ok(conn)
    }

    async fn handshake(&mut self) -> Result<(), ApfelError> {
        let init_id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let req = MCPProtocol::initialize_request(init_id);
        let resp = self.send_and_receive(&req).await?;
        let _server_info = MCPProtocol::parse_initialize_response(&resp)?;

        // Send initialized notification (fire and forget)
        let notify = MCPProtocol::initialized_notification();
        self.send_only(&notify).await?;

        // List tools
        let list_id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let list_req = MCPProtocol::tools_list_request(list_id);
        let list_resp = self.send_and_receive(&list_req).await?;
        self.tools = MCPProtocol::parse_tools_list_response(&list_resp)?;

        Ok(())
    }

    pub fn command_path(&self) -> &str {
        &self.command_path
    }

    pub fn tools(&self) -> &[OpenAITool] {
        &self.tools
    }

    pub async fn call_tool(
        &self,
        name: &str,
        arguments: &str,
    ) -> Result<(String, bool), ApfelError> {
        MCPProtocol::validate_tool_arguments(name, arguments)?;
        let call_id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let req = MCPProtocol::tools_call_request(call_id, name, arguments);
        let resp = self.send_and_receive(&req).await?;
        MCPProtocol::parse_tools_call_response(&resp)
    }

    async fn send_only(&self, line: &str) -> Result<(), ApfelError> {
        // Hold the stdin lock across write_all and flush to ensure message frame
        // atomicity across concurrent callers before releasing it for subsequent writes.
        let mut stdin = self.stdin.lock().await;
        stdin
            .write_all(format!("{}\n", line).as_bytes())
            .await
            .map_err(|e| ApfelError::MCP(format!("Failed to write to MCP stdin: {}", e)))?;
        stdin
            .flush()
            .await
            .map_err(|e| ApfelError::MCP(format!("Failed to flush MCP stdin: {}", e)))?;
        Ok(())
    }

    async fn send_and_receive(&self, line: &str) -> Result<String, ApfelError> {
        let mut reader = self.reader.lock().await;

        // Hold the stdin lock across write_all and flush to ensure message frame
        // atomicity across concurrent callers before releasing it for subsequent writes.
        // The lock is explicitly scoped in a block so stdin is released before awaiting the response read.
        {
            let mut stdin = self.stdin.lock().await;
            stdin
                .write_all(format!("{}\n", line).as_bytes())
                .await
                .map_err(|e| ApfelError::MCP(format!("Failed to write to MCP server: {}", e)))?;
            stdin
                .flush()
                .await
                .map_err(|e| ApfelError::MCP(format!("Failed to flush to MCP server: {}", e)))?;
        }

        let mut line_buf = String::new();
        let read_future = reader.read_line(&mut line_buf);

        match timeout(self.timeout_duration, read_future).await {
            Ok(Ok(0)) => Err(ApfelError::MCP(
                "MCP server closed connection unexpectedly".to_string(),
            )),
            Ok(Ok(_)) => Ok(line_buf.trim().to_string()),
            Ok(Err(e)) => Err(ApfelError::MCP(format!(
                "Read error from MCP server: {}",
                e
            ))),
            Err(_) => Err(ApfelError::MCP(format!(
                "MCP server timed out after {}s",
                self.timeout_duration.as_secs()
            ))),
        }
    }
}

impl Drop for MCPConnection {
    fn drop(&mut self) {
        if let Ok(mut child) = self.child.try_lock() {
            let _ = child.start_kill();
        }
    }
}

/// Coordinates tool dispatch across multiple running MCP server child processes.
#[derive(Clone, Debug)]
pub struct MCPManager {
    connections: Vec<Arc<MCPConnection>>,
}

impl MCPManager {
    pub async fn load_servers(
        server_paths: &[String],
        timeout_secs: u64,
    ) -> Result<Self, ApfelError> {
        let mut conns = Vec::new();
        for path in server_paths {
            let conn = MCPConnection::spawn(path, timeout_secs).await?;
            conns.push(Arc::new(conn));
        }
        Ok(Self { connections: conns })
    }

    pub async fn load_config(config: &McpConfig, timeout_secs: u64) -> Result<Self, ApfelError> {
        let mut conns = Vec::new();
        let mut servers: Vec<(String, McpServerConfig)> =
            config.all_servers().into_iter().collect();
        servers.sort_by(|a, b| a.0.cmp(&b.0));

        for (name, srv_config) in servers {
            let conn = MCPConnection::spawn_server(&name, &srv_config, timeout_secs).await?;
            conns.push(Arc::new(conn));
        }
        Ok(Self { connections: conns })
    }

    pub async fn load_config_file(
        path: impl AsRef<std::path::Path>,
        timeout_secs: u64,
    ) -> Result<Self, ApfelError> {
        let content = std::fs::read_to_string(path.as_ref()).map_err(|e| {
            ApfelError::MCP(format!(
                "Failed to read MCP config file '{}': {}",
                path.as_ref().display(),
                e
            ))
        })?;
        let config = McpConfig::parse(&content)?;
        Self::load_config(&config, timeout_secs).await
    }

    pub fn into_connections(self) -> Vec<Arc<MCPConnection>> {
        self.connections
    }

    pub fn from_connections(connections: Vec<Arc<MCPConnection>>) -> Self {
        Self { connections }
    }

    pub fn all_tools(&self) -> Vec<OpenAITool> {
        let mut out = Vec::new();
        for conn in &self.connections {
            out.extend(conn.tools().iter().cloned());
        }
        out
    }

    pub async fn call_tool(
        &self,
        name: &str,
        arguments: &str,
    ) -> Option<Result<(String, bool), ApfelError>> {
        for conn in &self.connections {
            if conn.tools().iter().any(|t| t.function.name == name) {
                return Some(conn.call_tool(name, arguments).await);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_command_line_simple() {
        let (prog, args) =
            parse_command_line("npx -y @modelcontextprotocol/server-sqlite").unwrap();
        assert_eq!(prog, "npx");
        assert_eq!(args, vec!["-y", "@modelcontextprotocol/server-sqlite"]);
    }

    #[test]
    fn test_parse_command_line_with_quotes() {
        let (prog, args) =
            parse_command_line("\"/Users/bhubbard/PROJECTS/CALL JACOB/server\" --port 3000")
                .unwrap();
        assert_eq!(prog, "/Users/bhubbard/PROJECTS/CALL JACOB/server");
        assert_eq!(args, vec!["--port", "3000"]);
    }

    #[test]
    fn test_parse_command_line_empty() {
        assert!(parse_command_line("   ").is_err());
    }
}
