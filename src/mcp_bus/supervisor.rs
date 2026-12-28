use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot, Mutex};

use crate::workspace::AppConfig;
use crate::{Error, Result};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, rename = "inputSchema")]
    pub input_schema: Value,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AppStatus {
    Starting,
    Running { label: String, server: String, tools: Vec<McpTool> },
    Stopped,
    Error { message: String },
}

/// Events the supervisor reports (forwarded to the UI activity log).
#[derive(Debug, Clone, Serialize)]
pub struct SupervisorEvent {
    pub app: String,
    pub status: AppStatus,
    pub log: Option<String>,
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>;

struct Server {
    child: Child,
    stdin: ChildStdin,
    pending: Pending,
    next_id: AtomicU64,
    tools: Vec<McpTool>,
}

impl Server {
    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send(&msg).await?;
        let resp = tokio::time::timeout(REQUEST_TIMEOUT, rx)
            .await
            .map_err(|_| Error::Mcp(format!("`{method}` timed out")))?
            .map_err(|_| Error::Mcp("server closed".into()))?;
        if let Some(err) = resp.get("error") {
            return Err(Error::Mcp(format!("`{method}` failed: {err}")));
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params})).await
    }

    async fn send(&mut self, msg: &Value) -> Result<()> {
        let mut line = serde_json::to_vec(msg)?;
        line.push(b'\n');
        self.stdin.write_all(&line).await?;
        self.stdin.flush().await?;
        Ok(())
    }
}

/// Owns every running MCP server for the mounted workspace.
pub struct Supervisor {
    servers: Mutex<BTreeMap<String, Server>>,
    status: Mutex<BTreeMap<String, AppStatus>>,
    events: mpsc::UnboundedSender<SupervisorEvent>,
    /// Executable used for `command = "builtin"` apps.
    builtin_exe: PathBuf,
    builtin_args: Vec<String>,
    cwd: Mutex<Option<PathBuf>>,
}

impl Supervisor {
    /// `builtin_exe` + `builtin_args` is the command line for the bundled
    /// simulated MCP server; the app profile name is appended.
    pub fn new(
        builtin_exe: PathBuf,
        builtin_args: Vec<String>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<SupervisorEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let s = Arc::new(Self {
            servers: Mutex::new(BTreeMap::new()),
            status: Mutex::new(BTreeMap::new()),
            events: tx,
            builtin_exe,
            builtin_args,
            cwd: Mutex::new(None),
        });
        (s, rx)
    }

    /// Working directory for spawned servers (the mounted workspace dir).
    pub async fn set_cwd(&self, dir: Option<PathBuf>) {
        *self.cwd.lock().await = dir;
    }

    async fn set_status(&self, app: &str, status: AppStatus, log: Option<String>) {
        self.status.lock().await.insert(app.to_string(), status.clone());
        let _ = self.events.send(SupervisorEvent { app: app.to_string(), status, log });
    }

    pub async fn statuses(&self) -> BTreeMap<String, AppStatus> {
        self.status.lock().await.clone()
    }

    pub async fn tools(&self) -> Vec<(String, McpTool)> {
        let servers = self.servers.lock().await;
        servers.iter().flat_map(|(n, s)| s.tools.iter().map(move |t| (n.clone(), t.clone()))).collect()
    }

    /// Spawn every autostart app; failures are reported per app, never fatal.
    pub async fn start_all(&self, apps: &[AppConfig]) {
        for app in apps.iter().filter(|a| a.autostart) {
            if let Err(e) = self.start(app).await {
                self.set_status(&app.name, AppStatus::Error { message: e.to_string() }, Some(e.to_string())).await;
            }
        }
    }

