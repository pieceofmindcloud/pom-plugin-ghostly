//! The POM's plugin tools, as the phone assistant (`crate::assistant`) uses
//! them: every active plugin's MCP tools and the node's built-ins, and the
//! plugins' events.
//!
//! With the dedicated key the node hands this plugin in `host.configure.mcp`
//! (a `plugin_tools` key, never the model key), one MCP session (rmcp,
//! streamable HTTP) is kept open on `<mcp url>?plugins=<codes>`, the codes of
//! the plugins that offer tools now (`GET <host_api>/tools`). Its tools are
//! the node's `pom.*` built-ins plus `<code>.<tool>` of each opened plugin;
//! the plugins' events arrive as `notifications/message` with `data:
//! {plugin, type, payload}` and go to `on_event`. The session is opened again
//! when the set of plugins changes or it drops.
//!
//! A POM older than the `ghostly` MCP key gives no `mcp`: then the same tools,
//! without the built-ins and without events, come from the node's loopback
//! API (`GET /tools`, `POST /tools/call`).

// The node carries plugin events as MCP logging notifications, which the
// protocol marks deprecated (SEP-2577); that is the node's contract today.
#![allow(deprecated)]

use crate::node_api::NodeApi;
use rmcp::model::{CallToolRequestParams, ClientConfig, LoggingMessageNotificationParam};
use rmcp::service::NotificationContext;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::{ClientHandler, RoleClient, ServiceExt};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// This plugin's own code: its tools are never offered to its own assistant.
const OWN_CODE: &str = "ghostly";
/// A tool call through the node: it gives a plugin 10 s, `pom.ask_user` up to 110 s.
const CALL_TIMEOUT: Duration = Duration::from_secs(120);
/// How often the open session checks whether the plugins with tools changed.
const PLUGINS_EVERY: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_secs(5);

/// `host.configure.mcp`: the node's local `/mcp` and this plugin's key.
#[derive(Clone, PartialEq, Eq)]
pub struct McpAccess {
    pub url: String,
    pub api_key: String,
}

impl std::fmt::Debug for McpAccess {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpAccess")
            .field("url", &self.url)
            .field("api_key", &"<hidden>")
            .finish()
    }
}

impl McpAccess {
    /// Only a loopback URL with a key is used.
    pub fn from_configure(request: &Value) -> Option<Self> {
        let url = request["mcp"]["url"].as_str()?.trim_end_matches('/');
        let api_key = request["mcp"]["api_key"].as_str()?;
        let loopback = ["http://127.0.0.1:", "http://localhost:", "http://[::1]:"]
            .iter()
            .any(|prefix| url.starts_with(prefix));
        (loopback && !api_key.is_empty()).then(|| Self {
            url: url.to_owned(),
            api_key: api_key.to_owned(),
        })
    }
}

/// One tool as the assistant offers it to the model.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolSpec {
    /// `<code>.<tool>` or `pom.<tool>`, as the node names it.
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub destructive: bool,
}

impl ToolSpec {
    /// From an MCP `Tool` as JSON (`name`, `description`, `inputSchema`, `annotations`).
    pub fn from_mcp(tool: &Value) -> Option<Self> {
        let name = tool["name"].as_str()?.to_owned();
        Some(Self {
            name,
            description: tool["description"].as_str().unwrap_or_default().to_owned(),
            input_schema: schema_or_empty(&tool["inputSchema"]),
            destructive: tool["annotations"]["destructiveHint"].as_bool() == Some(true),
        })
    }
}

fn schema_or_empty(schema: &Value) -> Value {
    if schema.is_object() {
        schema.clone()
    } else {
        json!({"type": "object", "properties": {}})
    }
}

/// The node's `GET /tools` answer as specs, this plugin's own left out.
pub fn specs_from_groups(groups: &Value) -> Vec<ToolSpec> {
    let mut specs = Vec::new();
    for group in groups["groups"].as_array().into_iter().flatten() {
        let Some(code) = group["code"].as_str() else {
            continue;
        };
        if code == OWN_CODE {
            continue;
        }
        for tool in group["tools"].as_array().into_iter().flatten() {
            let Some(name) = tool["name"].as_str() else {
                continue;
            };
            specs.push(ToolSpec {
                name: format!("{code}.{name}"),
                description: tool["description"].as_str().unwrap_or_default().to_owned(),
                input_schema: schema_or_empty(&tool["input_schema"]),
                destructive: tool["destructive"].as_bool() == Some(true),
            });
        }
    }
    specs
}

/// The codes of the plugins in a `GET /tools` answer, sorted, this plugin's left out.
pub fn plugin_codes(groups: &Value) -> Vec<String> {
    let mut codes: Vec<String> = groups["groups"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|group| group["code"].as_str())
        .filter(|code| *code != OWN_CODE && valid_code(code))
        .map(str::to_owned)
        .collect();
    codes.sort();
    codes.dedup();
    codes
}

fn valid_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= 64
        && code
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// `<url>?plugins=a,b`: the session opens those plugins.
pub fn session_url(url: &str, codes: &[String]) -> String {
    if codes.is_empty() {
        return url.to_owned();
    }
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}plugins={}", codes.join(","))
}

/// The text of a tool result: its text blocks, `is_error` marked.
pub fn result_text(result: &Value) -> (String, bool) {
    let mut parts = Vec::new();
    for block in result["content"].as_array().into_iter().flatten() {
        match block["type"].as_str() {
            Some("text") => parts.push(block["text"].as_str().unwrap_or_default().to_owned()),
            Some(other) => parts.push(format!("[{other} content]")),
            None => {}
        }
    }
    if parts.is_empty() {
        if let Some(structured) = result
            .get("structuredContent")
            .filter(|value| !value.is_null())
        {
            parts.push(structured.to_string());
        }
    }
    let is_error = result["isError"].as_bool().or(result["is_error"].as_bool()) == Some(true);
    (parts.join("\n"), is_error)
}

enum Request {
    List(mpsc::Sender<Result<Vec<ToolSpec>, String>>),
    Call(String, Value, mpsc::Sender<Result<Value, String>>),
}

struct Listener {
    events: mpsc::Sender<Value>,
}

impl ClientHandler for Listener {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::default()
    }

    async fn on_logging_message(
        &self,
        params: LoggingMessageNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        let _ = self.events.send(params.data);
    }
}

#[derive(Default)]
struct Shared {
    access: Option<McpAccess>,
    api: Option<NodeApi>,
    connected: bool,
    plugins: Vec<String>,
    error: Option<String>,
}

/// The tools of the POM, through the MCP session or the node's API.
pub struct Tools {
    shared: Arc<Mutex<Shared>>,
    requests: Mutex<Option<tokio::sync::mpsc::UnboundedSender<Request>>>,
    stop: Arc<AtomicBool>,
    on_event: Arc<dyn Fn(Value) + Send + Sync>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Tools {
    pub fn new(on_event: impl Fn(Value) + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            shared: Arc::new(Mutex::new(Shared::default())),
            requests: Mutex::new(None),
            stop: Arc::new(AtomicBool::new(false)),
            on_event: Arc::new(on_event),
        })
    }

    /// `host.configure`: the node's API and, when given, this plugin's MCP key.
    /// The session starts on the first key.
    pub fn configure(&self, api: Option<NodeApi>, access: Option<McpAccess>) {
        let start = {
            let mut shared = lock(&self.shared);
            shared.api = api;
            shared.access = access;
            shared.access.is_some() && lock(&self.requests).is_none()
        };
        if start {
            self.start_session();
        }
    }

    /// What the phone sheet shows of the connection.
    pub fn status(&self) -> Value {
        let shared = lock(&self.shared);
        json!({
            "mode": if shared.access.is_some() { "mcp" } else if shared.api.is_some() { "host_api" } else { "none" },
            "connected": shared.connected,
            "plugins": shared.plugins,
            "error": shared.error,
        })
    }

    fn sender(&self) -> Option<tokio::sync::mpsc::UnboundedSender<Request>> {
        lock(&self.shared).access.as_ref()?;
        lock(&self.requests).clone()
    }

    /// Every tool the assistant may call, this plugin's own left out.
    pub fn list(&self) -> Result<Vec<ToolSpec>, String> {
        if let Some(sender) = self.sender() {
            let (reply, answer) = mpsc::channel();
            sender
                .send(Request::List(reply))
                .map_err(|_| "the POM MCP session is not running".to_owned())?;
            return answer
                .recv_timeout(Duration::from_secs(30))
                .map_err(|_| "the POM MCP session did not list its tools".to_owned())?;
        }
        let api = lock(&self.shared)
            .api
            .clone()
            .ok_or("the node has not configured the plugin yet")?;
        Ok(specs_from_groups(&api.tools()?))
    }

    /// Calls `<code>.<tool>` (or `pom.<tool>` over MCP) and answers the MCP result as JSON.
    pub fn call(&self, name: &str, arguments: Value) -> Result<Value, String> {
        if let Some(sender) = self.sender() {
            let (reply, answer) = mpsc::channel();
            sender
                .send(Request::Call(name.to_owned(), arguments, reply))
                .map_err(|_| "the POM MCP session is not running".to_owned())?;
            return answer
                .recv_timeout(CALL_TIMEOUT + Duration::from_secs(5))
                .map_err(|_| format!("{name} did not answer in time"))?;
        }
        let api = lock(&self.shared)
            .api
            .clone()
            .ok_or("the node has not configured the plugin yet")?;
        api.call_tool(name, &arguments)
    }

    fn start_session(&self) {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel::<Request>();
        *lock(&self.requests) = Some(sender);
        let (events, received) = mpsc::channel::<Value>();
        let stop = Arc::clone(&self.stop);
        let on_event = Arc::clone(&self.on_event);
        let _ = std::thread::Builder::new()
            .name("ghostly-mcp-events".into())
            .spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    match received.recv_timeout(Duration::from_millis(500)) {
                        Ok(data) => on_event(data),
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                }
            });
        let shared = Arc::clone(&self.shared);
        let stop = Arc::clone(&self.stop);
        let _ = std::thread::Builder::new()
            .name("ghostly-mcp".into())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                runtime.block_on(session_loop(shared, stop, receiver, events));
            });
    }

    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        lock(&self.requests).take();
    }
}