    pub async fn start(&self, app: &AppConfig) -> Result<Vec<McpTool>> {
        self.stop(&app.name).await;
        self.set_status(&app.name, AppStatus::Starting, Some(format!("Starting {}", app.name))).await;

        let (program, args) = if app.command == "builtin" {
            let mut a = self.builtin_args.clone();
            a.extend(app.args.iter().cloned());
            (self.builtin_exe.clone(), a)
        } else {
            (PathBuf::from(&app.command), app.args.clone())
        };
        let mut cmd = Command::new(&program);
        cmd.args(&args)
            .envs(&app.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(dir) = self.cwd.lock().await.clone() {
            cmd.current_dir(dir);
        }
        #[cfg(windows)]
        {
            // CREATE_NO_WINDOW: don't flash a console for each server.
            cmd.creation_flags(0x0800_0000);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| Error::Mcp(format!("cannot start `{}`: {e}", program.display())))?;

        let stdin = child.stdin.take().ok_or_else(|| Error::Mcp("no stdin".into()))?;
        let stdout = child.stdout.take().ok_or_else(|| Error::Mcp("no stdout".into()))?;
        let stderr = child.stderr.take();
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));

        // Reader: route responses to waiting requests.
        let p = pending.clone();
        let ev = self.events.clone();
        let name = app.name.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                if let Some(id) = v.get("id").and_then(Value::as_u64) {
                    if let Some(tx) = p.lock().await.remove(&id) {
                        let _ = tx.send(v);
                    }
                } else if let Some(m) = v.get("method").and_then(Value::as_str) {
                    let _ = ev.send(SupervisorEvent {
                        app: name.clone(),
                        status: AppStatus::Starting,
                        log: Some(format!("{name}: notification {m}")),
                    });
                }
            }
            // stdout closed: fail any waiters.
            p.lock().await.clear();
        });
        if let Some(err) = stderr {
            let ev = self.events.clone();
            let name = app.name.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(err).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let _ = ev.send(SupervisorEvent {
                        app: name.clone(),
                        status: AppStatus::Starting,
                        log: Some(format!("{name}: {line}")),
                    });
                }
            });
        }

        let mut server = Server { child, stdin, pending, next_id: AtomicU64::new(1), tools: vec![] };
        let init = server
            .request(
                "initialize",
                json!({
                    "protocolVersion": super::PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "skillbridge", "version": env!("CARGO_PKG_VERSION")}
                }),
            )
            .await;
        let init = match init {
            Ok(v) => v,
            Err(e) => {
                let _ = server.child.kill().await;
                return Err(e);
            }
        };
        server.notify("notifications/initialized", json!({})).await?;
        let listed = server.request("tools/list", json!({})).await?;
        let tools: Vec<McpTool> = serde_json::from_value(listed.get("tools").cloned().unwrap_or(json!([])))?;
        server.tools = tools.clone();
        let server_name = init
            .pointer("/serverInfo/name")
            .and_then(Value::as_str)
            .unwrap_or("mcp-server")
            .to_string();

        self.servers.lock().await.insert(app.name.clone(), server);
        self.set_status(
            &app.name,
            AppStatus::Running { label: app.ready_label.clone(), server: server_name, tools: tools.clone() },
            Some(format!("{} connected, {} tools", app.name, tools.len())),
        )
        .await;
        Ok(tools)
    }

    pub async fn call_tool(&self, app: &str, tool: &str, arguments: Value) -> Result<Value> {
        let mut servers = self.servers.lock().await;
        let s = servers.get_mut(app).ok_or_else(|| Error::Mcp(format!("app `{app}` is not running")))?;
        s.request("tools/call", json!({"name": tool, "arguments": arguments})).await
    }

    /// Graceful stop: close stdin, wait briefly, then kill.
    pub async fn stop(&self, app: &str) -> bool {
        let server = self.servers.lock().await.remove(app);
        let Some(mut s) = server else { return false };
        drop(s.stdin);
        match tokio::time::timeout(SHUTDOWN_GRACE, s.child.wait()).await {
            Ok(_) => {}
            Err(_) => {
                let _ = s.child.kill().await;
            }
        }
        self.set_status(app, AppStatus::Stopped, Some(format!("{app} stopped"))).await;
        true
    }

    pub async fn stop_all(&self) {
        let names: Vec<String> = self.servers.lock().await.keys().cloned().collect();
        for n in names {
            self.stop(&n).await;
        }
        self.status.lock().await.clear();
    }

    pub async fn running(&self) -> Vec<String> {
        self.servers.lock().await.keys().cloned().collect()
    }
}