/// The plugins that offer tools now, from the node's API.
async fn current_plugins(api: Option<NodeApi>) -> Vec<String> {
    let Some(api) = api else {
        return Vec::new();
    };
    tokio::task::spawn_blocking(move || api.tools().map(|groups| plugin_codes(&groups)))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
}

async fn session_loop(
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
    mut requests: tokio::sync::mpsc::UnboundedReceiver<Request>,
    events: mpsc::Sender<Value>,
) {
    while !stop.load(Ordering::Acquire) {
        let (access, api) = {
            let shared = lock(&shared);
            (shared.access.clone(), shared.api.clone())
        };
        let Some(access) = access else {
            // No key (any more): answer what waits, the callers fall back.
            while let Ok(request) = requests.try_recv() {
                refuse(request, "the POM gave this plugin no MCP key");
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        };
        let plugins = current_plugins(api.clone()).await;
        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(session_url(&access.url, &plugins))
                .auth_header(access.api_key.clone()),
        );
        let listener = Listener {
            events: events.clone(),
        };
        let client = match listener.serve(transport).await {
            Ok(client) => client,
            Err(error) => {
                {
                    let mut shared = lock(&shared);
                    shared.connected = false;
                    shared.error = Some(format!("POM MCP: {error}"));
                }
                drain_for(&mut requests, RETRY, "the POM MCP session is reconnecting").await;
                continue;
            }
        };
        {
            let mut shared = lock(&shared);
            shared.connected = true;
            shared.plugins = plugins.clone();
            shared.error = None;
        }
        let mut next_check = Instant::now() + PLUGINS_EVERY;
        loop {
            if stop.load(Ordering::Acquire) || client.is_closed() {
                break;
            }
            if lock(&shared).access.as_ref() != Some(&access) {
                break;
            }
            if Instant::now() >= next_check {
                next_check = Instant::now() + PLUGINS_EVERY;
                let now = current_plugins(api.clone()).await;
                if !now.is_empty() && now != plugins {
                    break;
                }
            }
            let request =
                match tokio::time::timeout(Duration::from_millis(500), requests.recv()).await {
                    Ok(Some(request)) => request,
                    Ok(None) => return,
                    Err(_) => continue,
                };
            match request {
                Request::List(reply) => {
                    let tools =
                        tokio::time::timeout(Duration::from_secs(20), client.list_all_tools())
                            .await
                            .map_err(|_| "the POM MCP session did not list its tools".to_owned())
                            .and_then(|result| result.map_err(|error| error.to_string()))
                            .map(|tools| {
                                tools
                                    .iter()
                                    .filter_map(|tool| serde_json::to_value(tool).ok())
                                    .filter_map(|tool| ToolSpec::from_mcp(&tool))
                                    .filter(|tool| !tool.name.starts_with(&format!("{OWN_CODE}.")))
                                    .collect::<Vec<_>>()
                            });
                    let _ = reply.send(tools);
                }
                Request::Call(name, arguments, reply) => {
                    let params = serde_json::from_value::<CallToolRequestParams>(json!({
                        "name": name,
                        "arguments": if arguments.is_object() { arguments } else { json!({}) },
                    }));
                    let answer = match params {
                        Ok(params) => tokio::time::timeout(CALL_TIMEOUT, client.call_tool(params))
                            .await
                            .map_err(|_| format!("{name} did not answer in time"))
                            .and_then(|result| result.map_err(|error| error.to_string()))
                            .and_then(|result| {
                                serde_json::to_value(result).map_err(|error| error.to_string())
                            }),
                        Err(error) => Err(error.to_string()),
                    };
                    let _ = reply.send(answer);
                }
            }
        }
        let _ = client.cancel().await;
        lock(&shared).connected = false;
    }
}

fn refuse(request: Request, reason: &str) {
    match request {
        Request::List(reply) => {
            let _ = reply.send(Err(reason.to_owned()));
        }
        Request::Call(_, _, reply) => {
            let _ = reply.send(Err(reason.to_owned()));
        }
    }
}

/// Waits `pause`, refusing the requests that arrive meanwhile.
async fn drain_for(
    requests: &mut tokio::sync::mpsc::UnboundedReceiver<Request>,
    pause: Duration,
    reason: &str,
) {
    let deadline = tokio::time::Instant::now() + pause;
    loop {
        match tokio::time::timeout_at(deadline, requests.recv()).await {
            Ok(Some(request)) => refuse(request, reason),
            Ok(None) | Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_loopback_mcp_with_a_key_is_used() {
        let access = |url: &str, key: &str| {
            McpAccess::from_configure(&json!({"mcp": {"url": url, "api_key": key}}))
        };
        assert!(access("http://127.0.0.1:8080/mcp", "k").is_some());
        assert!(access("http://10.0.0.1:8080/mcp", "k").is_none());
        assert!(access("http://127.0.0.1:8080/mcp", "").is_none());
        assert!(McpAccess::from_configure(&json!({})).is_none());
        assert!(
            !format!("{:?}", access("http://127.0.0.1:1/mcp", "secret").unwrap())
                .contains("secret")
        );
    }

    #[test]
    fn the_node_tool_groups_become_specs_without_this_plugin() {
        let groups = json!({"groups": [
            {"code": "harness", "summary": "", "tools": [
                {"name": "list_agents", "description": "List", "input_schema": {"type": "object"}, "destructive": false},
                {"name": "stop_agent", "description": "Stop", "input_schema": null, "destructive": true}
            ]},
            {"code": "ghostly", "tools": [{"name": "send_to_phone"}]}
        ]});
        let specs = specs_from_groups(&groups);
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].name, "harness.list_agents");
        assert!(specs[1].destructive);
        assert_eq!(specs[1].input_schema["type"], "object");
        assert_eq!(plugin_codes(&groups), vec!["harness".to_owned()]);
    }

    #[test]
    fn the_session_url_opens_the_plugins() {
        let codes = vec!["harness".to_owned(), "logs".to_owned()];
        assert_eq!(
            session_url("http://127.0.0.1:8080/mcp", &codes),
            "http://127.0.0.1:8080/mcp?plugins=harness,logs"
        );
        assert_eq!(
            session_url("http://127.0.0.1:8080/mcp", &[]),
            "http://127.0.0.1:8080/mcp"
        );
    }

    #[test]
    fn a_result_reads_as_its_text_blocks() {
        let result = json!({"content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}], "isError": true});
        assert_eq!(result_text(&result), ("a\nb".to_owned(), true));
        let mcp_tool = json!({"name": "pom.fetch", "inputSchema": {"type": "object"}, "annotations": {"destructiveHint": true}});
        let spec = ToolSpec::from_mcp(&mcp_tool).unwrap();
        assert!(spec.destructive);
        assert_eq!(spec.name, "pom.fetch");
    }
}
