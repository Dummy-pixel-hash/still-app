//! Remote ACP transport attached to a private, detached server-side worker.
//! Losing SSH detaches the UI; the worker and its replay journal stay on the server.
use crate::{
    agent_store, agent_history,
    commands::AppState,
    core::{SessionStatus, StillError},
    ssh_worker,
};
use russh::{Channel, ChannelMsg, client};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use base64::Engine;
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tauri::{AppHandle, Emitter, State};
use tokio::sync::{Mutex, mpsc, oneshot};

const FRAME_LIMIT: usize = 16 * 1024 * 1024;
const HISTORY_LIMIT: usize = agent_history::PAGE_EVENTS;
/// Prints the remote Node version and one bounded `--version` result per provider.
/// Runs only where Node exists; a missing/failing probe simply omits version data.
const VERSION_PROBE: &str = r#"import { spawn } from "node:child_process";
import { accessSync, constants, statSync } from "node:fs";
import { delimiter, isAbsolute, join, resolve as resolvePath } from "node:path";
const entries = JSON.parse(Buffer.from(process.argv[1] || "", "base64").toString("utf8"));
console.log("STILL_NODE:" + process.versions.node);
const clean = value => [...value.replace(/\u001b\][\s\S]*?(?:\u0007|\u001b\\)/g, "").replace(/\u001b\[[0-?]*[ -\/]*[@-~]/g, "").replace(/\p{Cc}/gu, " ").replace(/\s+/g, " ").trim()].slice(0, 200).join("");
const executablePath = command => {
  const paths = isAbsolute(command) ? [command] : (process.env.PATH || "").split(delimiter).map(directory => resolvePath(join(directory, command)));
  for (const path of paths) { try { accessSync(path, constants.X_OK); if (statSync(path).isFile()) return path } catch {} }
};
const probe = entry => new Promise(resolve => {
  let settled = false, retained = 0, child, timer;
  const stdout = [], stderr = [];
  const finish = value => { if (!settled) { settled = true; clearTimeout(timer); resolve(value === "native" ? "" : value) } };
  const stop = () => {
    try { if (process.platform !== "win32" && child?.pid) process.kill(-child.pid, "SIGKILL"); else child?.kill("SIGKILL") } catch {}
  };
  try {
    const executable = executablePath(entry.executable);
    if (!executable) { finish(""); return }
    console.log("STILL_EXECUTABLE:" + entry.id + ":" + executable);
    child = spawn(executable, ["--version"], { stdio: ["ignore", "pipe", "pipe"], windowsHide: true, detached: process.platform !== "win32" });
    timer = setTimeout(() => { stop(); finish("") }, 2000);
    const retain = (destination, chunk) => {
      if (settled) return;
      const bytes = Buffer.from(chunk);
      if (retained + bytes.length > 16 * 1024) { stop(); finish(""); return }
      retained += bytes.length; destination.push(bytes);
    };
    child.stdout.on("data", chunk => retain(stdout, chunk)); child.stderr.on("data", chunk => retain(stderr, chunk));
    child.once("error", () => finish(""));
    child.once("close", code => finish(code === 0 ? clean(Buffer.concat(stdout).toString("utf8").trim() || Buffer.concat(stderr).toString("utf8")) : ""));
  } catch { finish("") }
});
const versions = await Promise.all(entries.map(probe));
entries.forEach((entry, index) => { if (versions[index]) console.log("STILL_VERSION:" + entry.id + ":" + versions[index]) });
"#;
static IDS: AtomicU64 = AtomicU64::new(1);
static THREADS: OnceLock<Mutex<HashMap<String, Arc<Mutex<Thread>>>>> = OnceLock::new();
fn registry() -> &'static Mutex<HashMap<String, Arc<Mutex<Thread>>>> {
    THREADS.get_or_init(|| Mutex::new(HashMap::new()))
}
fn next_request_id() -> u64 {
    let now = (agent_store::timestamp() as u64).saturating_mul(1000);
    loop {
        let old = IDS.load(Ordering::SeqCst);
        let next = old.saturating_add(1).max(now);
        if IDS.compare_exchange_weak(old,next,Ordering::SeqCst,Ordering::SeqCst).is_ok() { return next; }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum RecoveryReason { WorkerUnavailable }

const WORKER_UNAVAILABLE: &str = "The server-side worker is no longer available. Resume the saved provider session to continue; no prompt has been resent.";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    pub sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_sequence: Option<u64>,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_options: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commands: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_input: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_output: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locations: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_delta: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_capabilities: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_outcome: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_cursor: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_active: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub todos: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_optional_todo_sync")]
    pub todo_sync: Option<TodoSync>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_reason: Option<RecoveryReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_request: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_truncated: Option<bool>,
}
impl Event {
    fn new(kind: &str) -> Self {
        Self {
            sequence: 0,
            attempt_id: None,
            end_sequence: None,
            kind: kind.into(),
            state: None,
            text: None,
            source: None,
            tool_call_id: None,
            title: None,
            detail: None,
            status: None,
            permission: None,
            config_options: None,
            plan: None,
            commands: None,
            content: None,
            message_id: None,
            tool_kind: None,
            raw_input: None,
            raw_output: None,
            locations: None,
            input: None,
            output_delta: None,
            checkpoint: None,
            history_capabilities: None,
            request: None,
            request_outcome: None,
            remote_cursor: None,
            turn_active: None,
            todos: None,
            todo_sync: None,
            capabilities: None,
            recovery_reason: None,
            subagent_request: None,
            preview_truncated: None,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    #[serde(default)]
    pub conversation_id: String,
    #[serde(default)]
    pub host_key: String,
    pub execution_id: String,
    pub local_session_id: String,
    pub agent_id: String,
    pub agent_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_agent: Option<CustomAgent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_conversation_id: Option<String>,
    pub agent_session_id: Option<String>,
    pub cwd: String,
    pub state: String,
    pub transcript: Vec<Event>,
    pub pending_permission: Option<Value>,
    pub last_error: Option<String>,
    pub last_sequence: u64,
    pub turn_active: bool,
    pub config_options: Vec<Value>,
    pub commands: Vec<Value>,
    pub pending_input: Option<Value>,
    pub resumable: bool,
    #[serde(default)]
    pub history_capabilities: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_message_ids: Option<Vec<String>>,
    #[serde(default)]
    pub persistent: bool,
    #[serde(default)]
    pub continuity: bool,
    #[serde(default)]
    pub remote_imported: bool,
    #[serde(default)]
    pub config_generation: u64,
    #[serde(default)]
    pub pending_message_id: Option<String>,
    #[serde(default)]
    pub remote_cursor: u64,
    #[serde(default)]
    pub prompt_id: Option<Value>,
    #[serde(default)]
    pub recovery_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_reason: Option<RecoveryReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub todos: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_optional_todo_sync")]
    pub todo_sync: Option<TodoSync>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_optional_capabilities")]
    pub capabilities: Option<CapabilityReport>,
}
impl Snapshot {
    fn history_header(&self) -> Self {
        Self {
            conversation_id: self.conversation_id.clone(), host_key: self.host_key.clone(),
            execution_id: self.execution_id.clone(), local_session_id: self.local_session_id.clone(),
            agent_id: self.agent_id.clone(), agent_name: self.agent_name.clone(), custom_agent: self.custom_agent.clone(), agent_session_id: self.agent_session_id.clone(),
            parent_conversation_id: self.parent_conversation_id.clone(),
            cwd: self.cwd.clone(), state: self.state.clone(), last_error: self.last_error.clone(),
            last_sequence: self.last_sequence, turn_active: self.turn_active, resumable: self.resumable,
            transcript: Vec::new(), config_options: Vec::new(), commands: Vec::new(), pending_input: None, pending_permission: None,
            history_capabilities: self.history_capabilities.clone(),
            active_message_ids: None,
            persistent: self.persistent, continuity: self.continuity, remote_imported: self.remote_imported, config_generation: self.config_generation, pending_message_id: self.pending_message_id.clone(), remote_cursor: self.remote_cursor, prompt_id: self.prompt_id.clone(), recovery_required: self.recovery_required,
            recovery_reason: self.recovery_reason,
            todos: self.todos.clone(),
            todo_sync: self.todo_sync.clone(),
            capabilities: self.capabilities.clone(),
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TodoSync {
    pub(crate) state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

fn deserialize_optional_todo_sync<'de, D>(deserializer: D) -> Result<Option<TodoSync>, D::Error>
where D: serde::Deserializer<'de> {
    let raw = Option::<Value>::deserialize(deserializer)?;
    Ok(raw.as_ref().and_then(valid_todo_sync))
}

struct PendingPermission {
    id: Value,
    options: Vec<Value>,
}
struct Thread {
    snapshot: Snapshot,
    app: AppHandle,
    outbound: mpsc::UnboundedSender<Value>,
    cancel: mpsc::UnboundedSender<()>,
    permission: Option<PendingPermission>,
    prompt: Option<Value>,
    config_requests: HashMap<u64, PendingConfig>,
    response_delivery: Option<PendingResponse>,
    transport_active: bool,
    transport_epoch: u64,
    recovering_uncertain: bool,
    close: mpsc::UnboundedSender<oneshot::Sender<Result<(), String>>>,
    resume_session_id: Option<String>,
    pending_input_id: Option<Value>,
    early_updates: Vec<Value>,
    cleanup_error: Option<String>,
    unsaved: VecDeque<(Snapshot, Event)>,
    history_lease: Option<std::fs::File>,
    messages: Vec<Event>,
    history_request: Option<PendingHistory>,
    reconcile_request: Option<PendingReconcile>,
    load_session: bool,
    capability_notice: Option<String>,
    awaiting_catch_up: bool,
    capability_remote_cursor: u64,
    subagent_requests: HashMap<String, Instant>,
    prompt_delivery: Option<(u64, oneshot::Sender<Result<(), String>>)>,
    config_batch_active: bool,
    cancel_delivery: Option<(u64, oneshot::Sender<Result<(), String>>)>,
}
struct PendingHistory {
    request_id: u64,
    message: Event,
    previous_state: String,
    reply: oneshot::Sender<Result<(), String>>,
}
struct PendingReconcile {
    request_id: u64,
    reply: oneshot::Sender<Result<(), String>>,
}
struct PendingConfig {
    id: String,
    value: Value,
    previous_capabilities: Option<CapabilityReport>,
    previous_config: String,
    previous_capability_cursor: u64,
    reply: oneshot::Sender<Result<(), String>>,
}
struct PendingResponse {
    id: Value,
    operation_id: String,
    outcome: Value,
    reply: oneshot::Sender<Result<(), String>>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartArgs {
    native_session_id: String,
    local_session_id: String,
    agent_id: String,
    cwd: Option<String>,
    executable: Option<String>,
    /// Provider-owned session identity. Its presence explicitly selects resume.
    resume_session_id: Option<String>,
    /// Stable local identity; alone, this is valid for creating a new conversation.
    conversation_id: Option<String>,
    custom_agent: Option<CustomAgent>,
    parent_conversation_id: Option<String>,
    /// The app's verified discovery for this host, used by a root conversation's
    /// worker to decide which agents it may delegate to and how to launch them.
    #[serde(default)]
    subagent_agents: Option<Vec<SubagentAgent>>,
}
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SubagentAgent {
    agent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    executable: Option<String>,
    available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}
const SUBAGENT_PROVIDERS: [&str; 5] = ["opencode", "pi", "codex", "claude", "gemini"];
/// Keeps only built-in providers with a launchable executable; a bad entry is dropped,
/// never trusted, so the worker falls back to reporting that agent as unverified.
fn subagent_agents_payload(agents: &[SubagentAgent]) -> Value {
    let valid = agents.iter().filter(|agent| SUBAGENT_PROVIDERS.contains(&agent.agent_id.as_str()))
        .filter(|agent| agent.executable.as_deref().is_none_or(|path| !path.is_empty() && path.len() <= 4096 && !path.chars().any(char::is_control)
            && (path.starts_with('/') || path.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_.+-".contains(&byte)))))
        .take(SUBAGENT_PROVIDERS.len())
        .map(|agent| SubagentAgent { reason: agent.reason.as_ref().map(|reason| reason.chars().filter(|c| !c.is_control()).take(300).collect()), ..agent.clone() })
        .collect::<Vec<_>>();
    json!(valid)
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdArgs {
    execution_id: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachArgs {
    native_session_id: String,
    execution_id: String,
    conversation_id: String,
}
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendArgs {
    execution_id: String,
    message: String,
    message_id: Option<String>,
    source: Option<String>,
    #[serde(default)]
    config: Vec<ConfigUpdate>,
}
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConfigUpdate {
    config_id: String,
    value: Value,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevertArgs {
    execution_id: String,
    message_id: String,
    expected_sequence: u64,
    #[serde(default)]
    expected_config_generation: u64,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionArgs {
    execution_id: String,
    request_id: Value,
    option_id: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentReplyArgs {
    execution_id: String,
    request_id: String,
    result: Option<Value>,
    error: Option<String>,
}
struct Definition {
    name: &'static str,
    command: &'static str,
    args: &'static [&'static str],
    install: &'static str,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CustomAgent {
    id: String,
    host_key: String,
    name: String,
    executable: String,
    args: Vec<String>,
    transport: String,
}
fn custom_id(id: &str) -> bool {
    id.strip_prefix("custom-").is_some_and(|suffix| !suffix.is_empty() && suffix.len() <= 80
        && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'))
}
fn validate_custom(agent_id: &str, custom: Option<&CustomAgent>) -> Result<(), StillError> {
    if let Some(agent) = custom {
        if !custom_id(agent_id) || agent.id != agent_id || agent.transport != "acp-v1"
            || agent.name.trim().is_empty() || agent.name.chars().count() > 80 || agent.name.chars().any(char::is_control)
            || agent.host_key.is_empty() || agent.host_key.len() > 4096 {
            return Err(StillError::friendly("agent_custom_invalid", "Invalid custom ACP agent definition."));
        }
        if agent.executable.is_empty() || agent.executable.len() > 4096 || agent.executable.chars().any(char::is_control)
            || (!agent.executable.starts_with('/') && !agent.executable.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_.+-".contains(&byte)))
            || agent.args.len() > 64 || agent.args.iter().any(|arg| arg.len() > 4096 || arg.contains('\0'))
            || agent.args.iter().map(String::len).sum::<usize>() > 16384 {
            return Err(StillError::friendly("agent_custom_invalid", "Use a command on PATH or an absolute executable path and at most 64 arguments (16 KiB total), without null characters."));
        }
    } else if custom_id(agent_id) {
        return Err(StillError::friendly("agent_custom_missing", "Configure this custom agent in Agent settings before starting a new execution."));
    }
    Ok(())
}
fn validate_custom_host(custom: Option<&CustomAgent>, host: &str) -> Result<(), StillError> {
    if custom.is_some_and(|agent| agent.host_key != host) {
        return Err(StillError::friendly("agent_custom_server", "This custom agent belongs to another server."));
    }
    Ok(())
}
fn definition(id: &str) -> Option<Definition> {
    Some(match id {
        "opencode" => Definition {
            name: "OpenCode",
            command: "opencode",
            args: &["acp"],
            install: "OpenCode with ACP",
        },
        "pi" => Definition {
            name: "Pi",
            command: "pi",
            args: &[],
            install: "Pi CLI",
        },
        "codex" => Definition {
            name: "Codex",
            command: "codex",
            args: &[],
            install: "Codex CLI",
        },
        "claude" => Definition {
            name: "Claude Code",
            command: "claude",
            args: &[],
            install: "Claude Code CLI",
        },
        "gemini" => Definition {
            name: "Gemini CLI",
            command: "gemini",
            args: &["--acp"],
            install: "Gemini CLI ACP mode",
        },
        id if custom_id(id) => Definition { name: "Custom ACP agent", command: "", args: &[], install: "your custom ACP CLI" },
        _ => return None,
    })
}
pub(crate) fn quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}
fn executable(def: &Definition, override_path: Option<&str>) -> Result<String, StillError> {
    let path = override_path
        .filter(|p| !p.is_empty())
        .unwrap_or(def.command);
    if path != def.command
        && (!path.starts_with('/') || path.len() > 4096 || path.chars().any(char::is_control))
    {
        return Err(StillError::friendly(
            "agent_executable_invalid",
            "Use an absolute executable path, without shell arguments.",
        ));
    }
    Ok(path.to_owned())
}
pub(crate) fn login_command(script: &str) -> String {
    format!(
        "exec \"${{SHELL:-/bin/sh}}\" -lc {}",
        quote(&format!(
            "export PATH=\"$HOME/.local/bin:$HOME/.npm-global/bin:$HOME/.bun/bin:$HOME/.opencode/bin:$HOME/.claude/local:$PATH\"; if ! command -v node >/dev/null 2>&1 && [ -s \"$HOME/.nvm/nvm.sh\" ]; then . \"$HOME/.nvm/nvm.sh\" >/dev/null 2>&1; fi; {script}"
        ))
    )
}
fn directory_script(cwd: &str) -> Result<String, StillError> {
    if cwd.len() > 4096 || cwd.chars().any(char::is_control) {
        return Err(StillError::friendly(
            "agent_cwd_invalid",
            "Choose a remote directory without control characters.",
        ));
    }
    let path = if cwd == "~" || cwd.is_empty() {
        "\"$HOME\"".to_owned()
    } else if let Some(rest) = cwd.strip_prefix("~/") {
        format!("\"$HOME\"/{}", quote(rest))
    } else {
        quote(cwd)
    };
    Ok(format!(
        "cd -- {path} || exit 73; printf 'STILL_CWD:%s\\n' \"$(pwd -P)\"; "
    ))
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderRuntime {
    transport: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    executable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version_observed_at: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityFeature {
    status: String,
    reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    evidence: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityFeatures {
    shared_todos: CapabilityFeature,
    provider_plans: CapabilityFeature,
    provider_task_projection: CapabilityFeature,
    client_todo_write: CapabilityFeature,
}

/// Validated worker facts plus the native freshness decision. Never provider JSON.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityReport {
    schema_version: u64,
    execution_id: String,
    agent_session_id: String,
    cwd: String,
    config_generation: u64,
    observed_at: u64,
    provider_runtime: ProviderRuntime,
    features: CapabilityFeatures,
    pub(crate) freshness: String,
}

fn deserialize_optional_capabilities<'de, D>(deserializer: D) -> Result<Option<CapabilityReport>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<Value>::deserialize(deserializer)?;
    Ok(raw.and_then(|value| serde_json::from_value(value).ok()))
}

/// Protocol the worker actually runs. A display name never establishes this.
fn agent_transport(agent_id: &str) -> &'static str {
    match agent_id {
        "opencode" => "http-v2+sse",
        "codex" => "codex-app-server",
        "claude" => "claude-stream-json",
        "pi" => "pi-rpc",
        _ => "acp-v1",
    }
}

fn parse_versions(text: &str) -> std::collections::HashMap<String, String> {
    text.lines()
        .filter_map(|line| line.strip_prefix("STILL_VERSION:"))
        .filter_map(|rest| rest.split_once(':'))
        .filter(|(id, version)| definition(id).is_some() && !version.is_empty() && *version != "native"
            && version.chars().count() <= 200 && version.len() <= 800 && !version.chars().any(char::is_control))
        .map(|(id, version)| (id.to_owned(), version.to_owned()))
        .collect()
}

#[derive(Default)]
struct VersionProbeResult {
    versions: HashMap<String, String>,
    executables: HashMap<String, String>,
}

fn parse_version_probe(text: &str) -> VersionProbeResult {
    let executables = text.lines().filter_map(|line| line.strip_prefix("STILL_EXECUTABLE:"))
        .filter_map(|rest| rest.split_once(':'))
        .filter(|(id, path)| definition(id).is_some() && path.starts_with('/') && path.len() <= 4096 && !path.chars().any(char::is_control))
        .map(|(id, path)| (id.to_owned(), path.to_owned())).collect();
    VersionProbeResult { versions: parse_versions(text), executables }
}

async fn collect_exec(channel: &mut Channel<client::Msg>, limit: usize) -> Result<Vec<u8>, String> {
    let mut output = Vec::new();
    while let Some(msg) = channel.wait().await {
        match msg {
            ChannelMsg::Data { data } => {
                output.extend_from_slice(&data);
                if output.len() > limit {
                    return Err("Remote shell output exceeded the detection limit.".into());
                }
            }
            ChannelMsg::Eof | ChannelMsg::Close => break,
            _ => {}
        }
    }
    Ok(output)
}

/// Bounded version lookup on the already-verified SSH connection. Never starts inference.
async fn probe_versions(
    session_id: &str,
    entries: &[(String, String)],
    deadline: tokio::time::Instant,
) -> Result<VersionProbeResult, StillError> {
    if entries.is_empty() {
        return Ok(VersionProbeResult::default());
    }
    let list = Value::Array(
        entries
            .iter()
            .map(|(id, path)| json!({ "id": id, "executable": path }))
            .collect(),
    );
    let encoded = base64::engine::general_purpose::STANDARD.encode(
        serde_json::to_vec(&list)
            .map_err(|error| StillError::friendly("agent_check_failed", error.to_string()))?,
    );
    let script = format!(
        "if command -v node >/dev/null 2>&1; then node --input-type=module -e {} {} 2>/dev/null; fi; ",
        quote(VERSION_PROBE),
        quote(&encoded),
    );
    let command = login_command(&script);
    let mut channel = tokio::time::timeout_at(deadline, ssh_worker::open_agent_exec(session_id, &command))
        .await.map_err(|_| StillError::friendly("agent_check_timeout", "Reading the installed provider version timed out."))?
        .map_err(|error| StillError::friendly("agent_check_failed", error.to_string()))?;
    let output = tokio::time::timeout_at(deadline, collect_exec(&mut channel, 32 * 1024)).await;
    let _ = channel.close().await;
    let output = output.map_err(|_| {
        StillError::friendly("agent_check_timeout", "Reading the installed provider version timed out.")
    })?;
    let output = output.map_err(|error| StillError::friendly("agent_check_failed", error))?;
    Ok(parse_version_probe(&String::from_utf8_lossy(&output)))
}

/// Launch-time runtime identity. A failed probe leaves version unknown; it never blocks launch.
async fn probe_runtime(session_id: &str, agent_id: &str, executable: &str) -> Option<ProviderRuntime> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let observed = if custom_id(agent_id) { VersionProbeResult::default() } else {
        probe_versions(session_id, &[(agent_id.to_owned(), executable.to_owned())], deadline).await.unwrap_or_default()
    };
    let version = observed.versions.get(agent_id).cloned();
    let version_observed_at = version.as_ref().map(|_| agent_store::timestamp() as u64);
    Some(ProviderRuntime {
        transport: agent_transport(agent_id).into(),
        executable: Some(observed.executables.get(agent_id).cloned().unwrap_or_else(|| executable.to_owned())),
        version_source: version.as_ref().map(|_| "executable".to_owned()),
        version,
        version_observed_at,
    })
}

/// Validated worker facts plus the native freshness decision. Never provider JSON.
const CAPABILITY_LIMIT: usize = 16 * 1024;

/// Reject a value that cannot be shown and persisted verbatim.
fn bounded_text(value: Option<&Value>, label: &str, max_chars: usize, max_bytes: usize) -> Result<String, String> {
    let text = value.and_then(Value::as_str).ok_or_else(|| format!("{label} is not text."))?;
    if text.is_empty()
        || text.chars().count() > max_chars
        || text.len() > max_bytes
        || text.chars().any(char::is_control)
    {
        return Err(format!("{label} is not a bounded printable value."));
    }
    Ok(text.to_owned())
}

fn capability_count(value: Option<&Value>, label: &str) -> Result<u64, String> {
    let count = value
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("{label} is not a nonnegative integer."))?;
    if count > 9_007_199_254_740_991 {
        return Err(format!("{label} exceeds the safe integer limit."));
    }
    Ok(count)
}

fn capability_feature(value: Option<&Value>, key: &str, fixed_unsupported: bool) -> Result<CapabilityFeature, String> {
    let value = value.ok_or_else(|| format!("{key} is missing."))?;
    let status = value.get("status").and_then(Value::as_str).unwrap_or_default();
    if !matches!(status, "supported" | "unsupported" | "unverified") {
        return Err(format!("{key} has an unknown status."));
    }
    if fixed_unsupported && status != "unsupported" {
        return Err(format!("{key} cannot be claimed in this version."));
    }
    let evidence = match value.get("evidence") {
        None => None,
        Some(Value::String(value)) => Some(value.as_str()),
        Some(_) => return Err(format!("{key} has unknown evidence.")),
    };
    match evidence {
        Some("adapter" | "advertised" | "observed") => {}
        Some(_) => return Err(format!("{key} has unknown evidence.")),
        None if status != "unverified" => return Err(format!("{key} needs evidence for a {status} claim.")),
        None => {}
    }
    if fixed_unsupported && evidence != Some("adapter") {
        return Err(format!("{key} must remain an adapter-level unavailable feature."));
    }
    Ok(CapabilityFeature {
        status: status.to_owned(),
        reason: bounded_text(value.get("reason"), &format!("{key} reason"), 240, 960)?,
        evidence: evidence.map(str::to_owned),
    })
}

/// Validate once at the wire boundary; older generation ordering is checked by the caller.
pub(crate) fn validate_capabilities(
    raw: &Value,
    execution_id: &str,
    agent_id: &str,
    agent_session_id: &str,
    cwd: &str,
) -> Result<CapabilityReport, String> {
    let encoded = serde_json::to_vec(raw).map_err(|_| "Capability report is not JSON.".to_string())?;
    if encoded.len() > CAPABILITY_LIMIT {
        return Err("Capability report is too large.".into());
    }
    if definition(agent_id).is_none() {
        return Err("Capability report has no recognized provider identity.".into());
    }
    let object = raw.as_object().ok_or("Capability report is not an object.")?;
    if capability_count(object.get("schemaVersion"), "schemaVersion")? != 1 {
        return Err("Capability report uses an unsupported schema version.".into());
    }
    if bounded_text(object.get("executionId"), "executionId", 160, 4096)? != execution_id {
        return Err("Capability report belongs to another execution.".into());
    }
    if bounded_text(object.get("agentSessionId"), "agentSessionId", 4096, 4096)? != agent_session_id {
        return Err("Capability report belongs to another provider session.".into());
    }
    if bounded_text(object.get("cwd"), "cwd", 4096, 4096)? != cwd {
        return Err("Capability report belongs to another folder.".into());
    }
    let runtime = object
        .get("providerRuntime")
        .and_then(Value::as_object)
        .ok_or("Capability report is missing its runtime identity.")?;
    let transport = bounded_text(runtime.get("transport"), "transport", 32, 32)?;
    if !matches!(
        transport.as_str(),
        "http-v2+sse" | "codex-app-server" | "claude-stream-json" | "pi-rpc" | "acp-v1"
    ) {
        return Err("Capability report has an unknown transport.".into());
    }
    if transport != agent_transport(agent_id) {
        return Err("Capability report transport does not match the selected agent.".into());
    }
    let executable = runtime
        .get("executable")
        .map(|value| bounded_text(Some(value), "executable", 4096, 4096))
        .transpose()?;
    let version = runtime
        .get("version")
        .map(|value| bounded_text(Some(value), "version", 200, 800))
        .transpose()?;
    if version.as_deref() == Some("native") { return Err("The adapter label is not an installed provider version.".into()); }
    let version_source = match runtime.get("versionSource") {
        None => None,
        Some(Value::String(value)) if matches!(value.as_str(), "runtime" | "executable") => Some(value.clone()),
        Some(_) => return Err("Capability report has an unknown version source.".into()),
    };
    let version_observed_at = runtime
        .get("versionObservedAt")
        .map(|value| capability_count(Some(value), "versionObservedAt"))
        .transpose()?;
    if (version.is_some() && (version_source.is_none() || version_observed_at.is_none()))
        || (version.is_none() && (version_source.is_some() || version_observed_at.is_some()))
    {
        return Err("Capability report version evidence is incomplete.".into());
    }
    let features = object
        .get("features")
        .and_then(Value::as_object)
        .ok_or("Capability report is missing its features.")?;
    let features = CapabilityFeatures {
        shared_todos: capability_feature(features.get("sharedTodos"), "sharedTodos", false)?,
        provider_plans: capability_feature(features.get("providerPlans"), "providerPlans", false)?,
        provider_task_projection: capability_feature(features.get("providerTaskProjection"), "providerTaskProjection", true)?,
        client_todo_write: capability_feature(features.get("clientTodoWrite"), "clientTodoWrite", true)?,
    };
    Ok(CapabilityReport {
        schema_version: 1,
        execution_id: execution_id.to_owned(),
        agent_session_id: agent_session_id.to_owned(),
        cwd: cwd.to_owned(),
        config_generation: capability_count(object.get("configGeneration"), "configGeneration")?,
        observed_at: capability_count(object.get("observedAt"), "observedAt")?,
        provider_runtime: ProviderRuntime {
            transport,
            executable,
            version,
            version_source,
            version_observed_at,
        },
        features,
        // Only the native observer can decide this; an incoming value is ignored.
        freshness: "current".into(),
    })
}

fn mark_capabilities_stale(snapshot: &mut Snapshot) -> bool {
    match snapshot.capabilities.as_mut() {
        Some(report) if report.freshness != "stale" => {
            report.freshness = "stale".into();
            true
        }
        _ => false,
    }
}

fn effective_config_key(options: &[Value]) -> String {
    let mut entries = options.iter().filter_map(|option| option["id"].as_str().map(|id|
        (id.to_owned(), json!([id, option.get("type"), option.get("currentValue")])))).collect::<Vec<_>>();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    serde_json::to_string(&entries.into_iter().map(|(_, value)| value).collect::<Vec<_>>()).unwrap_or_default()
}

fn restore_rejected_capability_report(snapshot: &mut Snapshot, pending: &PendingConfig, cursor: u64) -> bool {
    let Some(previous) = pending.previous_capabilities.as_ref() else { return false };
    if previous.freshness != "current" || previous.execution_id != snapshot.execution_id
        || Some(previous.agent_session_id.as_str()) != snapshot.agent_session_id.as_deref() || previous.cwd != snapshot.cwd
        || pending.previous_config != effective_config_key(&snapshot.config_options) || cursor != pending.previous_capability_cursor
    { return false; }
    let changed = snapshot.capabilities.as_ref() != Some(previous);
    snapshot.capabilities = Some(previous.clone());
    changed
}

fn confirm_config_capability_report(snapshot: &mut Snapshot, pending: &PendingConfig, cursor: u64) -> bool {
    let same_config = pending.previous_config == effective_config_key(&snapshot.config_options);
    if same_config && restore_rejected_capability_report(snapshot, pending, cursor) { return true; }
    let Some(report) = snapshot.capabilities.as_mut() else { return false };
    if report.execution_id != snapshot.execution_id || Some(report.agent_session_id.as_str()) != snapshot.agent_session_id.as_deref()
        || report.cwd != snapshot.cwd || cursor <= pending.previous_capability_cursor
        || !same_config && pending.previous_capabilities.as_ref().is_some_and(|previous| report.config_generation <= previous.config_generation)
    { return false; }
    let changed = report.freshness != "current";
    report.freshness = "current".into();
    changed
}

fn invalidate_for_provider_session(snapshot: &mut Snapshot, next_session: Option<&str>) -> bool {
    if snapshot.agent_session_id.as_deref() == next_session { return false; }
    mark_capabilities_stale(snapshot)
}

pub(crate) fn restore_capabilities(snapshot: &mut Snapshot) {
    let Some(old) = snapshot.capabilities.as_ref() else { return };
    let Ok(raw) = serde_json::to_value(old) else {
        snapshot.capabilities = None;
        return;
    };
    let Some(session) = snapshot.agent_session_id.as_deref() else {
        snapshot.capabilities = None;
        return;
    };
    match validate_capabilities(&raw, &snapshot.execution_id, &snapshot.agent_id, session, &snapshot.cwd) {
        Ok(mut report) => {
            report.freshness = "stale".into();
            snapshot.capabilities = Some(report);
        }
        Err(_) => snapshot.capabilities = None,
    }
}

fn capability_is_older(
    current: Option<&CapabilityReport>,
    next: &CapabilityReport,
    current_cursor: u64,
    next_cursor: u64,
) -> bool {
    current.is_some_and(|current| {
        current.execution_id == next.execution_id && next.config_generation < current.config_generation
    }) || next_cursor < current_cursor
}

fn provider_resumable(agent_id: &str, reported: Option<bool>, load_session: bool, session_id: &str) -> bool {
    reported.unwrap_or(agent_transport(agent_id) == "acp-v1" && load_session && !session_id.is_empty())
}

fn capability_observation_freshness(fresh: bool, transport_active: bool, awaiting_catch_up: bool, config_pending: bool, history_pending: bool) -> &'static str {
    if fresh && transport_active && !awaiting_catch_up && !config_pending && !history_pending { "current" } else { "stale" }
}

/// Accept a worker report for this execution, session, and folder. Returns whether
/// the stored report changed; older generations are ignored without downgrading.
fn accept_capabilities(
    thread: &mut Thread,
    raw: &Value,
    cursor: Option<u64>,
    fresh: bool,
) -> Result<bool, String> {
    let session = thread
        .snapshot
        .agent_session_id
        .clone()
        .ok_or("Capability report arrived before the provider session identity.")?;
    let mut report = validate_capabilities(
        raw,
        &thread.snapshot.execution_id,
        &thread.snapshot.agent_id,
        &session,
        &thread.snapshot.cwd,
    )?;
    report.freshness = capability_observation_freshness(fresh, thread.transport_active, thread.awaiting_catch_up,
        !thread.config_requests.is_empty(), thread.history_request.is_some()).into();
    let cursor = cursor.unwrap_or(thread.snapshot.remote_cursor);
    if capability_is_older(
        thread.snapshot.capabilities.as_ref(),
        &report,
        thread.capability_remote_cursor,
        cursor,
    ) {
        return Ok(false);
    }
    let changed = thread.snapshot.capabilities.as_ref() != Some(&report);
    thread.snapshot.capabilities = Some(report);
    thread.capability_remote_cursor = cursor;
    Ok(changed)
}

async fn emit_capabilities(thread: &mut Thread) {
    let Some(report) = thread.snapshot.capabilities.clone() else { return };
    let Ok(value) = serde_json::to_value(report) else { return };
    let mut event = Event::new("capabilities");
    event.capabilities = Some(value);
    emit(thread, event).await;
}

/// One bounded notice per distinct failure condition; a later valid report clears it.
async fn note_capability_error(thread: &mut Thread, message: &str) {
    let message = message.chars().take(240).collect::<String>();
    if thread.capability_notice.as_deref() == Some(message.as_str()) {
        return;
    }
    thread.capability_notice = Some(message.clone());
    let mut event = Event::new("notice");
    event.title = Some("Capability details unavailable".into());
    event.text = Some(message);
    emit(thread, event).await;
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckArgs {
    native_session_id: String,
    agent_id: Option<String>,
    executable: Option<String>,
    custom_agent: Option<CustomAgent>,
    #[serde(default)]
    test_connection: bool,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Availability {
    agent_id: String,
    executable: Option<String>,
    available: bool,
    installed: bool,
    runtime: String,
    runtime_available: bool,
    message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider_runtime: Option<ProviderRuntime>,
    checked_at: u64,
}
#[tauri::command]
pub async fn still_agent_check(state: State<'_, AppState>, args: CheckArgs) -> Result<Vec<Availability>, StillError> {
    validate_custom(args.agent_id.as_deref().unwrap_or(""), args.custom_agent.as_ref())?;
    if let Some(custom) = args.custom_agent.as_ref() {
        let owner = state.sessions.lock().await.get(&args.native_session_id).cloned()
            .ok_or_else(|| StillError::friendly("agent_session", "Connect the selected server first."))?;
        let session = owner.lock().await;
        let config = session.ssh_config()?;
        let host = json!([config.host.to_lowercase(), config.port, config.username]).to_string();
        validate_custom_host(Some(custom), &host)?;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let ids: Vec<&str> = args
        .agent_id
        .as_deref()
        .map(|id| vec![id])
        .unwrap_or_else(|| vec!["opencode", "pi", "codex", "claude", "gemini"]);
    let mut script = String::from(
        "if command -v node >/dev/null 2>&1; then node -p '\"STILL_NODE:\"+process.versions.node' 2>/dev/null; fi; ",
    );
    for id in &ids {
        let def = definition(id).ok_or_else(|| {
            StillError::friendly("agent_unknown", "Choose a supported ACP agent.")
        })?;
        let path = if let Some(custom) = &args.custom_agent { custom.executable.clone() } else { executable(&def, args.executable.as_deref())? };
        script.push_str(&format!("p=$(command -v {} 2>/dev/null) && [ -x \"$p\" ] && printf 'STILL_AGENT:%s:%s\\n' {} \"$p\"; ", quote(&path), quote(id)));
    }
    let command = login_command(&script);
    let mut channel = tokio::time::timeout_at(deadline, ssh_worker::open_agent_exec(&args.native_session_id, &command))
        .await.map_err(|_| StillError::friendly("agent_check_timeout", "Remote detection timed out. Check the server terminal and login shell."))?
        .map_err(|e| {
            StillError::friendly(
                "agent_check_failed",
                &format!("Connect to the remote server first: {e}"),
            )
        })?;
    let output = tokio::time::timeout_at(deadline, collect_exec(&mut channel, FRAME_LIMIT)).await;
    let _ = channel.close().await;
    let output = output
        .map_err(|_| {
            StillError::friendly(
                "agent_check_timeout",
                "Remote detection timed out. Check the server terminal and login shell.",
            )
        })?
        .map_err(|e| StillError::friendly("agent_check_failed", e))?;
    let text = String::from_utf8_lossy(&output);
    let node_ready = text
        .lines()
        .find_map(|line| line.strip_prefix("STILL_NODE:"))
        .and_then(|version| version.split('.').next()?.parse::<u32>().ok())
        .is_some_and(|major| major >= 20);
    let installed: Vec<(String, String)> = ids
        .iter()
        .filter_map(|id| {
            let prefix = format!("STILL_AGENT:{id}:");
            text.lines()
                .find_map(|line| line.strip_prefix(&prefix))
                .map(|path| ((*id).to_owned(), path.to_owned()))
        })
        .collect();
    let probe_error = if args.test_connection && node_ready {
        if let Some(custom) = &args.custom_agent {
            if installed.iter().any(|(id, _)| id == &custom.id) { test_custom_connection(&args.native_session_id, custom).await.err() } else { None }
        } else { None }
    } else { None };
    // Version lookup uses the remaining discovery budget; absence never changes install state.
    let versions = if node_ready {
        probe_versions(&args.native_session_id, &installed.iter().filter(|(id, _)| !custom_id(id)).cloned().collect::<Vec<_>>(), deadline).await.unwrap_or_default().versions
    } else {
        std::collections::HashMap::new()
    };
    let observed_at = agent_store::timestamp() as u64;
    Ok(ids
        .into_iter()
        .map(|id| {
            let prefix = format!("STILL_AGENT:{id}:");
            let path = text
                .lines()
                .find_map(|line| line.strip_prefix(&prefix))
                .map(str::to_owned);
            let version = versions.get(id).cloned();
            let version_observed_at = version.as_ref().map(|_| observed_at);
            let provider_runtime = path.as_ref().map(|executable| ProviderRuntime {
                transport: agent_transport(id).into(),
                executable: Some(executable.clone()),
                version_source: version.as_ref().map(|_| "executable".to_owned()),
                version,
                version_observed_at,
            });
            Availability {
                agent_id: id.to_owned(),
                available: path.is_some() && node_ready && probe_error.is_none(),
                installed: path.is_some(),
                runtime: if agent_transport(id) == "acp-v1" { "acp" } else { "native" }.into(),
                runtime_available: node_ready,
                message: if let Some(error) = &probe_error { Some(error.clone()) } else if path.is_some() && !node_ready {
                    Some("Installed. Persistent agent sessions need Node.js 20 or newer on this server.".into())
                } else if !custom_id(id) && provider_runtime.as_ref().is_some_and(|runtime| runtime.version.is_none()) {
                    Some("Installed. The selected executable did not report a version.".into())
                } else {
                    None
                },
                provider_runtime,
                checked_at: observed_at,
                executable: path,
            }
        })
        .collect())
}
async fn test_custom_connection(session_id: &str, custom: &CustomAgent) -> Result<(), String> {
    let encoded = base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(custom).map_err(|error| error.to_string())?);
    let script = login_command(&format!("exec node --input-type=module -e {} -- --still-acp-probe {}",
        quote(include_str!("../agent-host/acp-probe.mjs")), quote(&encoded)));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
    let mut channel = tokio::time::timeout_at(deadline, ssh_worker::open_agent_exec(session_id, &script))
        .await.map_err(|_| "Server connection timed out.".to_owned())?
        .map_err(|_| "Could not reach the selected server.".to_owned())?;
    let result = tokio::time::timeout_at(deadline, collect_exec(&mut channel, 64 * 1024)).await;
    let _ = channel.close().await;
    let output = result.map_err(|_| "ACP connection test timed out.".to_owned())??;
    let result: Value = String::from_utf8_lossy(&output).lines()
        .find_map(|line| line.strip_prefix("STILL_ACP_PROBE:").and_then(|raw| serde_json::from_str(raw).ok()))
        .ok_or_else(|| "The ACP test ended without a result. Check the server connection and Node.js installation.".to_owned())?;
    if result["ready"] == true { Ok(()) } else { Err(result["error"].as_str().unwrap_or("ACP negotiation failed.").to_owned()) }
}

fn append_history(history: &mut Vec<Event>, event: Event) {
    apply_history_event(history, &event);
    let event = display_event(&event);
    let mut merged = false;
    if matches!(event.kind.as_str(), "assistantChunk" | "reasoningChunk") {
        if let Some(last) = history
            .last_mut()
            .filter(|last| last.kind == event.kind && last.message_id == event.message_id && last.attempt_id == event.attempt_id
                && last.text.as_ref().map_or(0, String::len) + event.text.as_ref().map_or(0, String::len) <= agent_history::EVENT_BYTES / 2)
        {
            last.text
                .get_or_insert_with(String::new)
                .push_str(event.text.as_deref().unwrap_or(""));
            last.end_sequence = Some(event.sequence);
            merged = true;
        }
    }
    if !merged { history.push(event); }
    let mut bytes = 0;
    let mut start = history.len();
    for event in history.iter().rev().take(HISTORY_LIMIT) {
        let size = agent_history::json_size(event);
        if bytes + size > agent_history::PAGE_BYTES { break; }
        bytes += size;
        start -= 1;
    }
    if start > 0 { history.drain(..start); }
}

fn display_event(event: &Event) -> Event {
    // Live request schemas/configuration are authoritative controls, not output.
    if !matches!(event.kind.as_str(), "userMessage" | "assistantChunk" | "assistantMessage" | "reasoningChunk" | "toolStart" | "toolUpdate" | "notice")
        || agent_history::json_size(event) <= agent_history::EVENT_BYTES { return event.clone(); }
    serde_json::from_value(agent_history::preview(serde_json::to_value(event).unwrap())).unwrap()
}
/// Apply provider-acknowledged boundaries; the journal records the boundary durably.
pub(super) fn apply_history_event(history: &mut Vec<Event>, event: &Event) {
    if event.kind == "messageCheckpoint" {
        if let Some(message) = history.iter_mut().find(|message| message.kind == "userMessage" && message.message_id.is_some() && message.message_id == event.message_id) {
            message.checkpoint = event.checkpoint.clone();
        }
    } else if event.kind == "historyReverted" {
        if let Some(index) = history.iter().position(|message| message.kind == "userMessage" && message.message_id.is_some() && message.message_id == event.message_id) {
            history.truncate(index);
        } else if let Some(sequence) = event.checkpoint.as_ref().and_then(|value| value["sequence"].as_u64()) {
            let attempt = event.checkpoint.as_ref().and_then(|value| value["attemptId"].as_str());
            if attempt == event.attempt_id.as_deref() { history.retain(|message| message.sequence < sequence); }
            else { history.clear(); }
        }
    }
}
async fn emit(thread: &mut Thread, mut e: Event) {
    thread.snapshot.last_sequence = thread.snapshot.last_sequence.saturating_add(1);
    e.sequence = thread.snapshot.last_sequence;
    e.attempt_id = Some(thread.snapshot.execution_id.clone());
    e.remote_cursor = thread.snapshot.persistent.then_some(thread.snapshot.remote_cursor);
    e.turn_active = Some(thread.snapshot.turn_active);
    e.recovery_reason = thread.snapshot.recovery_reason;
    if e.kind == "userMessage" { thread.messages.push(e.clone()); }
    else { apply_history_event(&mut thread.messages, &e); }
    append_history(&mut thread.snapshot.transcript, e.clone());
    let mut result = Ok(());
    while let Some((snapshot, event)) = thread.unsaved.front() {
        result = agent_store::event(&thread.app, snapshot, event).await;
        if result.is_err() { break; }
        thread.unsaved.pop_front();
    }
    if result.is_ok() { result = agent_store::event(&thread.app, &thread.snapshot, &e).await; }
    if result.is_err() {
        let snapshot = thread.snapshot.history_header();
        thread.unsaved.push_back((snapshot, e.clone()));
    }
    agent_store::report(&thread.app, &thread.snapshot.conversation_id, e.sequence, &result);
    let _ = thread.app.emit(
        &format!("still://agent-event/{}", thread.snapshot.execution_id),
        display_event(&e),
    );
}

pub async fn live_executions() -> Vec<String> {
    registry().lock().await.keys().cloned().collect()
}

async fn flush_history(thread: &mut Thread) -> Result<(), StillError> {
    while let Some((snapshot, event)) = thread.unsaved.front() {
        let result = agent_store::event(&thread.app, snapshot, event).await;
        agent_store::report(&thread.app, &snapshot.conversation_id, event.sequence, &result);
        result?;
        thread.unsaved.pop_front();
    }
    Ok(())
}

#[tauri::command]
pub async fn still_agent_flush() -> Result<(), StillError> {
    let threads: Vec<_> = registry().lock().await.values().cloned().collect();
    for row in threads { flush_history(&mut *row.lock().await).await?; }
    Ok(())
}

/// Resolve and verify the directory through the already verified SSH connection.
pub(crate) async fn remote_cwd(session_id: &str, directory: &str) -> Result<String, StillError> {
    let script = directory_script(directory)?;
    let mut channel = ssh_worker::open_agent_exec(session_id, &login_command(&script))
        .await
        .map_err(|_| {
            StillError::friendly(
                "agent_ssh",
                "Could not inspect the remote working directory.",
            )
        })?;
    let until = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut bytes = Vec::new();
    loop {
        let msg = tokio::time::timeout_at(until, channel.wait())
            .await
            .map_err(|_| {
                StillError::friendly("agent_cwd_timeout", "Remote directory lookup timed out.")
            })?;
        match msg {
            Some(ChannelMsg::Data { data }) if bytes.len() + data.len() < 65536 => {
                bytes.extend_from_slice(&data)
            }
            Some(ChannelMsg::Data { .. }) => {
                return Err(StillError::friendly(
                    "agent_cwd_invalid",
                    "Remote pwd output is too large.",
                ));
            }
            Some(ChannelMsg::ExtendedData { .. }) => {}
            Some(ChannelMsg::Eof | ChannelMsg::Close) | None => break,
            _ => {}
        }
    }
    let cwd = String::from_utf8_lossy(&bytes)
        .lines()
        .find_map(|line| line.strip_prefix("STILL_CWD:"))
        .unwrap_or("")
        .trim()
        .to_owned();
    if cwd.starts_with('/') {
        Ok(cwd)
    } else {
        Err(StillError::friendly(
            "agent_cwd_invalid",
            "Could not determine an absolute remote working directory.",
        ))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderArgs { native_session_id: String, cwd: String }

#[tauri::command]
pub async fn still_agent_resolve_folder(args: FolderArgs) -> Result<String, StillError> {
    if args.cwd.trim().is_empty() { return Err(StillError::friendly("agent_project_required", "Enter the remote project folder.")); }
    let cwd = remote_cwd(&args.native_session_id, &args.cwd).await?;
    shared_library_call(&args.native_session_id, json!({"method":"project.register","cwd":cwd})).await?;
    Ok(cwd)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteLibraryArgs { native_session_id: String, after: Option<String> }
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdoptRemoteArgs { native_session_id: String, conversation_id: String }

async fn shared_library_call(native_session_id: &str, request: Value) -> Result<Value, StillError> {
    let input = serde_json::to_vec(&request).map_err(|e| StillError::friendly("agent_shared_library", e.to_string()))?;
    if input.len() > 1024 * 1024 { return Err(StillError::friendly("agent_shared_library", "Shared-library request exceeded 1 MiB.")); }
    let script = login_command(&format!("exec node --input-type=module -e {} shared-call", quote(include_str!("../agent-host/shared-library.mjs"))));
    let mut channel = ssh_worker::open_agent_exec(native_session_id, &script).await.map_err(|e| StillError::friendly("agent_shared_library", e.to_string()))?;
    for chunk in input.chunks(16 * 1024) {
        channel.data_bytes(chunk.to_vec()).await.map_err(|e| StillError::friendly("agent_shared_library", e.to_string()))?;
    }
    channel.eof().await.map_err(|e| StillError::friendly("agent_shared_library", e.to_string()))?;
    let output = tokio::time::timeout(Duration::from_secs(20), collect_exec(&mut channel, 4 * 1024 * 1024)).await;
    let _ = channel.close().await;
    let output = output.map_err(|_| StillError::friendly("agent_shared_library", "Shared-library request timed out. Retry with the same operation identity."))?
        .map_err(|e| StillError::friendly("agent_shared_library", e))?;
    let output = String::from_utf8(output).map_err(|_| StillError::friendly("agent_shared_library", "Invalid shared-library response encoding."))?;
    if let Some(error) = output.lines().find_map(|line| line.strip_prefix("STILL_SHARED_ERROR:")) {
        let message: String = serde_json::from_str(error).unwrap_or_else(|_| "The shared catalog rejected this operation. The original data was preserved.".into());
        return Err(StillError::friendly("agent_shared_library", message));
    }
    let line = output.lines().find_map(|line| line.strip_prefix("STILL_SHARED:")).ok_or_else(|| StillError::friendly("agent_shared_library", "The server did not return its shared library."))?;
    serde_json::from_str(line).map_err(|e| StillError::friendly("agent_shared_library", e.to_string()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedOperationArgs { native_session_id: String, input: Value }

#[tauri::command]
pub async fn still_agent_shared_operation(app: AppHandle, state: State<'_, AppState>, args: SharedOperationArgs) -> Result<Value, StillError> {
    let owner = state.sessions.lock().await.get(&args.native_session_id).cloned().ok_or_else(|| StillError::friendly("agent_session", "Connect and verify this account before syncing changes."))?;
    let server = owner.lock().await;
    if server.status != SessionStatus::Live { return Err(StillError::friendly("agent_session", "The account is offline. Your change remains saved on this device.")); }
    let config = server.ssh_config()?;
    let host_key = json!([config.host.to_lowercase(), config.port, config.username]).to_string();
    drop(server);
    let result = shared_library_call(&args.native_session_id, json!({"method":"mutate","input":args.input})).await?;
    if let Some(current) = result.get("current") {
        let id = current["conversationId"].as_str().ok_or_else(|| StillError::friendly("agent_shared_library", "The shared response had no conversation identity."))?;
        agent_store::apply_shared_metadata(&app, id.to_owned(), host_key, current.clone()).await?;
    }
    Ok(result)
}

/// Discover another device's executions over verified SSH without attaching or
/// changing their processes. Legacy workers are visible but never taken over.
#[tauri::command]
pub async fn still_agent_remote_library(app: AppHandle, state: State<'_, AppState>, args: RemoteLibraryArgs) -> Result<Value, StillError> {
    remote_library_page(app, state, args, None).await
}

/// Explicit, user-confirmed adoption of the server's execution for one blocked
/// conversation. It re-lists the library for a fresh row, refuses while the local
/// execution is live, and bypasses only pending/recovery/unconfirmed state. The
/// unconfirmed prompt stays in the transcript and is never resent.
#[tauri::command]
pub async fn still_agent_adopt_remote_execution(app: AppHandle, state: State<'_, AppState>, args: AdoptRemoteArgs) -> Result<Value, StillError> {
    let mut after: Option<String> = None;
    for _ in 0..64 {
        let page = remote_library_page(app.clone(), state.clone(), RemoteLibraryArgs { native_session_id: args.native_session_id.clone(), after: after.clone() }, Some(args.conversation_id.clone())).await?;
        if page["rows"].as_array().is_some_and(|rows| rows.iter().any(|row| row["conversationId"] == args.conversation_id.as_str())) { return Ok(page); }
        if let Some(blocked) = page["blocked"].as_array().and_then(|items| items.iter().find(|item| item["conversationId"] == args.conversation_id.as_str())) {
            return Err(StillError::friendly("agent_shared_migration", format!("The server's version cannot be used automatically: {}. This device's copy was kept.", blocked["detail"].as_str().unwrap_or("it could not be verified"))));
        }
        after = page["next"].as_str().filter(|next| !next.is_empty()).map(str::to_owned);
        if after.is_none() { break; }
    }
    Err(StillError::friendly("agent_shared_migration", "The server no longer lists this conversation. This device's copy was kept."))
}

async fn remote_library_page(app: AppHandle, state: State<'_, AppState>, args: RemoteLibraryArgs, adopt: Option<String>) -> Result<Value, StillError> {
    let explicit = adopt.is_some();
    let owner = state.sessions.lock().await.get(&args.native_session_id).cloned().ok_or_else(|| StillError::friendly("agent_session", "Connect and verify this server first."))?;
    let server = owner.lock().await;
    if server.status != SessionStatus::Live { return Err(StillError::friendly("agent_session", "Wait for the SSH connection.")); }
    let config = server.ssh_config()?;
    let host_key = json!([config.host.to_lowercase(), config.port, config.username]).to_string();
    let local_session_id = format!("agents:{host_key}");
    drop(server);
    let mut page = shared_library_call(&args.native_session_id, json!({"method":"list","options":{"after":args.after.unwrap_or_default(),"limit":100}})).await?;
    if page["protocolVersion"] != 4 || page["serverAccountId"].as_str().and_then(|id| uuid::Uuid::parse_str(id).ok()).is_none()
        || page["rows"].as_array().is_none_or(|rows| rows.len() > 100) {
        return Err(StillError::friendly("agent_library_remote", "The remote library identity or page limits were invalid."));
    }
    agent_store::bind_shared_account(&app, host_key.clone(), page["serverAccountId"].as_str().unwrap_or_default().to_owned(), page["revision"].clone(), page["projects"].clone()).await?;
    let remote_rows = page["rows"].as_array().ok_or_else(|| StillError::friendly("agent_library_remote", "Invalid remote conversation page."))?.clone();
    let mut imported = Vec::new();
    let mut warnings: Vec<String> = page["warnings"].as_array().map(|items| items.iter().filter_map(|item| item.as_str().map(str::to_owned)).collect()).unwrap_or_default();
    let mut blocked_rows = Vec::new();
    for remote in remote_rows {
        if adopt.as_deref().is_some_and(|only| remote["conversationId"].as_str() != Some(only)) { continue; }
        let id = remote["conversationId"].as_str().ok_or_else(|| StillError::friendly("agent_library_remote", "Missing conversation ID"))?;
        if remote["conversationId"].as_str().is_none_or(|id| id.is_empty() || id.len() > 100 || id.chars().any(char::is_control))
            || remote["executionId"].as_str().is_none_or(|id| id.is_empty() || id.len() > 160 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
            || remote["cwd"].as_str().is_none_or(|cwd| !cwd.starts_with('/') || cwd.len() > 4096 || cwd.chars().any(char::is_control)) {
            return Err(StillError::friendly("agent_library_remote", "A remote conversation had an invalid identity or project folder."));
        }
        let definition = definition(remote["agentId"].as_str().unwrap_or(""));
        let Some(definition) = definition else { continue; };
        let snapshot: Snapshot = serde_json::from_value(json!({
            "conversationId":id,"hostKey":host_key,"executionId":remote["executionId"],"localSessionId":local_session_id,
            "agentId":remote["agentId"],"agentName":definition.name,"agentSessionId":remote["agentSessionId"],
            "parentConversationId":remote["parentConversationId"],"customAgent":remote["customAgent"],
            "cwd":remote["cwd"],"state":"saved","transcript":[],"pendingPermission":null,"pendingInput":null,
            "lastError":null,"lastSequence":0,"turnActive":false,"configOptions":[],"commands":[],
            "persistent":true,"continuity":remote["protocolVersion"]==4,"remoteImported":true,"configGeneration":0,"remoteCursor":0,
            "resumable":remote["resumable"],"historyCapabilities":remote["historyCapabilities"].is_object().then_some(remote["historyCapabilities"].clone()).unwrap_or_else(|| json!({"revert":false,"retry":false}))
        })).map_err(|e| StillError::friendly("agent_library_remote", e.to_string()))?;
        // Every local execution this row supersedes: the direct predecessor and
        // any server-proven ancestors. The check is non-destructive.
        let mut ancestors: Vec<String> = remote["replacesExecutionId"].as_str().into_iter().map(str::to_owned).collect();
        ancestors.extend(remote["lineage"].as_array().into_iter().flatten().take(64).filter_map(|entry| entry["executionId"].as_str().map(str::to_owned)));
        let mut retired_threads = Vec::new();
        let mut live_block: Option<&str> = None;
        for previous in &ancestors {
            let retired = registry().lock().await.get(previous).cloned();
            if let Some(retired) = retired {
                let mut old = retired.lock().await;
                if old.transport_active { live_block = Some("the previous local execution is still active"); }
                else if !explicit && (old.snapshot.pending_message_id.is_some() || old.snapshot.recovery_required) { live_block = Some("the previous local execution still needs catch-up or reconciliation"); }
                if live_block.is_some() { break; }
                flush_history(&mut old).await?;
                retired_threads.push((previous.clone(), retired.clone()));
            }
        }
        if let Some(reason) = live_block {
            if explicit { return Err(StillError::friendly("agent_shared_migration", format!("Wait for the local run to stop first: {reason}. Nothing was replaced."))); }
            warnings.push(format!("A shared conversation was not updated on this device because {reason}. It was not replaced."));
            blocked_rows.push(json!({"conversationId":id,"detail":reason}));
            continue;
        }
        match agent_store::import_remote_snapshot(&app, snapshot, remote.clone(), explicit).await? {
            agent_store::ImportOutcome::Imported(saved) => {
                for (previous, retired) in retired_threads {
                    retired.lock().await.history_lease.take();
                    registry().lock().await.remove(&previous);
                }
                if remote["shared"].is_object() {
                    agent_store::apply_shared_metadata(&app, id.to_owned(), host_key.clone(), remote["shared"].clone()).await?;
                }
                imported.push(json!({"conversationId":id,"executionId":saved.execution_id,"cwd":saved.cwd,"protocolVersion":if saved.continuity {4} else {3},"shared":remote["shared"],"activityAt":remote["activityAt"]}));
            }
            agent_store::ImportOutcome::Skipped => {}
            agent_store::ImportOutcome::Blocked(block) => {
                let detail = block.reason.label();
                warnings.push(format!("A shared conversation could not be updated on this device: {detail}. This device's copy and draft were kept."));
                blocked_rows.push(json!({"conversationId":id,"reason":block.reason.as_str(),"detail":detail,"remoteExecutionId":block.remote_execution_id,"remoteGeneration":block.remote_generation}));
            }
        }
    }
    if !warnings.is_empty() { page["warnings"] = json!(warnings); }
    if !blocked_rows.is_empty() { page["blocked"] = json!(blocked_rows); }
    page["rows"] = json!(imported);
    page["hostKey"] = json!(host_key);
    if let Some(deleted) = page["tombstones"].as_array() {
        if deleted.len() > 4096 { return Err(StillError::friendly("agent_shared_library", "Too many shared tombstones.")); }
        let ids: Vec<String> = deleted.iter().map(|value| value.as_str().map(str::to_owned).ok_or_else(|| StillError::friendly("agent_shared_library", "Invalid shared tombstone."))).collect::<Result<_, _>>()?;
        agent_store::apply_shared_tombstones(&app, host_key, page["serverAccountId"].as_str().unwrap_or_default().to_owned(), ids).await?;
    }
    Ok(page)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogArgs { native_session_id: String, agent_id: String, cwd: String, executable: Option<String> }

#[tauri::command]
pub async fn still_agent_catalog(args: CatalogArgs) -> Result<Value, StillError> {
    let def = definition(&args.agent_id).ok_or_else(|| StillError::friendly("agent_unknown", "Choose a supported agent."))?;
    if args.agent_id != "opencode" { return Ok(json!({"commands":[],"configOptions":[]})); }
    if args.cwd.trim().is_empty() { return Err(StillError::friendly("agent_project_required", "Choose the project first.")); }
    let cwd = remote_cwd(&args.native_session_id, &args.cwd).await?;
    let path = executable(&def, args.executable.as_deref())?;
    let script = login_command(&format!("cd -- {} || exit 73; exec env STILL_AGENT_CATALOG=opencode STILL_AGENT_EXECUTABLE={} node --input-type=module -e {}", quote(&cwd), quote(&path), quote(include_str!("../agent-host/bridge.mjs"))));
    let mut channel = ssh_worker::open_agent_exec(&args.native_session_id, &script).await.map_err(|e| StillError::friendly("agent_catalog", e.to_string()))?;
    let result = tokio::time::timeout(Duration::from_secs(65), async {
        let mut bytes = Vec::new(); let mut stderr = Vec::new(); let mut failed = false;
        while let Some(message) = channel.wait().await {
            match message {
                ChannelMsg::Data { data } => { if bytes.len() + data.len() > FRAME_LIMIT { return Err("Project catalog exceeded 2 MiB".to_owned()); } bytes.extend_from_slice(&data); },
                ChannelMsg::ExtendedData { data, .. } => { if stderr.len() < 16000 { stderr.extend_from_slice(&data[..data.len().min(16000 - stderr.len())]); } },
                ChannelMsg::ExitStatus { exit_status } => failed = exit_status != 0,
                ChannelMsg::Close | ChannelMsg::Eof => break,
                _ => {},
            }
        }
        if failed || bytes.is_empty() { return Err(format!("Could not load project commands: {}", String::from_utf8_lossy(&stderr).trim())); }
        let catalog: Value = serde_json::from_slice(&bytes).map_err(|_| "The provider returned an invalid command catalog".to_owned())?;
        if !catalog["commands"].is_array() || !catalog["configOptions"].is_array() { return Err("The provider omitted its command catalog".into()); }
        Ok(catalog)
    }).await;
    let _ = channel.eof().await; let _ = channel.close().await;
    result.map_err(|_| StillError::friendly("agent_catalog", "Project command discovery timed out. Retry from the command picker."))?.map_err(|e| StillError::friendly("agent_catalog", e))
}

fn persistent_command(execution: &str, conversation_id: &str, cwd: &str, agent_id: &str, executable: &str, create: bool, cursor: u64, runtime: Option<&ProviderRuntime>, todo_seed: Option<&Value>, recover_from: Option<&Value>, custom: Option<&CustomAgent>, parent_conversation_id: Option<&str>) -> Result<(String, String), StillError> {
    persistent_command_with(execution, conversation_id, cwd, agent_id, executable, create, cursor, runtime, todo_seed, recover_from, custom, parent_conversation_id, None)
}

fn persistent_command_with(execution: &str, conversation_id: &str, cwd: &str, agent_id: &str, executable: &str, create: bool, cursor: u64, runtime: Option<&ProviderRuntime>, todo_seed: Option<&Value>, recover_from: Option<&Value>, custom: Option<&CustomAgent>, parent_conversation_id: Option<&str>, subagent_agents: Option<&[SubagentAgent]>) -> Result<(String, String), StillError> {
    if execution.is_empty() || execution.len() > 160 || !execution.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_') {
        return Err(StillError::friendly("agent_identity", "Invalid persistent execution identity."));
    }
    let definition = definition(agent_id).ok_or_else(|| StillError::friendly("agent_unsupported", "Unknown agent."))?;
    let (command, env) = if !create {
        (Vec::new(), json!({}))
    } else if agent_transport(agent_id) == "acp-v1" {
        validate_custom(agent_id, custom)?;
        let args = custom.map(|agent| agent.args.clone()).unwrap_or_else(|| definition.args.iter().map(|arg| (*arg).to_owned()).collect());
        (std::iter::once(executable.to_owned()).chain(args).collect::<Vec<_>>(), json!({}))
    } else {
        (vec!["node".to_owned(), "--input-type=module".to_owned(), "-e".to_owned(), include_str!("../agent-host/bridge.mjs").to_owned()], json!({"STILL_AGENT_DRIVER":agent_id,"STILL_AGENT_EXECUTABLE":executable}))
    };
    let mut payload = json!({"executionId":execution,"conversationId":conversation_id,"agentId":agent_id,"cwd":cwd,"create":create,"after":cursor,"command":command,"env":env,"continuity":true,"customAgent":custom});
    if let Some(parent) = parent_conversation_id { payload["parentConversationId"] = json!(parent); }
    if create {
        payload["source"] = json!(include_str!("../agent-host/supervisor.mjs"));
        payload["todosSource"] = json!(include_str!("../agent-host/todos.mjs"));
        payload["todoPiSource"] = json!(include_str!("../agent-host/todo-pi.mjs"));
        payload["recoverySource"] = json!(include_str!("../agent-host/recovery.mjs"));
        payload["sharedLibrarySource"] = json!(include_str!("../agent-host/shared-library.mjs"));
        payload["subagentsSource"] = json!(include_str!("../agent-host/subagents.mjs"));
        // Only a root conversation delegates; a child never receives eligibility data.
        if let Some(agents) = subagent_agents.filter(|_| parent_conversation_id.is_none()) { payload["subagentAgents"] = subagent_agents_payload(agents); }
        payload["bridgeSource"] = json!(include_str!("../agent-host/bridge.mjs"));
        if let Some(previous) = recover_from { payload["recoverFrom"] = previous.clone(); }
        if let Some(seed) = todo_seed { payload["todoSeed"] = seed.clone(); }
        if let Some(runtime) = runtime {
            // The worker may replace the version with stronger runtime evidence;
            // transport and executable stay those of the launch we actually made.
            payload["providerRuntime"] = json!(runtime);
            payload["env"]["STILL_PROVIDER_RUNTIME"] = json!(serde_json::to_string(runtime).unwrap_or_default());
        }
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&payload).map_err(|error| StillError::friendly("agent_launch", error.to_string()))?);
    let bootstrap = include_str!("../agent-host/bootstrap.mjs");
    let command = login_command(&format!("exec node --input-type=module -e {}", quote(bootstrap)));
    Ok((command, encoded))
}

async fn bootstrap_remote(channel: &mut Channel<client::Msg>, payload: &str) -> Result<Vec<u8>, String> {
    let mut input = payload.as_bytes().to_vec();
    input.push(b'\n');
    for chunk in input.chunks(16 * 1024) {
        channel.data_bytes(chunk.to_vec()).await.map_err(|error| format!("Could not send remote agent configuration: {error}"))?;
    }

    const READY: &str = "STILL_BOOTSTRAP_READY";
    const ERROR: &str = "STILL_BOOTSTRAP_ERROR:";
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut output = Vec::new();
    let mut stderr = String::new();
    loop {
        let message = tokio::time::timeout_at(deadline, channel.wait()).await
            .map_err(|_| "Remote bootstrap timed out before the agent transport was ready".to_owned())?;
        match message {
            Some(ChannelMsg::Data { data }) => {
                output.extend_from_slice(&data);
                if output.len() > 64 * 1024 { return Err("Remote startup output exceeded 64 KiB before bootstrap".into()); }
                while let Some(end) = output.iter().position(|byte| *byte == b'\n') {
                    let line: Vec<_> = output.drain(..=end).collect();
                    let line = String::from_utf8_lossy(&line);
                    let line = line.trim_end_matches(['\r', '\n']);
                    if line == READY { return Ok(std::mem::take(&mut output)); }
                    if let Some(error) = line.strip_prefix(ERROR) { return Err(error.to_owned()); }
                }
            }
            Some(ChannelMsg::ExtendedData { data, .. }) => {
                stderr.push_str(&String::from_utf8_lossy(&data));
                if stderr.len() > 8 * 1024 {
                    let mut cut = stderr.len() - 8 * 1024;
                    while !stderr.is_char_boundary(cut) { cut += 1; }
                    stderr.drain(..cut);
                }
            }
            Some(ChannelMsg::ExitStatus { exit_status }) => return Err(format!("Remote bootstrap exited with status {exit_status}. {}", stderr.trim())),
            Some(ChannelMsg::Eof | ChannelMsg::Close) | None => return Err(format!("Remote bootstrap closed before the agent transport was ready. {}", stderr.trim())),
            _ => {}
        }
    }
}

fn validate_resume_scope(saved: &Snapshot, host: &str, agent: &str, cwd: &str, session_id: Option<&str>) -> Result<(), String> {
    if saved.host_key != host || saved.agent_id != agent || saved.cwd != cwd {
        return Err("The saved conversation belongs to another server, folder, or agent.".into());
    }
    if session_id.is_none_or(str::is_empty) || saved.agent_session_id.as_deref() != session_id || !saved.resumable {
        return Err("Resume the saved provider session explicitly; its identity or resume support was not confirmed.".into());
    }
    if saved.turn_active || saved.recovery_required || matches!(saved.state.as_str(), "submissionUnknown" | "rewinding")
        || saved.pending_input.is_some() || saved.pending_permission.is_some()
    {
        return Err("The saved execution is active or unconfirmed. Reattach and inspect it before starting a replacement.".into());
    }
    Ok(())
}

fn resume_requested(conversation_id: Option<&str>, provider_session_id: Option<&str>) -> Result<bool, String> {
    match provider_session_id {
        Some(session_id) if !session_id.is_empty() && conversation_id.is_some_and(|id| !id.is_empty()) => Ok(true),
        Some(_) => Err("Resuming requires both the saved local conversation ID and its confirmed provider session ID.".into()),
        None => Ok(false),
    }
}

fn validate_replacement_execution(existing: &Snapshot, conversation_id: &str) -> Result<(), String> {
    if existing.conversation_id == conversation_id {
        return Err("This conversation already has a managed execution. Reattach to it, or explicitly stop and close it before resuming.".into());
    }
    Ok(())
}

#[tauri::command]
pub async fn still_agent_start(
    app: AppHandle,
    state: State<'_, AppState>,
    args: StartArgs,
) -> Result<Snapshot, StillError> {
    let resume = resume_requested(args.conversation_id.as_deref(), args.resume_session_id.as_deref())
        .map_err(|error| StillError::friendly("agent_resume_identity", error))?;
    validate_custom(&args.agent_id, args.custom_agent.as_ref())?;
    let def = definition(&args.agent_id)
        .ok_or_else(|| StillError::friendly("agent_unsupported", "Unknown agent."))?;
    let owner = {
        let sessions = state.sessions.lock().await;
        sessions
            .get(&args.native_session_id)
            .cloned()
            .ok_or_else(|| {
                StillError::friendly(
                    "agent_session",
                    "Connect the selected server in Still first.",
                )
            })?
    };
    let config = {
        let session = owner.lock().await;
        if session.status != SessionStatus::Live {
            return Err(StillError::friendly(
                "agent_session",
                "Wait until the selected SSH connection is live, then start the agent.",
            ));
        }
        session.ssh_config()?.clone()
    };
    let host_key = json!([config.host.to_lowercase(), config.port, config.username]).to_string();
    validate_custom_host(args.custom_agent.as_ref(), &host_key)?;
    let mut parent_conversation_id = args.parent_conversation_id.clone();
    let cwd = remote_cwd(
        &args.native_session_id,
        args.cwd.as_deref().filter(|cwd| !cwd.trim().is_empty()).ok_or_else(|| StillError::friendly("agent_project_required", "Choose the project folder before starting a conversation."))?,
    )
    .await?;
    if let Some(parent_id) = args.parent_conversation_id.as_deref() {
        if parent_id.is_empty() || parent_id.len() > 100 || parent_id == args.conversation_id.as_deref().unwrap_or("") {
            return Err(StillError::friendly("agent_subagent_parent", "Invalid subagent parent conversation."));
        }
        let parent = agent_store::load_snapshot(&app, parent_id.to_owned()).await?;
        if parent.host_key != host_key || parent.cwd != cwd || parent.parent_conversation_id.is_some() {
            return Err(StillError::friendly("agent_subagent_parent", "Subagents must use their root parent's host and project folder, and cannot nest."));
        }
    }
    let path = if let Some(custom) = &args.custom_agent { custom.executable.clone() } else { executable(&def, args.executable.as_deref())? };
    let execution_id = format!("agent-{}-{}-{}", agent_store::timestamp(), std::process::id(), IDS.fetch_add(1, Ordering::Relaxed));
    let conversation_id = args.conversation_id.clone().unwrap_or_else(|| execution_id.clone());
    let managed = registry().lock().await.values().cloned().collect::<Vec<_>>();
    for row in managed {
        let thread = row.lock().await;
        validate_replacement_execution(&thread.snapshot, &conversation_id)
            .map_err(|error| StillError::friendly("agent_execution_exists", error))?;
    }
    let history_lease = agent_store::lease(&app, conversation_id.clone()).await?;
    let default_todos = || json!({"protocolVersion":3,"revision":0,"items":[],"toolAvailable":false,"available":true});
    let (saved_todos, recover_from) = if resume {
        let saved = agent_store::load_snapshot(&app, conversation_id.clone()).await?;
        if saved.conversation_id != conversation_id {
            return Err(StillError::friendly("agent_resume_identity", "The saved conversation identity does not match this resume request."));
        }
        if saved.custom_agent != args.custom_agent {
            return Err(StillError::friendly("agent_resume_identity", "Resume this conversation with its original custom agent command."));
        }
        if parent_conversation_id.as_ref().is_some_and(|parent| Some(parent) != saved.parent_conversation_id.as_ref()) {
            return Err(StillError::friendly("agent_resume_identity", "This saved subagent belongs to a different parent conversation."));
        }
        parent_conversation_id = saved.parent_conversation_id.clone();
        if let Some(parent_id) = parent_conversation_id.as_deref() {
            let parent = agent_store::load_snapshot(&app, parent_id.to_owned()).await?;
            if parent.host_key != host_key || parent.cwd != cwd || parent.parent_conversation_id.is_some() {
                return Err(StillError::friendly("agent_subagent_parent", "The saved subagent parent is unavailable, belongs to another project, or is itself a subagent."));
            }
        }
        validate_resume_scope(&saved, &host_key, &args.agent_id, &cwd, args.resume_session_id.as_deref())
            .map_err(|error| StillError::friendly("agent_resume_identity", error))?;
        let recover_from = saved.persistent.then(|| json!({"executionId":saved.execution_id,"agentSessionId":saved.agent_session_id}));
        (saved.todos, recover_from)
    } else { (None, None) };
    let validated_saved_todos = saved_todos.and_then(|todos| validate_todos(&todos).ok());
    let mut initial_todos = validated_saved_todos.clone().unwrap_or_else(default_todos);
    initial_todos["toolAvailable"] = json!(false);
    initial_todos["available"] = json!(true);
    let todo_seed = validated_saved_todos.as_ref().map(|todos| {
        let mut seed = json!({"revision":todos["revision"],"items":todos["items"]});
        if let Some(active_id) = todos["activeId"].as_str() { seed["activeId"] = json!(active_id); }
        seed
    });
    let runtime = probe_runtime(&args.native_session_id, &args.agent_id, &path).await;
    let (remote, bootstrap_payload) = persistent_command_with(&execution_id, &conversation_id, &cwd, &args.agent_id, &path, true, 0, runtime.as_ref(), todo_seed.as_ref(), recover_from.as_ref(), args.custom_agent.as_ref(), parent_conversation_id.as_deref(), args.subagent_agents.as_deref())?;
    let mut channel=ssh_worker::open_agent_exec(&args.native_session_id,&remote).await.map_err(|_|StillError::friendly("agent_launch",format!("Could not launch {} on the remote host. Verify that {} is already installed there.",def.name,def.install)))?;
    let bootstrap_data = match bootstrap_remote(&mut channel, &bootstrap_payload).await {
        Ok(data) => data,
        Err(error) => {
            let _ = channel.eof().await; let _ = channel.close().await;
            return Err(StillError::friendly("agent_launch", format!("Could not prepare the remote agent: {error}")));
        }
    };
    let (cancel, cancel_rx) = mpsc::unbounded_channel();
    let (outbound, outbound_rx) = mpsc::unbounded_channel();
    let (close, close_rx) = mpsc::unbounded_channel();
    let snapshot = Snapshot {
        conversation_id,
        host_key,
        execution_id: execution_id.clone(),
        local_session_id: args.local_session_id,
        agent_id: args.agent_id,
        agent_name: args.custom_agent.as_ref().map(|agent| agent.name.clone()).unwrap_or_else(|| def.name.into()),
        custom_agent: args.custom_agent,
        parent_conversation_id,
        agent_session_id: args.resume_session_id.clone(),
        cwd: cwd.clone(),
        state: "connecting".into(),
        transcript: Vec::new(),
        pending_permission: None,
        last_error: None,
        last_sequence: 0,
        turn_active: false,
        config_options: Vec::new(),
        commands: Vec::new(),
        pending_input: None,
        resumable: args.resume_session_id.is_some(),
            history_capabilities: json!({"revert":false,"retry":false}),
            todos: Some(initial_todos),
            todo_sync: Some(TodoSync { state: "stale".into(), reason: Some("Waiting for this execution to confirm the conversation Todo list.".into()) }),
        active_message_ids: None,
        persistent: true, continuity: false, remote_imported: false, config_generation: 0, pending_message_id: None, remote_cursor: 0, prompt_id: None, recovery_required: false,
        recovery_reason: None,
        capabilities: None,
    };
    if let Err(error) = agent_store::register(&app, &snapshot, resume).await {
        let _ = send(&channel,&json!({"jsonrpc":"2.0","id":"startup-cleanup","method":"_still/shutdown"})).await;
        let _ = channel.eof().await;
        let _ = channel.close().await;
        return Err(error);
    }
    let messages = if resume {
        match agent_store::history_messages(&app, snapshot.conversation_id.clone()).await {
            Ok(messages) => messages,
            Err(error) => { let _ = send(&channel,&json!({"jsonrpc":"2.0","id":"startup-cleanup","method":"_still/shutdown"})).await; let _ = channel.eof().await; let _ = channel.close().await; return Err(error); }
        }
    } else { Vec::new() };
    let row = Arc::new(Mutex::new(Thread {
        snapshot: snapshot.clone(),
        app,
        outbound,
        cancel,
        permission: None,
        prompt: None,
        config_requests: HashMap::new(),
        response_delivery: None,
        transport_active: true,
        transport_epoch: 1,
        recovering_uncertain: false,
        close,
        resume_session_id: args.resume_session_id,
        pending_input_id: None,
        early_updates: Vec::new(),
        cleanup_error: None,
        unsaved: VecDeque::new(),
        history_lease: Some(history_lease),
        messages,
        history_request: None,
        reconcile_request: None,
        load_session: false,
        capability_notice: None,
        awaiting_catch_up: false,
        capability_remote_cursor: 0,
        subagent_requests: HashMap::new(),
        prompt_delivery: None,
        config_batch_active: false,
        cancel_delivery: None,
    }));
    registry().lock().await.insert(execution_id, row.clone());
    tokio::spawn(run(channel, row, outbound_rx, cancel_rx, close_rx, cwd, bootstrap_data));
    Ok(snapshot)
}

async fn run(
    mut channel: Channel<client::Msg>,
    row: Arc<Mutex<Thread>>,
    outbound: mpsc::UnboundedReceiver<Value>,
    cancel: mpsc::UnboundedReceiver<()>,
    close: mpsc::UnboundedReceiver<oneshot::Sender<Result<(), String>>>,
    cwd: String,
    initial_data: Vec<u8>,
) {
    let epoch = row.lock().await.transport_epoch;
    run_stream(&mut channel, row.clone(), outbound, cancel, close, cwd, initial_data).await;
    // Every exit, including malformed frames and initialization timeout, closes
    // stdin explicitly so the remote host can reap its native child processes.
    let mut thread = row.lock().await;
    if thread.transport_epoch == epoch {
        thread.transport_active = false;
        thread.awaiting_catch_up = true;
        if mark_capabilities_stale(&mut thread.snapshot) { emit_capabilities(&mut thread).await; }
        if mark_todos_stale(&mut thread.snapshot) { emit_todos(&mut thread).await; }
        if let Some(pending) = thread.response_delivery.take() {
            let _ = pending.reply.send(Err("The agent connection closed before the response was sent.".into()));
        }
        if let Some((_, reply)) = thread.prompt_delivery.take() {
            let _ = reply.send(Err("Prompt delivery could not be confirmed after the connection closed.".into()));
        }
        if let Some((_, reply)) = thread.cancel_delivery.take() {
            let _ = reply.send(Err("Cancellation delivery could not be confirmed after the connection closed.".into()));
        }
    }
    drop(thread);
    let _ = channel.eof().await;
    let _ = channel.close().await;
}

async fn run_stream(
    channel: &mut Channel<client::Msg>,
    row: Arc<Mutex<Thread>>,
    mut outbound: mpsc::UnboundedReceiver<Value>,
    mut cancel: mpsc::UnboundedReceiver<()>,
    mut close: mpsc::UnboundedReceiver<oneshot::Sender<Result<(), String>>>,
    cwd: String,
    initial_data: Vec<u8>,
) {
    let mut buffer = initial_data;
    let mut discarding_frame = false;
    let mut stage = 0_u8;
    let mut session_id = None;
    let mut permission: Option<(Value, Vec<Value>)> = None;
    let mut stderr = String::new();

    // Bootstrap can deliver a complete terminal worker report with READY. Do not
    // wait for another SSH data packet (or write to an already-closed transport)
    // before consuming those buffered records.
    match receive_agent_frames(channel, &row, &cwd, &mut stage, &mut session_id, &mut permission, &mut buffer, &mut discarding_frame).await {
        Ok(true) => {}, Ok(false) => return,
        Err(error) => { fail(&row, &error).await; return; }
    }
    let initialize_failed = match send(&channel,&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{"elicitation":{"form":{}}},"clientInfo":{"name":"still","title":"Still","version":env!("CARGO_PKG_VERSION")}}})).await {
        Ok(()) => false,
        Err(error) => { stderr = format!("ACP initialize failed: {error}"); true }
    };

    let mut cancel_received = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(if initialize_failed { 5 } else { 45 });

    loop {
        tokio::select! {
          Some(reply) = close.recv() => {
            if row.lock().await.snapshot.continuity {
                let closing = async {
                    send(channel, &json!({"jsonrpc":"2.0","id":"still-close","method":"_still/shutdown"})).await?;
                    loop {
                        let mut issue = None;
                        let mut response = None;
                        // Shutdown can lose a race with another device's prompt.
                        // Keep the normal partial frame and project every shared event,
                        // including events in the same packet as the rejection.
                        while let Some(frame) = next_agent_frame(&mut buffer, &mut discarding_frame, &mut issue) {
                            if frame["id"] == "still-close" && frame.get("method").is_none() {
                                response = Some(if frame.pointer("/result/closed").and_then(Value::as_bool) == Some(true) { Ok(()) }
                                    else { Err(frame.pointer("/error/message").and_then(Value::as_str).unwrap_or("The server did not acknowledge shutdown.").to_owned()) });
                            } else if !handle_agent_frame(channel, &row, &cwd, &mut stage, &mut session_id, &mut permission, frame).await? {
                                return Err("The conversation needs recovery; shutdown was not confirmed.".to_owned());
                            }
                        }
                        if let Some(message) = issue { return Err(message.to_owned()); }
                        if let Some(response) = response { return response; }
                        match channel.wait().await {
                            Some(ChannelMsg::Data { data }) => buffer.extend_from_slice(&data),
                            Some(ChannelMsg::Eof | ChannelMsg::Close) | None => return Err("The connection closed without acknowledging shutdown.".to_owned()),
                            _ => {}
                        }
                    }
                };
                let result = tokio::time::timeout(Duration::from_secs(8), closing).await
                    .unwrap_or_else(|_| Err("Shared worker shutdown acknowledgement timed out.".to_owned()));
                if result.is_err() {
                    // A second client may have started a turn before shutdown.
                    // Do not interpret this rejection as a successful deletion.
                    let _ = reply.send(result);
                    continue;
                }
                let _ = channel.eof().await; let _ = channel.close().await;
                let _ = reply.send(Ok(()));
                return;
            }
            if row.lock().await.snapshot.persistent {
                if let Err(error) = send(&channel, &json!({"jsonrpc":"2.0","id":"still-close","method":"_still/shutdown"})).await {
                    let _ = reply.send(Err(format!("Could not stop the persistent worker: {error}"))); return;
                }
            }
            if let Err(error) = channel.eof().await {
                let _ = reply.send(Err(format!("Could not request agent shutdown: {error}")));
                return;
            }
            let ended = tokio::time::timeout(Duration::from_secs(7), async {
                while let Some(message) = channel.wait().await {
                    match message {
                        ChannelMsg::ExitStatus { exit_status } if exit_status != 0 => return Err(format!("Agent cleanup failed (exit {exit_status}). Inspect the remote process before deleting this conversation.")),
                        ChannelMsg::Close | ChannelMsg::Eof => return Ok(()),
                        _ => {}
                    }
                }
                Ok(())
            }).await;
            let _ = channel.close().await;
            let result = ended.unwrap_or_else(|_| Err("Agent shutdown timed out. Inspect the remote process before deleting this conversation.".to_owned()));
            if let Err(message) = &result {
                let mut thread = row.lock().await;
                thread.cleanup_error = Some(message.clone());
                thread.snapshot.state = "submissionUnknown".into();
                thread.snapshot.last_error = Some(message.clone());
                let mut event = Event::new("threadError"); event.text = Some(message.clone()); emit(&mut thread, event).await;
            }
            let _ = reply.send(result);
            return;
          },
          _ = tokio::time::sleep_until(deadline), if stage < 3 => {
            if initialize_failed { transport_lost(&row, stderr.trim()).await; }
            else { fail(&row, &format!("Remote ACP initialization timed out. Check installation and authentication in the server terminal. {}", stderr.trim())).await; }
            return;
          },
         _ = cancel.recv(), if !cancel_received => {
            cancel_received=true;
             if let Some((request_id,_))=permission.take(){
                if let Err(error)=send(&channel,&json!({"jsonrpc":"2.0","id":request_id,"result":{"outcome":{"outcome":"cancelled"}}})).await{fail(&row,&error).await;return;}
                let mut thread=row.lock().await;
                let request = thread.snapshot.pending_permission.take();
                thread.permission=None;
                if let Some(request) = request {
                    let mut event = Event::new("requestOutcome");
                    event.request_outcome = Some(json!({"requestId":request_id,"kind":"permission","title":request["title"].as_str().unwrap_or("Permission required"),"outcome":"cancelled"}));
                    emit(&mut thread,event).await;
                }
             }
             {
                let mut thread = row.lock().await;
                 if let Some(request_id) = thread.pending_input_id.take() {
                   let _ = send(&channel, &json!({"jsonrpc":"2.0","id":request_id,"result":{"action":"cancel"}})).await;
                   let request = thread.snapshot.pending_input.take();
                   if let Some(request) = request {
                     let mut event = Event::new("requestOutcome");
                     event.request_outcome = Some(json!({"requestId":request_id,"kind":"question","title":request["title"].as_str().unwrap_or("Agent needs your input"),"outcome":"cancelled"}));
                     emit(&mut thread,event).await;
                   }
                }
             }
            if let Some(session)=session_id.as_ref(){
                let prompt_id = row.lock().await.snapshot.prompt_id.clone();
               if let Err(error)=send(&channel,&json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session,"_meta":{"promptId":prompt_id}}})).await{fail(&row,&error).await;return;}
              let mut thread=row.lock().await;
              if thread.snapshot.turn_active {
                thread.snapshot.state="working".into();
                let mut event=Event::new("threadStopped");event.text=Some("Cancellation requested; waiting for the agent to confirm it has stopped.".into());emit(&mut thread,event).await;
              }
            }
         },
          Some(value)=outbound.recv()=>{
            let mut thread = row.lock().await;
            let pending_response = value.get("result").is_some() && thread.response_delivery.as_ref().is_some_and(|pending| value.get("id") == Some(&pending.id));
            if pending_response {
                let pending = thread.response_delivery.take().unwrap();
                let kind = pending.outcome["kind"].as_str().unwrap_or("");
                let active = if kind == "permission" { thread.permission.as_ref().map(|request| &request.id) == Some(&pending.id) } else { thread.pending_input_id.as_ref() == Some(&pending.id) };
                if !active {
                    let _ = pending.reply.send(Err("This request was cancelled before its response was sent.".into()));
                    continue;
                }
                match send(&channel,&value).await {
                    Ok(()) => {
                        if thread.snapshot.persistent { thread.response_delivery = Some(pending); continue; }
                        if kind == "permission" { thread.permission = None; thread.snapshot.pending_permission = None; permission = None; }
                        else { thread.pending_input_id = None; thread.snapshot.pending_input = None; }
                        thread.snapshot.state = "working".into();
                        let mut event = Event::new("requestOutcome"); event.request_outcome = Some(pending.outcome); emit(&mut thread,event).await;
                        let mut event = Event::new("threadState"); event.state = Some("working".into()); emit(&mut thread,event).await;
                        let _ = pending.reply.send(Ok(()));
                    }
                    Err(error) => {
                        let mut outcome = pending.outcome; outcome["outcome"] = json!("uncertain");
                        let mut event = Event::new("requestOutcome"); event.request_outcome = Some(outcome); emit(&mut thread,event).await;
                        let _ = pending.reply.send(Err(format!("Response delivery was not confirmed: {error}")));
                        drop(thread); transport_lost(&row,&format!("SSH stream closed while sending the response: {error}")).await; return;
                    }
                }
            } else {
                drop(thread);
                if value.get("method").and_then(Value::as_str)==Some("session/prompt"){cancel_received=false;}
                if let Err(error)=send(&channel,&value).await{transport_lost(&row,&format!("SSH stream closed before request send: {error}")).await;return}
            }
          },
           incoming=channel.wait()=>match incoming{
              Some(ChannelMsg::Data{data})=>{
                buffer.extend_from_slice(&data);
                match receive_agent_frames(channel, &row, &cwd, &mut stage, &mut session_id, &mut permission, &mut buffer, &mut discarding_frame).await {
                  Ok(true) => {}, Ok(false) => return,
                  Err(error) => { fail(&row, &error).await; return; }
                }
             },
             Some(ChannelMsg::ExtendedData{data,..})=>{stderr.push_str(&String::from_utf8_lossy(&data));if stderr.len()>16384{let mut cut=stderr.len()-16384;while !stderr.is_char_boundary(cut){cut+=1;}stderr.drain(..cut);}},
             Some(ChannelMsg::Eof|ChannelMsg::Close)|None=>{transport_lost(&row,stderr.trim()).await;return},_=>{}
           }
        }
    }
}
fn next_agent_frame(buffer: &mut Vec<u8>, discarding: &mut bool, issue: &mut Option<&'static str>) -> Option<Value> {
    loop {
        if *discarding {
            if let Some(end) = buffer.iter().position(|byte| *byte == b'\n') {
                buffer.drain(..=end); *discarding = false; continue;
            }
            buffer.clear(); return None;
        }
        let Some(end) = buffer.iter().position(|byte| *byte == b'\n') else {
            if buffer.len() > FRAME_LIMIT {
                buffer.clear(); *discarding = true;
                *issue = Some("A remote ACP frame exceeded 16 MiB and was discarded.");
            }
            return None;
        };
        if end + 1 > FRAME_LIMIT {
            buffer.drain(..=end);
            *issue = Some("A remote ACP frame exceeded 16 MiB and was discarded.");
            continue;
        }
        let frame: Vec<u8> = buffer.drain(..=end).collect();
        if frame.iter().all(u8::is_ascii_whitespace) { continue; }
        match serde_json::from_slice::<Value>(&frame) {
            Ok(value) => return Some(value),
            Err(_) => *issue = Some("Remote stdout contained an invalid ACP record; it was skipped."),
        }
    }
}

async fn receive_agent_frames(
    channel: &mut Channel<client::Msg>, row: &Arc<Mutex<Thread>>, cwd: &str,
    stage: &mut u8, session_id: &mut Option<String>, permission: &mut Option<(Value, Vec<Value>)>,
    buffer: &mut Vec<u8>, discarding: &mut bool,
) -> Result<bool, String> {
    let mut issue = None;
    while let Some(value) = next_agent_frame(buffer, discarding, &mut issue) {
        if !handle_agent_frame(channel, row, cwd, stage, session_id, permission, value).await? { return Ok(false); }
    }
    if let Some(message) = issue {
        if *stage < 3 { return Err(message.into()); }
        protocol_warning(row, message).await;
    }
    Ok(true)
}

async fn handle_agent_frame(
    channel: &mut Channel<client::Msg>, row: &Arc<Mutex<Thread>>, cwd: &str,
    stage: &mut u8, session_id: &mut Option<String>, permission: &mut Option<(Value, Vec<Value>)>, value: Value,
) -> Result<bool, String> {
    handle(channel, row, cwd, stage, session_id, permission, value).await?;
    let mut thread = row.lock().await;
    if thread.snapshot.continuity {
        // Do not consume another shared frame after a failed cache write.
        flush_history(&mut thread).await.map_err(|error| error.message)?;
    }
    Ok(thread.snapshot.recovery_reason.is_none())
}

async fn send(channel: &Channel<client::Msg>, value: &Value) -> Result<(), String> {
    let mut frame = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    frame.push(b'\n');
    channel.data_bytes(frame).await.map_err(|e| e.to_string())
}
async fn handle(
    channel: &mut Channel<client::Msg>,
    row: &Arc<Mutex<Thread>>,
    cwd: &str,
    stage: &mut u8,
    session_id: &mut Option<String>,
    permission: &mut Option<(Value, Vec<Value>)>,
    value: Value,
) -> Result<(), String> {
    if let Some(cursor) = value.pointer("/_still/index").and_then(Value::as_u64) {
        let mut thread = row.lock().await;
        if cursor <= thread.snapshot.remote_cursor && value.pointer("/_still/pending").and_then(Value::as_bool) != Some(true) { return Ok(()); }
        thread.snapshot.remote_cursor = thread.snapshot.remote_cursor.max(cursor);
    }
    if let Some(method) = value.get("method").and_then(Value::as_str) {
        if method == "_still/continuity" {
            row.lock().await.snapshot.continuity = value.pointer("/params/version").and_then(Value::as_u64) == Some(4);
            return Ok(());
        }
        if method == "_still/upgrade_required" { return Err("This worker requires a continuity upgrade; its existing client was not displaced.".into()); }
        if method == "_still/config_generation" {
            row.lock().await.snapshot.config_generation = value.pointer("/params/configGeneration").and_then(Value::as_u64).ok_or("Missing configuration generation")?;
            return Ok(());
        }
        if method == "_still/cancel_requested" {
            let mut thread = row.lock().await;
            let mut event = Event::new("threadStopped"); event.text = Some("Cancellation requested; waiting for the provider to confirm.".into());
            emit(&mut thread, event).await; return Ok(());
        }
        if method == "_still/prompt_accepted" {
            let params = &value["params"];
            let message_id = params["messageId"].as_str().ok_or("Shared prompt omitted message identity")?;
            let text = params["text"].as_str().ok_or("Shared prompt omitted user text")?;
            if text.len() > 120_000 || message_id.len() > 300 { return Err("Shared prompt exceeded limits".into()); }
            let mut thread = row.lock().await;
            thread.snapshot.turn_active = true;
            thread.snapshot.state = "working".into();
            if thread.snapshot.pending_message_id.as_deref().is_none_or(|id| id == message_id) {
                thread.snapshot.pending_message_id = None;
                thread.snapshot.recovery_required = false;
                thread.recovering_uncertain = false;
            }
            thread.snapshot.last_error = None;
            thread.prompt = Some(params["promptId"].clone());
            thread.snapshot.prompt_id = thread.prompt.clone();
            if !thread.messages.iter().any(|event| event.message_id.as_deref() == Some(message_id)) {
                let mut event = Event::new("userMessage"); event.text = Some(text.to_owned());
                event.message_id = Some(message_id.to_owned()); event.source = Some(params["source"].as_str().unwrap_or("user").to_owned());
                emit(&mut thread, event).await;
            }
            return Ok(());
        }
        if method == "_still/turn_finished" {
            let mut thread = row.lock().await;
            let params = &value["params"];
            thread.prompt = None; thread.snapshot.prompt_id = None;
            thread.snapshot.turn_active = false;
            if thread.snapshot.pending_message_id.is_none() { thread.snapshot.recovery_required = false; thread.recovering_uncertain = false; }
            let stop = params["stopReason"].as_str();
            let failed = params["error"].as_str().or_else(|| (!matches!(stop, Some("end_turn" | "max_tokens" | "max_turn_requests" | "refusal" | "cancelled"))).then_some("The provider did not confirm a supported turn outcome."));
            thread.snapshot.state = if failed.is_some() { "error" } else if params["stopReason"] == "cancelled" { "cancelled" } else { "complete" }.into();
            thread.snapshot.last_error = failed.map(str::to_owned);
            thread.snapshot.pending_permission = None; thread.snapshot.pending_input = None;
            thread.permission = None; thread.pending_input_id = None; *permission = None;
            let mut event = Event::new(if failed.is_some() { "threadError" } else { "threadComplete" });
            event.state = Some(thread.snapshot.state.clone()); event.text = failed.map(str::to_owned);
            emit(&mut thread,event).await;
            return Ok(());
        }
        if method == "_still/subagents_request" {
            let request_id = value.pointer("/params/requestId").and_then(Value::as_str).ok_or("Subagent request omitted its identity")?.to_owned();
            let input = value.pointer("/params/input").cloned().ok_or("Subagent request omitted its action")?;
            let mut thread = row.lock().await;
            let now = Instant::now();
            thread.subagent_requests.retain(|_, at| now.duration_since(*at) < Duration::from_secs(120));
            if !thread.snapshot.persistent || thread.snapshot.state == "submissionUnknown" || thread.subagent_requests.len() >= 16 {
                return Err("This parent cannot accept another subagent request right now.".into());
            }
            thread.subagent_requests.insert(request_id.clone(), now);
            let mut event = Event::new("subagentRequest");
            event.subagent_request = Some(json!({"requestId":request_id,"input":input}));
            emit(&mut thread, event).await;
            return Ok(());
        }
        if method == "_still/subagents_reply_ack" {
            let request_id = value.pointer("/params/requestId").and_then(Value::as_str).ok_or("Subagent acknowledgement omitted its request identity")?.to_owned();
            let mut thread = row.lock().await;
            if thread.subagent_requests.remove(&request_id).is_some() {
                let mut event = Event::new("subagentReply");
                event.subagent_request = Some(json!({"requestId":request_id,"input":{}}));
                emit(&mut thread, event).await;
            }
            return Ok(());
        }
        if method == "_still/unavailable" {
            let execution = row.lock().await.snapshot.execution_id.clone();
            if value.pointer("/params/executionId").and_then(Value::as_str) != Some(execution.as_str())
                || value.pointer("/params/reason").and_then(Value::as_str) != Some("workerUnavailable") {
                return Err("Worker recovery report does not match this execution.".into());
            }
            worker_unavailable(row).await;
            return Ok(());
        }
        if method == "_still/request_outcome" {
            let outcome = value.get("params").cloned().ok_or("Missing request outcome")?;
            let mut thread = row.lock().await;
            let request_id = outcome.get("requestId").cloned().ok_or("Missing response identity")?;
            if outcome["kind"] == "permission" { thread.permission = None; thread.snapshot.pending_permission = None; *permission = None; }
            else { thread.pending_input_id = None; thread.snapshot.pending_input = None; }
            thread.snapshot.state = "working".into();
            let mut event = Event::new("requestOutcome"); event.request_outcome = Some(outcome); emit(&mut thread,event).await;
            if thread.response_delivery.as_ref().is_some_and(|pending| pending.id == request_id) {
                let pending = thread.response_delivery.take().unwrap();
                let own = !thread.snapshot.continuity || value.pointer("/params/operationId").and_then(Value::as_str) == Some(pending.operation_id.as_str());
                let _ = pending.reply.send(if own { Ok(()) } else { Err("Another device answered this request first. Your answer was not sent.".into()) });
            }
            let mut event = Event::new("threadState"); event.state = Some("working".into()); emit(&mut thread,event).await;
            return Ok(());
        }
        if method == "_still/history_reverted" {
            let params = &value["params"];
            let message_id = params["messageId"].as_str().ok_or("Missing history boundary")?;
            let next_session_id = params["sessionId"].as_str().ok_or("Missing rewind provider session")?;
            let mut thread = row.lock().await;
            if thread.messages.iter().any(|message| message.message_id.as_deref() == Some(message_id)) {
                let previous_session = thread.snapshot.agent_session_id.clone();
                let session_changed = previous_session.as_deref() != Some(next_session_id);
                thread.snapshot.agent_session_id = Some(next_session_id.to_owned());
                *session_id = thread.snapshot.agent_session_id.clone();
                if session_changed {
                    thread.snapshot.config_generation = thread.snapshot.config_generation.saturating_add(1);
                    invalidate_for_provider_session(&mut thread.snapshot, Some(next_session_id));
                    if mark_capabilities_stale(&mut thread.snapshot) { emit_capabilities(&mut thread).await; }
                }
                thread.snapshot.state = "working".into(); thread.snapshot.last_error = None;
                thread.recovering_uncertain = false;
                thread.snapshot.recovery_required = false;
                let mut event = Event::new("historyReverted"); event.message_id = Some(message_id.to_owned()); emit(&mut thread,event).await;
            }
            return Ok(());
        }
        if method == "_still/capabilities_changed" {
            let mut thread = row.lock().await;
            let Some(raw) = value.pointer("/params/capabilities") else {
                if mark_capabilities_stale(&mut thread.snapshot) { emit_capabilities(&mut thread).await; }
                note_capability_error(&mut thread, "Capability notification omitted its report.").await;
                return Ok(());
            };
            let cursor = value.pointer("/_still/index").and_then(Value::as_u64);
            let fresh = !thread.awaiting_catch_up;
            match accept_capabilities(&mut thread, raw, cursor, fresh) {
                Ok(true) => {
                    thread.capability_notice = None;
                    emit_capabilities(&mut thread).await;
                }
                Ok(false) => {}
                Err(error) => {
                    if mark_capabilities_stale(&mut thread.snapshot) { emit_capabilities(&mut thread).await; }
                    note_capability_error(&mut thread, &error).await;
                }
            }
            return Ok(());
        }
        if method == "_still/todos_changed" {
            let mut thread = row.lock().await;
            let observation = if thread.awaiting_catch_up { TodoObservation::Replay } else { TodoObservation::Live };
            if update_todos(&mut thread.snapshot, value.pointer("/params/todos"), observation) { emit_todos(&mut thread).await; }
            return Ok(());
        }
        if method == "_still/chat_title_changed" {
            let Some(title) = value.pointer("/params/title").and_then(Value::as_str) else { return Ok(()); };
            let title = title.trim();
            if title.is_empty() || title.chars().count() > 80 || title.chars().any(char::is_control) { return Ok(()); }
            let mut thread = row.lock().await;
            let mut event = Event::new("chatTitle");
            event.title = Some(title.to_owned());
            emit(&mut thread, event).await;
            return Ok(());
        }
        if method == "_still/caught_up" {
            let mut thread = row.lock().await;
            let params = &value["params"];
            thread.snapshot.config_generation = params["configGeneration"].as_u64().unwrap_or(thread.snapshot.config_generation);
            let caught_up_index = params["index"].as_u64().unwrap_or(0);
            thread.snapshot.remote_cursor = thread.snapshot.remote_cursor.max(caught_up_index);
            if update_todos(&mut thread.snapshot, params.get("todos"), TodoObservation::CatchUp) { emit_todos(&mut thread).await; }
            thread.awaiting_catch_up = false;
            if thread.snapshot.continuity && params["ended"] == true {
                drop(thread);
                worker_unavailable(row).await;
                return Ok(());
            }
            if let Some(raw) = params.get("capabilities") {
                match accept_capabilities(&mut thread, raw, Some(caught_up_index), true) {
                    Ok(true) => {
                        thread.capability_notice = None;
                        emit_capabilities(&mut thread).await;
                    }
                    Ok(false) => {}
                    Err(error) => {
                        if mark_capabilities_stale(&mut thread.snapshot) { emit_capabilities(&mut thread).await; }
                        note_capability_error(&mut thread, &error).await;
                    }
                }
            } else if mark_capabilities_stale(&mut thread.snapshot) {
                emit_capabilities(&mut thread).await;
            }
            let unconfirmed_prompt = !thread.snapshot.continuity && thread.prompt.is_some() && params["busy"] == false;
            thread.snapshot.turn_active = params["busy"].as_bool().unwrap_or(false);
            if unconfirmed_prompt || thread.recovering_uncertain {
                thread.snapshot.state = "submissionUnknown".into();
                thread.snapshot.recovery_required = true;
                thread.snapshot.last_error = Some("The last prompt was not confirmed by the remote worker. It has not been resent. Inspect the provider session before continuing.".into());
                let mut event = Event::new("threadError"); event.state = Some("submissionUnknown".into()); event.text = thread.snapshot.last_error.clone(); emit(&mut thread,event).await;
                return Ok(());
            }
            if matches!(thread.snapshot.state.as_str(), "error" | "submissionUnknown") {
                let mut event = Event::new("threadState"); event.state = Some(thread.snapshot.state.clone()); emit(&mut thread,event).await;
                return Ok(());
            }
            if thread.snapshot.pending_input.is_some() || thread.snapshot.pending_permission.is_some() { thread.snapshot.state = "inputRequired".into(); }
            else if thread.snapshot.turn_active || !matches!(thread.snapshot.state.as_str(), "complete" | "cancelled") { thread.snapshot.state = "working".into(); }
            thread.prompt = params.get("activePrompt").filter(|value| !value.is_null()).cloned();
            thread.snapshot.prompt_id = thread.prompt.clone();
            thread.snapshot.last_error = None;
            let mut event = Event::new("threadState"); event.state = Some(thread.snapshot.state.clone()); emit(&mut thread,event).await;
            return Ok(());
        }
        if method == "session/update" {
            let params = value.get("params").cloned().unwrap_or(Value::Null);
            if *stage < 3 {
                let mut thread = row.lock().await;
                if thread.early_updates.len() >= 256 {
                    return Err("Too many updates before session initialization.".into());
                }
                thread.early_updates.push(params);
            } else {
                update(row, params).await;
            }
            return Ok(());
        }
        if method == "elicitation/create" {
            let params = value.get("params").cloned().unwrap_or(Value::Null);
            let id = value
                .get("id")
                .cloned()
                .ok_or("Question omitted its request id")?;
            let mut thread = row.lock().await;
            if params.get("sessionId").and_then(Value::as_str)
                != thread.snapshot.agent_session_id.as_deref()
                || params.get("mode").and_then(Value::as_str) != Some("form")
            {
                drop(thread);
                send(
                    channel,
                    &json!({"jsonrpc":"2.0","id":id,"result":{"action":"decline"}}),
                )
                .await?;
                return Ok(());
            }
            if thread.pending_input_id.is_some() {
                return Err("A second question arrived before the first was answered.".into());
            }
            let input = json!({"requestId":id,"title":params.get("message").and_then(Value::as_str).unwrap_or("Agent needs your input"),"schema":params.get("requestedSchema"),"remoteRequestIndex":value.pointer("/_still/index")});
            thread.pending_input_id = Some(id);
            thread.snapshot.pending_input = Some(input.clone());
            thread.snapshot.state = "inputRequired".into();
            let mut event = Event::new("input");
            event.input = Some(input);
            emit(&mut thread, event).await;
            return Ok(());
        }
        if method == "session/request_permission" {
            if permission.is_some() {
                return Err("Concurrent permission requests are not supported.".into());
            }
            let id = value
                .get("id")
                .cloned()
                .ok_or("Permission request has no JSON-RPC id")?;
            let params = value.get("params").cloned().unwrap_or(Value::Null);
            if row.lock().await.snapshot.agent_session_id.as_deref()
                != params.get("sessionId").and_then(Value::as_str)
            {
                return Err("Permission request has an unexpected ACP session id.".into());
            }
            let options = params
                .get("options")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if options.is_empty() {
                return Err("Permission request has no options.".into());
            }
            let tool = params.get("toolCall").cloned().unwrap_or(Value::Null);
            let detail = json!({"requestId":id,"sessionId":params.get("sessionId").and_then(Value::as_str).unwrap_or(""),"toolCallId":tool.get("toolCallId").and_then(Value::as_str).unwrap_or(""),"title":tool.get("title").and_then(Value::as_str).or_else(||tool.get("name").and_then(Value::as_str)).unwrap_or("Permission required"),"description":tool.get("description"),"command":tool.get("rawInput").and_then(|v|v.get("command")).or_else(||tool.get("content").and_then(Value::as_array).and_then(|a|a.first()).and_then(|x|x.pointer("/content/text"))),"rawInput":tool.get("rawInput"),"content":tool.get("content"),"options":options});
            let mut detail = detail;
            detail["remoteRequestIndex"] = value.pointer("/_still/index").cloned().unwrap_or(Value::Null);
            *permission = Some((id.clone(), options.clone()));
            {
                let mut thread = row.lock().await;
                thread.permission = Some(PendingPermission {
                    id: id.clone(),
                    options: options.clone(),
                });
            }
            let mut t = row.lock().await;
            t.snapshot.state = "inputRequired".into();
            t.snapshot.pending_permission = Some(detail.clone());
            let mut e = Event::new("permission");
            e.permission = Some(detail);
            e.state = Some("inputRequired".into());
            emit(&mut t, e).await;
            return Ok(());
        }
        if let Some(id) = value.get("id") {
            send(channel, &json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Still does not implement this ACP client method."}})).await?;
        }
        return Ok(());
    }
    let id = value.get("id").cloned();
    if let Some(error) = value.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Remote ACP request failed.");
        if let Some(id) = id {
            let mut thread = row.lock().await;
            if thread.cancel_delivery.as_ref().is_some_and(|pending| id.as_u64() == Some(pending.0)) {
                let (_, reply) = thread.cancel_delivery.take().unwrap(); let _ = reply.send(Err(message.to_owned())); return Ok(());
            }
            if thread.prompt_delivery.as_ref().is_some_and(|pending| id.as_u64() == Some(pending.0)) {
                let (_, reply) = thread.prompt_delivery.take().unwrap();
                if error.pointer("/data/configurationFailure").and_then(Value::as_bool) == Some(true) {
                    thread.snapshot.recovery_required = false;
                    thread.snapshot.pending_message_id = None;
                    thread.recovering_uncertain = false;
                    thread.snapshot.last_error = Some(message.to_owned());
                    let mut event = Event::new("threadError"); event.state = Some(thread.snapshot.state.clone()); event.text = Some(message.to_owned()); emit(&mut thread, event).await;
                    let _ = reply.send(Err(format!("CONFIGURATION_REJECTED:{message}")));
                    return Ok(());
                }
                let uncertain = message.contains("delivery is uncertain");
                thread.snapshot.recovery_required = uncertain;
                thread.recovering_uncertain = uncertain;
                if !uncertain { thread.snapshot.pending_message_id = None; }
                if uncertain { thread.snapshot.state = "submissionUnknown".into(); }
                let mut event = Event::new("threadState"); event.state = Some(thread.snapshot.state.clone());
                emit(&mut thread, event).await;
                let _ = reply.send(Err(message.to_owned()));
                return Ok(());
            }
            if thread.response_delivery.as_ref().is_some_and(|pending| pending.id == id) {
                let pending = thread.response_delivery.take().unwrap(); let _ = pending.reply.send(Err(message.to_owned()));
                return Ok(());
            }
            drop(thread);
            if let Some(number) = id.as_u64() {
                let mut thread = row.lock().await;
                if thread.reconcile_request.as_ref().is_some_and(|pending| pending.request_id == number) {
                    if thread.snapshot.persistent && legacy_worker_unavailable(message) {
                        drop(thread);
                        worker_unavailable(row).await;
                        return Ok(());
                    }
                    let pending = thread.reconcile_request.take().unwrap();
                    let _ = pending.reply.send(Err(message.to_owned()));
                    return Ok(());
                }
                if thread.history_request.as_ref().is_some_and(|pending| pending.request_id == number) {
                    let pending = thread.history_request.take().unwrap();
                    thread.snapshot.state = if error.pointer("/data/historyUncertain").and_then(Value::as_bool) == Some(true) { "submissionUnknown".into() } else { pending.previous_state };
                    thread.snapshot.last_error = Some(message.to_owned());
                    let mut event = Event::new("threadError"); event.state = Some(thread.snapshot.state.clone()); event.text = Some(message.to_owned()); emit(&mut thread, event).await;
                    let _ = pending.reply.send(Err(message.to_owned()));
                    return Ok(());
                }
                if let Some(pending) = thread.config_requests.remove(&number) {
                    let cursor = thread.capability_remote_cursor;
                    if thread.transport_active && !thread.awaiting_catch_up && thread.capability_notice.is_none()
                        && restore_rejected_capability_report(&mut thread.snapshot, &pending, cursor) {
                        emit_capabilities(&mut thread).await;
                    }
                    let _ = pending.reply.send(Err(message.to_owned()));
                    return Ok(());
                }
                drop(thread);
            }
            if (*stage == 0 && id.as_u64() == Some(1)) || (*stage == 2 && id.as_u64() == Some(3)) {
                return Err(message.into());
            }
            let mut thread = row.lock().await;
            if thread.prompt.as_ref().is_some_and(|request| request == &id) {
                thread.prompt = None;
                thread.snapshot.prompt_id = None;
                thread.recovering_uncertain = false;
                thread.snapshot.recovery_required = false;
                thread.snapshot.turn_active = false;
                thread.snapshot.state = "error".into();
                thread.snapshot.last_error = Some(message.to_owned());
                thread.snapshot.pending_permission = None;
                thread.permission = None;
                *permission = None;
                let mut event = Event::new("threadError");
                event.state = Some("error".into());
                event.text = Some(message.to_owned());
                emit(&mut thread, event).await;
                return Ok(());
            }
        }
        return Err(message.into());
    }
    let Some(result) = value.get("result") else {
        return Ok(());
    };
    if result["cancellationRequested"] == true {
        let mut thread = row.lock().await;
        if thread.cancel_delivery.as_ref().is_some_and(|pending| id.as_ref().and_then(Value::as_u64) == Some(pending.0)) {
            let (_, reply) = thread.cancel_delivery.take().unwrap(); let _ = reply.send(Ok(()));
        }
        return Ok(());
    }
    if result["accepted"] == true {
        let mut thread = row.lock().await;
        if thread.prompt_delivery.as_ref().is_some_and(|pending| id.as_ref().and_then(Value::as_u64) == Some(pending.0)) {
            let (_, reply) = thread.prompt_delivery.take().unwrap(); let _ = reply.send(Ok(()));
        }
        return Ok(());
    }
    if *stage == 0 && id.as_ref().and_then(Value::as_u64) == Some(1) {
        if result.get("protocolVersion").and_then(Value::as_u64) != Some(1) {
            return Err("Remote agent must negotiate ACP v1.".into());
        }
        let name = result
            .get("agentInfo")
            .and_then(|v| v.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("Remote agent")
            .to_owned();
        {
            let mut t = row.lock().await;
            if t.snapshot.custom_agent.is_none() { t.snapshot.agent_name = name; }
            // Direct ACP providers advertise their own resume support; the wrapper's
            // hard-coded loadSession is not evidence for every native provider.
            t.load_session = result
                .pointer("/agentCapabilities/loadSession")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut e = Event::new("threadState");
            e.state = Some("connecting".into());
            emit(&mut t, e).await
        }
        // authMethods lists possible sign-in routes, not whether sign-in is needed.
        // Use credentials already configured on the remote account.
        *stage = 2;
        let resume = row.lock().await.resume_session_id.clone();
        let params = if let Some(resume) = resume {
            *session_id = Some(resume.clone());
            json!({"cwd":cwd,"mcpServers":[],"sessionId":resume})
        } else {
            json!({"cwd":cwd,"mcpServers":[]})
        };
        send(channel,&json!({"jsonrpc":"2.0","id":3,"method":if session_id.is_some(){"session/load"}else{"session/new"},"params":params})).await?;
        return Ok(());
    }
    if *stage == 2 && id.as_ref().and_then(Value::as_u64) == Some(3) {
        let sid = result
            .get("sessionId")
            .and_then(Value::as_str)
            .or(session_id.as_deref())
            .ok_or("Session response omitted sessionId")?
            .to_owned();
        *session_id = Some(sid.clone());
        *stage = 3;
        let mut configs = result
            .get("configOptions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        add_legacy_config(&mut configs, result);
        let mut t = row.lock().await;
        t.snapshot.continuity |= result.pointer("/_meta/continuity").and_then(Value::as_bool) == Some(true);
        if let Some(maximum) = result.pointer("/_meta/maxRequestId").and_then(Value::as_u64) { IDS.fetch_max(maximum,Ordering::SeqCst); }
        t.snapshot.agent_session_id = Some(sid.clone());
        let reported_resumable = result.pointer("/_meta/resumable").and_then(Value::as_bool);
        t.snapshot.resumable = provider_resumable(&t.snapshot.agent_id, reported_resumable, t.load_session, &sid);
        let capabilities = result.pointer("/_meta/historyCapabilities");
        t.snapshot.history_capabilities = json!({
            "revert": capabilities.and_then(|value| value["revert"].as_bool()).unwrap_or(false),
            "retry": capabilities.and_then(|value| value["retry"].as_bool()).unwrap_or(false),
        });
        let mut capability_event = Event::new("historyCapabilities");
        capability_event.history_capabilities = Some(t.snapshot.history_capabilities.clone());
        emit(&mut t, capability_event).await;
        if !t.awaiting_catch_up && update_todos(&mut t.snapshot, result.pointer("/_meta/todos"), TodoObservation::Live) { emit_todos(&mut t).await; }
        if !t.awaiting_catch_up {
            if let Some(raw) = result.pointer("/_meta/capabilities") {
                let cursor = t.snapshot.remote_cursor;
                match accept_capabilities(&mut t, raw, Some(cursor), true) {
                    Ok(true) => { t.capability_notice = None; emit_capabilities(&mut t).await; }
                    Ok(false) => {}
                    Err(error) => {
                        if mark_capabilities_stale(&mut t.snapshot) { emit_capabilities(&mut t).await; }
                        note_capability_error(&mut t, &error).await;
                    }
                }
            }
        }
        t.snapshot.config_options = configs.clone();
        t.snapshot.continuity |= result.pointer("/_meta/continuity").and_then(Value::as_bool) == Some(true);
        t.snapshot.config_generation = result.pointer("/_meta/configGeneration").and_then(Value::as_u64).unwrap_or(0);
        t.snapshot.turn_active = result.pointer("/_meta/busy").and_then(Value::as_bool).unwrap_or(t.snapshot.turn_active);
        let restored_prompt = result.pointer("/_meta/activePrompt").filter(|value| !value.is_null()).cloned();
        if let Some(prompt) = restored_prompt { t.prompt = Some(prompt); }
        t.snapshot.prompt_id = t.prompt.clone();
        t.snapshot.state = if t.snapshot.continuity { "connecting" } else { "working" }.into();
        if t.snapshot.continuity { t.awaiting_catch_up = true; }
        if !configs.is_empty() {
            let mut config_event = Event::new("configOptions");
            config_event.config_options = Some(configs);
            emit(&mut t, config_event).await;
        }
        let mut e = Event::new("threadState");
        e.state = Some(t.snapshot.state.clone());
        emit(&mut t, e).await;
        let early = std::mem::take(&mut t.early_updates);
        drop(t);
        for params in early {
            update(row, params).await;
        }
        return Ok(());
    }
    if let Some(request_id) = id.as_ref().and_then(Value::as_u64) {
        let mut thread = row.lock().await;
        if thread.reconcile_request.as_ref().is_some_and(|pending| pending.request_id == request_id) {
            let pending = thread.reconcile_request.take().unwrap();
            let Some(busy) = result.get("busy").and_then(Value::as_bool) else {
                let _ = pending.reply.send(Err("The remote worker did not report its execution state.".into()));
                return Ok(());
            };
            if let Some(message_id) = thread.snapshot.pending_message_id.clone() {
                if result["messageId"] != message_id || !matches!(result["status"].as_str(), Some("accepted" | "notAccepted")) {
                    let _ = pending.reply.send(Err("The prompt receipt is still uncertain. It has not been resent.".into())); return Ok(());
                }
                if result["status"] == "accepted" && !thread.messages.iter().any(|message| message.message_id.as_deref() == Some(message_id.as_str())) {
                    let _ = pending.reply.send(Err("The prompt was accepted, but its transcript has not caught up. Reconnect before continuing.".into())); return Ok(());
                }
                thread.snapshot.pending_message_id = None;
                thread.snapshot.recovery_required = false;
                thread.recovering_uncertain = false;
                thread.snapshot.state = if busy { "working" } else { "complete" }.into();
                thread.snapshot.last_error = None;
                thread.snapshot.turn_active = busy;
                let mut event = Event::new("threadState"); event.state = Some(thread.snapshot.state.clone()); emit(&mut thread, event).await;
                let _ = pending.reply.send(Ok(())); return Ok(());
            }
            if busy {
                thread.snapshot.turn_active = true;
                thread.snapshot.state = if thread.snapshot.pending_input.is_some() || thread.snapshot.pending_permission.is_some() { "inputRequired" } else { "working" }.into();
                thread.snapshot.last_error = None;
                let mut event = Event::new("threadState"); event.state = Some(thread.snapshot.state.clone()); emit(&mut thread, event).await;
            } else {
                if result.get("activePrompt").is_some_and(|value| !value.is_null()) {
                    let _ = pending.reply.send(Err("The remote worker reports no active turn but still identifies a prompt. Check status again before continuing.".into()));
                    return Ok(());
                }
                thread.snapshot.turn_active = false;
                if thread.prompt.take().is_some() {
                    thread.snapshot.prompt_id = None;
                    thread.snapshot.state = "complete".into();
                    thread.snapshot.last_error = None;
                    thread.snapshot.recovery_required = false;
                    thread.recovering_uncertain = false;
                    let mut event = Event::new("threadComplete"); event.state = Some("complete".into()); event.text = Some("Remote status confirms no active turn. The prompt was not resent.".into()); emit(&mut thread, event).await;
                } else {
                    let mut event = Event::new("threadState"); event.state = Some(thread.snapshot.state.clone()); emit(&mut thread, event).await;
                }
            }
            let _ = pending.reply.send(Ok(()));
            return Ok(());
        }
        if thread.history_request.as_ref().is_some_and(|pending| pending.request_id == request_id) {
            let pending = thread.history_request.take().unwrap();
            let sid = result["sessionId"].as_str().filter(|id| !id.is_empty());
            if result["reverted"] != true || sid.is_none() {
                thread.snapshot.state = "submissionUnknown".into();
                thread.snapshot.last_error = Some("The provider did not confirm the history change. Inspect its session before continuing.".into());
                let mut event = Event::new("threadError"); event.state = Some(thread.snapshot.state.clone()); event.text = thread.snapshot.last_error.clone(); emit(&mut thread, event).await;
                let _ = pending.reply.send(Err(thread.snapshot.last_error.clone().unwrap()));
                return Ok(());
            }
            if invalidate_for_provider_session(&mut thread.snapshot, sid) { emit_capabilities(&mut thread).await; }
            thread.snapshot.agent_session_id = sid.map(str::to_owned);
            *session_id = thread.snapshot.agent_session_id.clone();
            thread.snapshot.state = "working".into(); thread.snapshot.last_error = None;
            let mut event = Event::new("historyReverted");
            event.message_id = pending.message.message_id;
            event.text = pending.message.text;
            event.checkpoint = Some(json!({"sequence":pending.message.sequence,"attemptId":pending.message.attempt_id}));
            emit(&mut thread, event).await;
            if let Some(options) = result["configOptions"].as_array() {
                thread.snapshot.config_options = options.clone();
                let mut event = Event::new("configOptions"); event.config_options = Some(options.clone()); emit(&mut thread, event).await;
            }
            let saved = flush_history(&mut thread).await.map_err(|error| error.message);
            if let Err(message) = &saved {
                thread.snapshot.state = "submissionUnknown".into();
                thread.snapshot.last_error = Some(format!("The provider reverted this conversation, but its local checkpoint could not be saved: {message}"));
                let mut event = Event::new("threadError"); event.state = Some(thread.snapshot.state.clone()); event.text = thread.snapshot.last_error.clone(); emit(&mut thread, event).await;
            }
            let _ = pending.reply.send(saved);
            return Ok(());
        }
        if let Some(pending) = thread.config_requests.remove(&request_id) {
            if let Some(options) = result.get("configOptions").and_then(Value::as_array) {
                thread.snapshot.config_options = options.clone();
            } else if pending.id.starts_with("still:") {
                if let Some(option) = thread
                    .snapshot
                    .config_options
                    .iter_mut()
                    .find(|o| o.get("id").and_then(Value::as_str) == Some(pending.id.as_str()))
                {
                    option["currentValue"] = pending.value.clone();
                }
            } else {
                let _ = pending.reply.send(Err("Agent acknowledged the setting without configOptions. Refresh the thread before retrying.".into()));
                return Ok(());
            }
            let mut event = Event::new("configOptions");
            event.config_options = Some(thread.snapshot.config_options.clone());
            emit(&mut thread, event).await;
            let cursor = thread.capability_remote_cursor;
            if thread.transport_active && !thread.awaiting_catch_up && thread.capability_notice.is_none()
                && confirm_config_capability_report(&mut thread.snapshot, &pending, cursor) {
                emit_capabilities(&mut thread).await;
            }
            let _ = pending.reply.send(Ok(()));
            return Ok(());
        }
    }
    if *stage == 3 {
        if let Some(id) = id {
            let mut t = row.lock().await;
            if t.prompt.as_ref().is_some_and(|request| request == &id) {
                let stop_reason = value
                    .get("result")
                    .and_then(|result| result.get("stopReason"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                if !matches!(
                    stop_reason,
                    "end_turn" | "max_tokens" | "max_turn_requests" | "refusal" | "cancelled"
                ) {
                    return Err(format!(
                        "ACP prompt response had unsupported stopReason '{stop_reason}'."
                    ));
                }
                t.prompt = None;
                t.snapshot.prompt_id = None;
                t.recovering_uncertain = false;
                t.snapshot.recovery_required = false;
                t.snapshot.turn_active = false;
                if let Some(request) = t.snapshot.pending_permission.take() {
                    if let Some((request_id, _)) = permission.take() {
                        let mut event = Event::new("requestOutcome");
                        event.request_outcome = Some(json!({"requestId":request_id,"kind":"permission","title":request["title"].as_str().unwrap_or("Permission required"),"outcome":"uncertain"}));
                        emit(&mut t,event).await;
                    }
                }
                if let Some(request) = t.snapshot.pending_input.take() {
                    if let Some(request_id) = t.pending_input_id.take() {
                        let mut event = Event::new("requestOutcome");
                        event.request_outcome = Some(json!({"requestId":request_id,"kind":"question","title":request["title"].as_str().unwrap_or("Agent needs your input"),"outcome":"uncertain"}));
                        emit(&mut t,event).await;
                    }
                }
                t.permission = None;
                t.snapshot.last_error = None;
                *permission = None;
                t.snapshot.state = if stop_reason == "cancelled" {
                    "cancelled"
                } else {
                    "complete"
                }
                .into();
                let mut event = Event::new("threadComplete");
                event.state = Some(t.snapshot.state.clone());
                event.text = Some(format!("stopReason: {stop_reason}"));
                emit(&mut t, event).await;
            }
        }
    }
    Ok(())
}
fn add_legacy_config(options: &mut Vec<Value>, result: &Value) {
    for (category, key, list, current) in [
        ("mode", "modes", "availableModes", "currentModeId"),
        ("model", "models", "availableModels", "currentModelId"),
    ] {
        if options
            .iter()
            .any(|o| o.get("category").and_then(Value::as_str) == Some(category))
        {
            continue;
        }
        let Some(data) = result.get(key) else {
            continue;
        };
        let Some(values) = data.get(list).and_then(Value::as_array) else {
            continue;
        };
        let id_key = if category == "mode" { "id" } else { "modelId" };
        options.push(json!({"id":format!("still:{category}"),"name":if category=="mode" {"Mode"} else {"Model"},"category":category,"type":"select","currentValue":data.get(current),"options":values.iter().filter_map(|v| Some(json!({"value":v.get(id_key)?.as_str()?,"name":v.get("name")?.as_str()?,"description":v.get("description")}))).collect::<Vec<_>>()}));
    }
}
async fn update(row: &Arc<Mutex<Thread>>, params: Value) {
    let u = params.get("update").cloned().unwrap_or(Value::Null);
    let kind = u
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    if !matches!(
        kind,
        "agent_message_chunk"
            | "agent_thought_chunk"
            | "agent_message"
            | "tool_call"
            | "tool_call_update"
            | "plan"
            | "current_mode_update"
            | "config_option_update"
            | "available_commands_update"
            | "session_info_update"
            | "usage_update"
            | "notice"
            | "session_error"
            | "still_connection_state"
            | "still_message_checkpoint"
    ) {
        return;
    }
    let mut t = row.lock().await;
    if params.get("sessionId").and_then(Value::as_str) != t.snapshot.agent_session_id.as_deref() {
        return;
    }
    if kind == "config_option_update" {
        if let Some(options) = u.get("configOptions").and_then(Value::as_array) {
            let options = options.clone();
            let changed = effective_config_key(&options) != effective_config_key(&t.snapshot.config_options);
            t.snapshot.config_options = options.clone();
            if changed && mark_capabilities_stale(&mut t.snapshot) { emit_capabilities(&mut t).await; }
            let mut event = Event::new("configOptions");
            event.config_options = Some(options);
            emit(&mut t, event).await;
        }
        return;
    }
    if kind == "still_message_checkpoint" {
        let message_id = u["messageId"].as_str();
        if let Some(message) = t.messages.iter().find(|event| event.message_id.as_deref() == message_id && message_id.is_some()) {
            if message.attempt_id.as_deref() == Some(t.snapshot.execution_id.as_str()) && u["checkpoint"].is_object() {
                let mut event = Event::new("messageCheckpoint"); event.message_id = message_id.map(str::to_owned); event.checkpoint = Some(u["checkpoint"].clone()); emit(&mut t, event).await;
            }
        }
        return;
    }
    if kind == "still_connection_state" {
        if t.snapshot.turn_active {
            t.snapshot.state = if t.snapshot.pending_input.is_some() || t.snapshot.pending_permission.is_some() { "inputRequired" } else { "working" }.into();
            t.snapshot.last_error = None;
        }
        let mut event = Event::new("threadState"); event.state = Some(t.snapshot.state.clone()); emit(&mut t, event).await;
        return;
    }
    let mut e = Event::new("toolUpdate");
    e.message_id = u
        .pointer("/_meta/messageId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    match kind {
        "agent_thought_chunk" => {
            e.kind = "reasoningChunk".into();
            e.text = u
                .pointer("/content/text")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        "plan" => {
            e.kind = "plan".into();
            e.plan = u.get("entries").filter(|v| v.is_array()).cloned();
        }
        "available_commands_update" => {
            e.kind = "commands".into();
            t.snapshot.commands = u
                .get("availableCommands")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            e.commands = Some(json!(t.snapshot.commands));
        }
        "current_mode_update" => {
            if let Some(value) = u.get("currentModeId") {
                let previous_config = effective_config_key(&t.snapshot.config_options);
                if let Some(option) = t
                    .snapshot
                    .config_options
                    .iter_mut()
                    .find(|o| o.get("id").and_then(Value::as_str) == Some("still:mode"))
                {
                    option["currentValue"] = value.clone();
                }
                if previous_config != effective_config_key(&t.snapshot.config_options) && mark_capabilities_stale(&mut t.snapshot) { emit_capabilities(&mut t).await; }
                e.kind = "configOptions".into();
                e.config_options = Some(t.snapshot.config_options.clone());
            }
        }
        "agent_message_chunk" => {
            e.kind = "assistantChunk".into();
            e.text = u
                .get("content")
                .and_then(|c| c.get("text"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        }
        "agent_message" => {
            e.kind = "assistantMessage".into();
            e.text = u
                .get("content")
                .and_then(|c| c.get("text"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        }
        "tool_call" | "tool_call_update" => {
            e.kind = if kind == "tool_call" {
                "toolStart"
            } else {
                "toolUpdate"
            }
            .into();
            e.tool_call_id = u
                .get("toolCallId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            e.title = u
                .get("title")
                .and_then(Value::as_str)
                .or_else(|| u.get("name").and_then(Value::as_str))
                .map(str::to_owned);
            e.status = u.get("status").and_then(Value::as_str).map(str::to_owned);
            e.content = u.get("content").filter(|v| v.is_array()).cloned();
            e.tool_kind = u.get("kind").and_then(Value::as_str).map(str::to_owned);
            e.raw_input = u.get("rawInput").filter(|v| v.is_object()).cloned();
            e.raw_output = u.get("rawOutput").cloned();
            e.locations = u.get("locations").filter(|v| v.is_array()).cloned();
            e.output_delta = u
                .pointer("/_meta/outputDelta")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        "session_error" => {
            e.kind = "threadError".into();
            e.text = u.get("message").and_then(Value::as_str).map(str::to_owned);
            t.snapshot.last_error = e.text.clone();
            t.snapshot.state = failure_state(&t).into();
            e.state = Some(t.snapshot.state.clone());
            let active_reported = u.pointer("/_meta/executionActive").and_then(Value::as_bool) == Some(true);
            if active_reported { t.snapshot.turn_active = true; }
        }
        "notice" => {
            e.kind = "notice".into();
            e.title = Some("Agent notice".into());
            e.text = u.get("message").and_then(Value::as_str).map(str::to_owned);
        }
        _ => return,
    }
    emit(&mut t, e).await
}
async fn fail(row: &Arc<Mutex<Thread>>, message: &str) {
    let mut t = row.lock().await;
    t.awaiting_catch_up = true;
    if mark_capabilities_stale(&mut t.snapshot) { emit_capabilities(&mut t).await; }
    if mark_todos_stale(&mut t.snapshot) { emit_todos(&mut t).await; }
    t.snapshot.state = failure_state(&t).into();
    t.snapshot.last_error = Some(message.into());
    t.permission = None;
    t.snapshot.pending_permission = None;
    t.snapshot.pending_input = None;
    t.pending_input_id = None;
    for (_, pending) in t.config_requests.drain() {
        let _ = pending.reply.send(Err(message.into()));
    }
    if let Some(pending) = t.response_delivery.take() {
        let mut outcome = pending.outcome;
        outcome["outcome"] = json!("uncertain");
        let mut event = Event::new("requestOutcome"); event.request_outcome = Some(outcome); emit(&mut t,event).await;
        let _ = pending.reply.send(Err(message.into()));
    }
    if let Some(pending) = t.history_request.take() { let _ = pending.reply.send(Err(message.into())); }
    if let Some(pending) = t.reconcile_request.take() { let _ = pending.reply.send(Err(message.into())); }
    t.snapshot.turn_active = false;
    let mut e = Event::new("threadError");
    e.state = Some(t.snapshot.state.clone());
    e.text = Some(message.into());
    emit(&mut t, e).await
}
async fn protocol_warning(row: &Arc<Mutex<Thread>>, message: &str) {
    let mut thread = row.lock().await;
    thread.snapshot.last_error = Some(message.to_owned());
    thread.snapshot.state = failure_state(&thread).into();
    let mut event = Event::new("threadError");
    event.state = Some(thread.snapshot.state.clone());
    event.text = Some(message.to_owned());
    emit(&mut thread, event).await;
}
async fn transport_lost(row: &Arc<Mutex<Thread>>, detail: &str) {
    let mut thread = row.lock().await;
    if thread.snapshot.recovery_reason.is_some() { return; }
    if !thread.snapshot.persistent { drop(thread); fail(row,detail).await; return; }
    // Compatibility with already-deployed workers. Missing transport modules do
    // not prove that the provider has stopped, so they must not enable replacement.
    if legacy_worker_unavailable(detail) {
        drop(thread); worker_unavailable(row).await; return;
    }
    thread.recovering_uncertain = thread.recovering_uncertain || thread.snapshot.pending_message_id.is_some() || thread.prompt_delivery.is_some() || thread.history_request.is_some() || matches!(thread.snapshot.state.as_str(), "submissionUnknown" | "rewinding");
    thread.snapshot.recovery_required = thread.recovering_uncertain;
    thread.snapshot.state = "detached".into();
    thread.transport_active = false;
    thread.awaiting_catch_up = true;
    if mark_capabilities_stale(&mut thread.snapshot) { emit_capabilities(&mut thread).await; }
    if mark_todos_stale(&mut thread.snapshot) { emit_todos(&mut thread).await; }
    thread.snapshot.last_error = Some(if detail.is_empty() {
        "Connection interrupted. The agent continues on the server; reconnect to catch up.".to_owned()
    } else { format!("Could not attach to the remote agent: {detail}") });
    for (_, pending) in thread.config_requests.drain() { let _ = pending.reply.send(Err("Connection interrupted during configuration update.".into())); }
    if let Some(pending) = thread.response_delivery.take() { let _ = pending.reply.send(Err("Response delivery was not confirmed. Reattach to check its status.".into())); }
    if let Some(pending) = thread.history_request.take() { let _ = pending.reply.send(Err("History change was not confirmed. Reattach before retrying.".into())); }
    if let Some(pending) = thread.reconcile_request.take() { let _ = pending.reply.send(Err("The remote status check was interrupted. Reattach and check again.".into())); }
    let mut event = Event::new("threadState"); event.state = Some("detached".into()); event.text = thread.snapshot.last_error.clone(); emit(&mut thread,event).await;
}
fn legacy_worker_unavailable(detail: &str) -> bool {
    detail.contains("Persistent worker is not available") || detail.contains("remote agent process has ended") || detail.contains("remote agent worker has ended")
}

async fn worker_unavailable(row: &Arc<Mutex<Thread>>) {
    let mut thread = row.lock().await;
    thread.recovering_uncertain |= thread.history_request.is_some() || thread.response_delivery.is_some() || thread.snapshot.recovery_required || thread.snapshot.state == "submissionUnknown";
    thread.snapshot.recovery_required = thread.recovering_uncertain;
    thread.snapshot.recovery_reason = Some(RecoveryReason::WorkerUnavailable);
    thread.transport_active = false;
    let message = thread.snapshot.last_error.as_deref()
        .filter(|detail| thread.snapshot.state == "error" && !detail.contains(WORKER_UNAVAILABLE))
        .map(|detail| format!("{detail} {WORKER_UNAVAILABLE}"))
        .unwrap_or_else(|| WORKER_UNAVAILABLE.to_owned());
    drop(thread);
    fail(row, &message).await;
}

fn failure_state(thread: &Thread) -> &'static str {
    if thread.history_request.is_some() || thread.recovering_uncertain || thread.snapshot.recovery_required || thread.snapshot.state == "submissionUnknown" { "submissionUnknown" } else { "error" }
}

const TODO_CONFLICT_REASON: &str = "Showing saved Todos; the remote list does not match.";
const TODO_STALE_REASON: &str = "Showing saved Todos; updates may have continued on the server.";

fn valid_todo_sync(value: &Value) -> Option<TodoSync> {
    let state = value.get("state")?.as_str()?;
    if !matches!(state, "current" | "stale" | "conflict" | "unavailable") { return None; }
    let reason = value.get("reason").map(|reason| bounded_text(Some(reason), "Todo observation reason", 240, 960)).transpose().ok()?;
    Some(TodoSync { state: state.into(), reason })
}

fn set_todo_sync(snapshot: &mut Snapshot, state: &str, reason: Option<&str>) {
    snapshot.todo_sync = Some(TodoSync { state: state.into(), reason: reason.map(str::to_owned) });
}

fn mark_todos_stale(snapshot: &mut Snapshot) -> bool {
    if snapshot.todos.is_none() || snapshot.todo_sync.as_ref().is_some_and(|sync| matches!(sync.state.as_str(), "stale" | "conflict" | "unavailable")) { return false; }
    set_todo_sync(snapshot, "stale", Some(TODO_STALE_REASON));
    true
}

pub(crate) fn restore_todos(snapshot: &mut Snapshot) {
    let (todos, sync) = restore_todo_metadata(snapshot.todos.take(), snapshot.todo_sync.take());
    snapshot.todos = todos;
    snapshot.todo_sync = sync;
}

pub(crate) fn restore_todo_fields(row: &mut Value) {
    let todos = row.get("todos").filter(|value| !value.is_null()).cloned();
    let sync = row.get("todoSync").and_then(valid_todo_sync);
    let (todos, sync) = restore_todo_metadata(todos, sync);
    if let Some(object) = row.as_object_mut() {
        object.remove("todos"); object.remove("todoSync");
        if let Some(todos) = todos { object.insert("todos".into(), todos); }
        if let Some(sync) = sync { object.insert("todoSync".into(), json!(sync)); }
    }
}

fn restore_todo_metadata(todos: Option<Value>, sync: Option<TodoSync>) -> (Option<Value>, Option<TodoSync>) {
    let todos = match todos.as_ref().map(validate_todos).transpose() {
        Ok(todos) => todos,
        Err(_) => return (None, Some(TodoSync { state: "unavailable".into(), reason: Some("The saved Todo list could not be validated.".into()) })),
    };
    if sync.as_ref().is_some_and(|sync| matches!(sync.state.as_str(), "conflict" | "unavailable")) { return (todos, sync); }
    let sync = todos.as_ref().map(|todos| if todos["available"] == false {
        TodoSync { state: "unavailable".into(), reason: Some("This execution cannot provide Todo updates. Saved tasks remain readable.".into()) }
    } else {
        TodoSync { state: "stale".into(), reason: Some(TODO_STALE_REASON.into()) }
    });
    (todos, sync)
}

#[derive(Clone, Copy, PartialEq)]
enum TodoObservation { Live, Replay, CatchUp }

fn todo_task_state(todos: &Value) -> Value {
    json!({"revision":todos["revision"],"items":todos["items"],"activeId":todos.get("activeId")})
}

fn validate_todos(value: &Value) -> Result<Value, String> {
    if value.get("protocolVersion").and_then(Value::as_u64) != Some(3) { return Err("Unsupported shared todo protocol version".into()); }
    let revision = value.get("revision").and_then(Value::as_u64).filter(|revision| *revision <= 9_007_199_254_740_991).ok_or("Todo snapshot has no valid revision")?;
    let available = value.get("toolAvailable").and_then(Value::as_bool).ok_or("Todo snapshot has no tool status")?;
    let service_available = value.get("available").and_then(Value::as_bool).ok_or("Todo snapshot has no service status")?;
    let items = value.get("items").and_then(Value::as_array).ok_or("Todo snapshot has no item list")?;
    if items.len() > 100 { return Err("Todo list exceeds 100 items".into()); }
    let mut ids = std::collections::HashSet::new();
    let mut sanitized = Vec::with_capacity(items.len());
    for item in items {
        let id = item.get("id").and_then(Value::as_str).ok_or("Todo item has no ID")?;
        let title = item.get("title").and_then(Value::as_str).ok_or("Todo item has no title")?;
        if id.is_empty() || id.len() > 100 || !id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-') || !ids.insert(id) {
            return Err("Todo item has an invalid or duplicate ID".into());
        }
        if title.trim().is_empty() || title.chars().count() > 500 || title.len() > 2000 || title.chars().any(char::is_control) { return Err("Todo item has an invalid title".into()); }
        if !["pending", "completed"].contains(&item.get("status").and_then(Value::as_str).unwrap_or("")) { return Err("Todo item has an invalid status".into()); }
        if !["user", "agent"].contains(&item.get("createdBy").and_then(Value::as_str).unwrap_or("")) || !["user", "agent"].contains(&item.get("updatedBy").and_then(Value::as_str).unwrap_or("")) { return Err("Todo item has an invalid author".into()); }
        if item.get("detail").is_some_and(|detail| detail.as_str().is_none_or(|detail| detail.chars().count()>500 || detail.len()>2000 || detail.chars().any(char::is_control))) { return Err("Todo item has invalid progress detail".into()); }
        for field in ["createdAt","startedAt","completedAt","durationMs"] { if item.get(field).is_some_and(|value| value.as_u64().is_none_or(|time| time>9_007_199_254_740_991)) { return Err("Todo item has an invalid timestamp".into()); } }
        let mut safe = json!({"id":id,"title":title.trim(),"status":item["status"],"createdBy":item["createdBy"],"updatedBy":item["updatedBy"]});
        for field in ["createdAt","startedAt","completedAt","durationMs","detail"] {
            if let Some(value) = item.get(field) { safe[field] = value.clone(); }
        }
        sanitized.push(safe);
    }
    let active_id=value.get("activeId").and_then(Value::as_str);
    if value.get("activeId").is_some_and(|id| !id.is_null() && (active_id.is_none() || !items.iter().any(|item| item["id"]==active_id.unwrap() && item["status"]=="pending"))) { return Err("Todo snapshot has an invalid active item".into()); }
    let mut result=json!({"protocolVersion":3,"revision":revision,"items":sanitized,"toolAvailable":available,"available":service_available});
    if let Some(active_id)=active_id { result["activeId"]=json!(active_id); }
    Ok(result)
}

fn update_todos(snapshot: &mut Snapshot, value: Option<&Value>, observation: TodoObservation) -> bool {
    let before = (snapshot.todos.clone(), snapshot.todo_sync.clone());
    let next = value.map(validate_todos).transpose();
    match next {
        Ok(Some(next)) => {
            let prior = snapshot.todos.as_ref();
            let lower = prior.is_some_and(|prior| next["revision"].as_u64() < prior["revision"].as_u64());
            let divergent = prior.is_some_and(|prior| next["revision"] == prior["revision"] && todo_task_state(prior) != todo_task_state(&next));
            if lower && observation != TodoObservation::CatchUp { return false; }
            if lower || divergent {
                set_todo_sync(snapshot, "conflict", Some(TODO_CONFLICT_REASON));
            } else {
                let available = next["available"] == true;
                snapshot.todos = Some(next);
                if !available {
                    if !snapshot.todo_sync.as_ref().is_some_and(|sync| sync.state == "conflict") {
                        set_todo_sync(snapshot, "unavailable", Some("This execution cannot provide Todo updates. Saved tasks remain readable."));
                    }
                } else if observation == TodoObservation::Replay {
                    if !snapshot.todo_sync.as_ref().is_some_and(|sync| sync.state == "conflict") {
                        set_todo_sync(snapshot, "stale", Some(TODO_STALE_REASON));
                    }
                } else {
                    set_todo_sync(snapshot, "current", None);
                }
            }
        }
        Ok(None) => {
            if !snapshot.todo_sync.as_ref().is_some_and(|sync| sync.state == "conflict") {
                if let Some(todos) = snapshot.todos.as_mut() { todos["available"] = json!(false); todos["toolAvailable"] = json!(false); }
                set_todo_sync(snapshot, "unavailable", Some("This execution does not report the Still Todo service."));
            }
        }
        Err(_) => {
            if !snapshot.todo_sync.as_ref().is_some_and(|sync| sync.state == "conflict") {
                if value.and_then(|value| value["protocolVersion"].as_u64()).is_some_and(|protocol| protocol != 3) {
                    if let Some(todos) = snapshot.todos.as_mut() { todos["available"] = json!(false); todos["toolAvailable"] = json!(false); }
                }
                set_todo_sync(snapshot, "unavailable", Some("Todo updates could not be verified. The last valid list is still shown."));
            }
        }
    }
    before != (snapshot.todos.clone(), snapshot.todo_sync.clone())
}

async fn emit_todos(thread: &mut Thread) {
    let mut event = Event::new("todos");
    event.todos = thread.snapshot.todos.clone();
    event.todo_sync = thread.snapshot.todo_sync.clone();
    emit(thread, event).await;
}

async fn queue_request_response(thread: &mut Thread, id: Value, response: Value, outcome: Value) -> Result<oneshot::Receiver<Result<(), String>>, StillError> {
    if thread.snapshot.continuity && (thread.awaiting_catch_up || !thread.transport_active) {
        return Err(StillError::friendly("agent_response_offline", "Catch up before answering this shared request."));
    }
    if thread.response_delivery.is_some() {
        return Err(StillError::friendly("agent_response_busy", "A response is already being sent."));
    }
    let (reply, receiver) = oneshot::channel();
    let operation_id = uuid::Uuid::new_v4().to_string();
    thread.response_delivery = Some(PendingResponse { id: id.clone(), operation_id: operation_id.clone(), outcome, reply });
    let request_index = thread.snapshot.pending_permission.as_ref().or(thread.snapshot.pending_input.as_ref()).and_then(|request| request.get("remoteRequestIndex")).cloned();
    if thread.outbound.send(json!({"jsonrpc":"2.0","id":id,"result":response,"_meta":{"operationId":operation_id,"expectedRequestIndex":request_index}})).is_err() {
        thread.response_delivery = None;
        return Err(StillError::friendly("agent_disconnected", "The agent disconnected before the response could be queued."));
    }
    Ok(receiver)
}

async fn await_request_delivery(response: oneshot::Receiver<Result<(), String>>) -> Result<(), StillError> {
    tokio::time::timeout(Duration::from_secs(20), response).await
        .map_err(|_| StillError::friendly("agent_response_unknown", "Response delivery was not confirmed. Check request status before retrying."))?
        .map_err(|_| StillError::friendly("agent_response_unknown", "The response acknowledgement was lost. Check request status before retrying."))?
        .map_err(|message| StillError::friendly("agent_response_failed", message))
}

#[tauri::command]
pub async fn still_agent_send(mut args: SendArgs) -> Result<(), StillError> {
    if args.message.trim().is_empty() || args.message.len() > 120_000 {
        return Err(StillError::friendly(
            "agent_prompt",
            "Message must be non-empty and under 120,000 bytes.",
        ));
    }
    let source = args.source.as_deref().unwrap_or("user");
    if !["user", "parentAgent"].contains(&source) {
        return Err(StillError::friendly("agent_prompt_source", "Invalid message source."));
    }
    let message_id = args.message_id.clone().unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if message_id.is_empty() || message_id.len() > 300 || message_id.chars().any(char::is_control) {
        return Err(StillError::friendly("agent_prompt_identity", "Invalid prompt identity."));
    }
    args.message_id = Some(message_id.clone());
    if args.config.len() > 16 {
        return Err(StillError::friendly("agent_config_invalid", "Choose at most 16 settings before sending."));
    }
    let mut config_ids = std::collections::HashSet::new();
    for setting in &args.config {
        if setting.config_id.is_empty() || setting.config_id.len() > 160 || setting.config_id.chars().any(char::is_control)
            || !config_ids.insert(setting.config_id.as_str())
            || !(setting.value.is_boolean() || setting.value.as_str().is_some_and(|value| value.len() <= 4096 && !value.chars().any(char::is_control))) {
            return Err(StillError::friendly("agent_config_invalid", "A staged setting is invalid or duplicated. Refresh the settings and try again."));
        }
    }
    let row = find_thread(&args.execution_id).await?;
    if args.config.is_empty() { return send_agent_message(&row, args, false).await; }
    {
        let mut thread = row.lock().await;
        if let Some(existing) = thread.messages.iter().find(|event| event.message_id.as_deref() == Some(message_id.as_str())) {
            if existing.text.as_deref() == Some(args.message.as_str()) && existing.source.as_deref().unwrap_or("user") == source { return Ok(()); }
            return Err(StillError::friendly("agent_prompt_identity", "This prompt identity was already used for different content."));
        }
        if thread.config_batch_active || thread.snapshot.turn_active || thread.prompt.is_some() || thread.prompt_delivery.is_some()
            || thread.snapshot.pending_permission.is_some() || thread.snapshot.pending_input.is_some() || !thread.config_requests.is_empty()
            || thread.history_request.is_some() || thread.snapshot.recovery_reason.is_some() || thread.snapshot.recovery_required
            || !matches!(thread.snapshot.state.as_str(), "working" | "complete" | "cancelled" | "error") {
            return Err(StillError::friendly("agent_not_ready", "The conversation is busy or awaiting approval. Your settings and draft are unchanged."));
        }
        thread.config_batch_active = true;
    }
    let result = async {
        if !row.lock().await.snapshot.continuity {
            // Compatibility path for a single-owner v3 worker. Current shared
            // workers use the atomic server-side configure-and-prompt request.
            let mut settings = args.config.clone();
            let options = row.lock().await.snapshot.config_options.clone();
            settings.sort_by_key(|setting| config_setting_rank(&options, &setting.config_id));
            for setting in &settings {
                apply_agent_config(&row, SetConfigArgs { execution_id: args.execution_id.clone(), config_id: setting.config_id.clone(), value: setting.value.clone() }, true).await?;
            }
            verify_config_batch(&row.lock().await.snapshot.config_options, &settings)?;
            let mut prompt = args.clone(); prompt.config.clear();
            return send_agent_message(&row, prompt, true).await;
        }
        match send_agent_message(&row, args.clone(), true).await {
            Err(error) if error.code == "agent_prompt_rejected" && error.message.contains("This shared-session operation is not supported") => {
                // A previously deployed v4 worker can share sessions but predates
                // the atomic batch method. Its generation fences still prevent a
                // prompt from being sent under stale settings.
                let mut settings = args.config.clone();
                let options = row.lock().await.snapshot.config_options.clone();
                settings.sort_by_key(|setting| config_setting_rank(&options, &setting.config_id));
                for setting in &settings {
                    apply_agent_config(&row, SetConfigArgs { execution_id: args.execution_id.clone(), config_id: setting.config_id.clone(), value: setting.value.clone() }, true).await?;
                }
                verify_config_batch(&row.lock().await.snapshot.config_options, &settings)?;
                let mut prompt = args; prompt.config.clear();
                send_agent_message(&row, prompt, true).await
            }
            result => result,
        }
    }.await;
    row.lock().await.config_batch_active = false;
    result
}

fn verify_config_batch(options: &[Value], settings: &[ConfigUpdate]) -> Result<(), StillError> {
    for setting in settings {
        let option = options.iter().find(|option| option.get("id").and_then(Value::as_str) == Some(setting.config_id.as_str()));
        if option.and_then(|option| option.get("currentValue")) != Some(&setting.value)
            || !config_value_is_advertised(&Value::Array(options.to_vec()), &setting.config_id, &setting.value) {
            return Err(StillError::friendly("agent_config_failed", format!("{} changed while applying settings. Review the available choices; no prompt was sent.", setting.config_id)));
        }
    }
    Ok(())
}

fn config_setting_rank(options: &[Value], id: &str) -> u8 {
    let category = options.iter().find(|option| option.get("id").and_then(Value::as_str) == Some(id))
        .and_then(|option| option.get("category")).and_then(Value::as_str).unwrap_or("");
    if category == "model" || id == "still:model" { 0 }
    else if matches!(category, "thought_level" | "reasoning" | "effort" | "variant" | "variants") { 1 }
    else if matches!(category, "mode" | "agent" | "agent_mode") || id == "still:mode" { 2 }
    else { 3 }
}

async fn send_agent_message(row: &Arc<Mutex<Thread>>, args: SendArgs, batch_owner: bool) -> Result<(), StillError> {
    let mut thread = row.lock().await;
    if thread.config_batch_active != batch_owner {
        return Err(StillError::friendly("agent_config_busy", "Settings are being applied for another send."));
    }
    let source = args.source.as_deref().unwrap_or("user");
    let message_id = args.message_id.as_deref().unwrap_or_default();
    if let Some(existing) = thread.messages.iter().find(|event| event.message_id.as_deref() == Some(message_id)) {
        if existing.text.as_deref() == Some(args.message.as_str()) && existing.source.as_deref().unwrap_or("user") == source { return Ok(()); }
        return Err(StillError::friendly("agent_prompt_identity", "This prompt identity was already used for different content."));
    }
    if !matches!(
        thread.snapshot.state.as_str(),
        "working" | "complete" | "cancelled" | "error"
    ) || thread.snapshot.turn_active
        || thread.snapshot.recovery_reason.is_some()
        || thread.prompt.is_some()
        || !thread.config_requests.is_empty()
        || thread.history_request.is_some()
    {
        return Err(StillError::friendly(
            "agent_not_ready",
            "Remote agent is busy or awaiting approval.",
        ));
    }
    let sid = thread.snapshot.agent_session_id.clone().ok_or_else(|| {
        StillError::friendly("agent_not_ready", "ACP session is still initializing.")
    })?;
    let id = next_request_id();
    if thread.snapshot.continuity {
        if thread.awaiting_catch_up || !thread.transport_active || thread.prompt_delivery.is_some() || thread.snapshot.recovery_required {
            return Err(StillError::friendly("agent_not_ready", "Wait for this conversation to catch up before sending."));
        }
        let (reply, receive) = oneshot::channel();
        thread.prompt_delivery = Some((id, reply));
        let generation = thread.snapshot.config_generation;
        // Persist uncertain intent before the SSH write. A process restart cannot
        // turn an unacknowledged send into a fresh, automatically retried prompt.
        thread.snapshot.recovery_required = true;
        thread.snapshot.pending_message_id = Some(message_id.to_owned());
        let mut pending = Event::new("threadState"); pending.state = Some(thread.snapshot.state.clone());
        emit(&mut thread, pending).await;
        if let Err(error) = flush_history(&mut thread).await {
            thread.prompt_delivery = None;
            thread.snapshot.recovery_required = false;
            thread.snapshot.pending_message_id = None;
            return Err(error);
        }
        let (method, params) = if batch_owner && !args.config.is_empty() {
            ("_still/configure_and_prompt", json!({"sessionId":sid,"settings":args.config.iter().map(|item| json!({"configId":item.config_id,"value":item.value})).collect::<Vec<_>>(),"prompt":[{"type":"text","text":args.message}],"_meta":{"messageId":message_id,"source":source,"expectedConfigGeneration":generation}}))
        } else {
            ("session/prompt", json!({"sessionId":sid,"prompt":[{"type":"text","text":args.message}],"_meta":{"messageId":message_id,"source":source,"expectedConfigGeneration":generation}}))
        };
        let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        if thread.outbound.send(request).is_err() {
            thread.prompt_delivery = None; thread.snapshot.recovery_required = false; thread.snapshot.pending_message_id = None;
            let mut event = Event::new("threadState"); event.state = Some(thread.snapshot.state.clone()); emit(&mut thread, event).await;
            return Err(StillError::friendly("agent_prompt_rejected", "The connection closed before this prompt was sent."));
        }
        drop(thread);
        return match tokio::time::timeout(Duration::from_secs(80), receive).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(message))) if message.starts_with("CONFIGURATION_REJECTED:") => Err(StillError::friendly("agent_config_failed", message.trim_start_matches("CONFIGURATION_REJECTED:"))),
            Ok(Ok(Err(message))) => Err(StillError::friendly(if message.starts_with("Prompt delivery could not") || message.contains("delivery is uncertain") { "agent_submission_unknown" } else { "agent_prompt_rejected" }, message)),
            _ => Err(StillError::friendly("agent_submission_unknown", "Prompt acceptance was not confirmed. Reconnect and check history before retrying.")),
        };
    }
    thread.prompt = Some(json!(id));
    thread.snapshot.prompt_id = Some(json!(id));
    thread.snapshot.turn_active = true;
    thread.snapshot.state = "working".into();
    thread.snapshot.last_error = None;
    let mut event = Event::new("userMessage");
    event.text = Some(args.message.clone());
    event.message_id = Some(message_id.to_owned());
    event.source = Some(source.to_owned());
    emit(&mut thread, event).await;
    if thread.outbound.send(json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":args.message}],"_meta":{"messageId":message_id}}})).is_err() {
        thread.prompt=None;thread.snapshot.turn_active=false;thread.snapshot.state="submissionUnknown".into();
        thread.snapshot.last_error = Some("The SSH stream closed while queuing the prompt. Inspect the remote process before retrying.".into());
        let mut event = Event::new("threadError"); event.state = Some("submissionUnknown".into()); event.text = thread.snapshot.last_error.clone(); emit(&mut thread, event).await;
        return Err(StillError::friendly("agent_submission_unknown","The SSH stream closed while queuing the prompt. Inspect the remote process before retrying."));
    }
    Ok(())
}
#[tauri::command]
pub async fn still_agent_revert(args: RevertArgs) -> Result<Snapshot, StillError> {
    let row = find_thread(&args.execution_id).await?;
    let mut thread = row.lock().await;
    if thread.snapshot.continuity { return Err(StillError::friendly("agent_history_unsupported", "Shared-session rewind is not enabled yet. Its history remains intact.")); }
    if thread.snapshot.history_capabilities["revert"] != true { return Err(StillError::friendly("agent_history_unsupported", "This agent does not support reverting conversation messages.")); }
    if thread.snapshot.last_sequence != args.expected_sequence || thread.snapshot.turn_active || thread.prompt.is_some() || thread.permission.is_some() || thread.pending_input_id.is_some() || !thread.config_requests.is_empty() || thread.history_request.is_some() || !matches!(thread.snapshot.state.as_str(), "working" | "complete" | "cancelled" | "error") {
        return Err(StillError::friendly("agent_history_busy", "The conversation changed or is busy. Wait until it is idle before reverting."));
    }
    if thread.snapshot.continuity && (thread.awaiting_catch_up || !thread.transport_active || thread.prompt_delivery.is_some() || thread.cancel_delivery.is_some() || thread.config_batch_active || thread.snapshot.recovery_required) {
        return Err(StillError::friendly("agent_history_busy", "Catch up and finish pending operations before changing shared history."));
    }
    if thread.snapshot.continuity && args.expected_config_generation != thread.snapshot.config_generation {
        return Err(StillError::friendly("agent_history_stale", "Settings changed on another device. Refresh before changing history."));
    }
    if thread.outbound.is_closed() { return Err(StillError::friendly("agent_process_lost", "Resume this conversation before changing its history.")); }
    let message = thread.messages.iter().find(|message| message.message_id.as_deref() == Some(args.message_id.as_str()) && message.checkpoint.is_some()).cloned().ok_or_else(|| StillError::friendly("agent_history_stale", "This message has no current provider checkpoint."))?;
    flush_history(&mut thread).await?;
    let request_id = next_request_id();
    let request = json!({"jsonrpc":"2.0","id":request_id,"method":"_still/session/revert","params":{"sessionId":thread.snapshot.agent_session_id,"checkpoint":message.checkpoint},"_meta":{"messageId":args.message_id,"expectedConfigGeneration":thread.snapshot.config_generation}});
    let (reply, response) = oneshot::channel();
    let previous_state = thread.snapshot.state.clone();
    thread.snapshot.state = "rewinding".into();
    thread.history_request = Some(PendingHistory { request_id, message, previous_state:previous_state.clone(), reply });
    let mut event = Event::new("threadState"); event.state = Some("rewinding".into()); emit(&mut thread, event).await;
    if let Err(error) = flush_history(&mut thread).await {
        thread.history_request = None; thread.snapshot.state = previous_state.clone();
        let mut event = Event::new("threadState"); event.state = Some(previous_state); emit(&mut thread, event).await;
        return Err(error);
    }
    if thread.outbound.send(request).is_err() {
        thread.history_request = None; thread.snapshot.state = previous_state;
        let mut event = Event::new("threadState"); event.state = Some(thread.snapshot.state.clone()); emit(&mut thread, event).await;
        return Err(StillError::friendly("agent_process_lost", "The connection closed before the history request was sent."));
    }
    drop(thread);
    match tokio::time::timeout(Duration::from_secs(65), response).await {
        Ok(Ok(Ok(()))) => Ok(row.lock().await.snapshot.clone()),
        Ok(Ok(Err(message))) => Err(StillError::friendly("agent_history_failed", message)),
        _ => {
            let mut thread = row.lock().await;
            if thread.history_request.is_some() {
                thread.snapshot.state = "submissionUnknown".into();
                thread.snapshot.last_error = Some("The history change was not acknowledged. Inspect the provider session before continuing.".into());
                let mut event = Event::new("threadError"); event.state = Some("submissionUnknown".into()); event.text = thread.snapshot.last_error.clone(); emit(&mut thread, event).await;
            }
            Err(StillError::friendly("agent_history_unknown", "The history change was not acknowledged. Inspect the provider session before continuing."))
        }
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetConfigArgs {
    execution_id: String,
    config_id: String,
    value: Value,
}
#[tauri::command]
pub async fn still_agent_set_config(args: SetConfigArgs) -> Result<(), StillError> {
    let row = find_thread(&args.execution_id).await?;
    apply_agent_config(&row, args, false).await
}

async fn apply_agent_config(row: &Arc<Mutex<Thread>>, args: SetConfigArgs, batch_owner: bool) -> Result<(), StillError> {
    let mut thread = row.lock().await;
    if thread.config_batch_active != batch_owner {
        return Err(StillError::friendly("agent_config_busy", "Settings are being applied before another prompt."));
    }
    let session = thread.snapshot.agent_session_id.clone().ok_or_else(|| {
        StillError::friendly("agent_not_ready", "ACP session is still initializing.")
    })?;
    if thread.snapshot.turn_active
        || !matches!(
            thread.snapshot.state.as_str(),
            "working" | "complete" | "cancelled" | "error"
        )
        || thread.prompt.is_some()
        || thread.prompt_delivery.is_some() && !batch_owner
        || !thread.config_requests.is_empty()
        || thread.history_request.is_some()
    {
        return Err(StillError::friendly(
            "agent_config_busy",
            "Wait until the agent and any setting update are idle.",
        ));
    }
    let valid = config_value_is_advertised(
        &Value::Array(thread.snapshot.config_options.clone()),
        &args.config_id,
        &args.value,
    );
    if !valid {
        return Err(StillError::friendly(
            "agent_config_invalid",
            "Choose a value offered by this agent.",
        ));
    }
    let request_id = next_request_id();
    let (reply, receive) = oneshot::channel();
    let mut request = match args.config_id.as_str() {
        "still:mode" => {
            json!({"jsonrpc":"2.0","id":request_id,"method":"session/set_mode","params":{"sessionId":session,"modeId":args.value}})
        }
        "still:model" => {
            json!({"jsonrpc":"2.0","id":request_id,"method":"session/set_model","params":{"sessionId":session,"modelId":args.value}})
        }
        _ => {
            json!({"jsonrpc":"2.0","id":request_id,"method":"session/set_config_option","params":{"sessionId":session,"configId":args.config_id,"value":args.value}})
        }
    };
    if thread.snapshot.continuity { request["params"]["_meta"] = json!({"expectedConfigGeneration": thread.snapshot.config_generation}); }
    let previous_capabilities = thread.snapshot.capabilities.clone();
    let previous_config = effective_config_key(&thread.snapshot.config_options);
    let previous_capability_cursor = thread.capability_remote_cursor;
    thread.config_requests.insert(
        request_id,
        PendingConfig {
            id: args.config_id,
            value: args.value,
            previous_capabilities,
            previous_config,
            previous_capability_cursor,
            reply,
        },
    );
    if mark_capabilities_stale(&mut thread.snapshot) { emit_capabilities(&mut thread).await; }
    if thread.outbound.send(request).is_err() {
        thread.config_requests.remove(&request_id);
        return Err(StillError::friendly(
            "agent_config_unknown",
            "Remote ACP stream disconnected before config update.",
        ));
    }
    drop(thread);
    tokio::time::timeout(Duration::from_secs(20), receive)
        .await
        .map_err(|_| {
            StillError::friendly(
                "agent_config_unknown",
                "Setting acknowledgement timed out. Refresh the thread before retrying.",
            )
        })?
        .map_err(|_| {
            StillError::friendly(
                "agent_config_unknown",
                "Remote agent disconnected during the setting update.",
            )
        })?
        .map_err(|e| StillError::friendly("agent_config_failed", e))
}

async fn find_thread(id: &str) -> Result<Arc<Mutex<Thread>>, StillError> {
    registry().lock().await.get(id).cloned().ok_or_else(||StillError::friendly("agent_process_lost","This agent transport is no longer attached. Reattach to the server before starting a replacement."))
}

#[tauri::command]
pub async fn still_agent_attach(app: AppHandle, state: State<'_, AppState>, args: AttachArgs) -> Result<Snapshot, StillError> {
    let owner = state.sessions.lock().await.get(&args.native_session_id).cloned().ok_or_else(|| StillError::friendly("agent_session", "Reconnect and verify this server first."))?;
    let server = owner.lock().await;
    if server.status != SessionStatus::Live { return Err(StillError::friendly("agent_session", "Wait until the SSH connection is live.")); }
    let config = server.ssh_config()?;
    let host_key = json!([config.host.to_lowercase(), config.port, config.username]).to_string();
    drop(server);
    let existing = registry().lock().await.get(&args.execution_id).cloned();
    let saved = if let Some(row) = &existing { row.lock().await.snapshot.clone() }
        else { agent_store::load_snapshot(&app, args.conversation_id.clone()).await? };
    if saved.execution_id != args.execution_id || saved.conversation_id != args.conversation_id || saved.host_key != host_key || !saved.persistent {
        return Err(StillError::friendly("agent_attach_identity", "This persistent execution belongs to a different conversation or server."));
    }
    if saved.remote_imported && !saved.continuity {
        return Err(StillError::friendly("agent_continuity_upgrade", "This conversation uses an older worker. Sync its saved session details, then use Upgrade saved session after its previous worker has stopped. Its desktop connection has not been replaced and no prompt has been resent."));
    }
    if let Some(row) = &existing {
        let thread = row.lock().await;
        if thread.transport_active {
            if thread.snapshot.state == "detached" { return Err(StillError::friendly("agent_attach_pending", "The old transport is still closing. Try again shortly.")); }
            return Ok(thread.snapshot.clone());
        }
    }
    let (remote, mut bootstrap_payload) = persistent_command(&saved.execution_id, &saved.conversation_id, &saved.cwd, &saved.agent_id, "", false, saved.remote_cursor, None, None, None, saved.custom_agent.as_ref(), saved.parent_conversation_id.as_deref())?;
    if saved.continuity {
        let mut payload: Value = serde_json::from_slice(&base64::engine::general_purpose::STANDARD.decode(&bootstrap_payload).unwrap()).unwrap();
        payload["requireContinuity"] = json!(true);
        bootstrap_payload = base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&payload).unwrap());
    }
    let mut channel = ssh_worker::open_agent_exec(&args.native_session_id,&remote).await.map_err(|error| StillError::friendly("agent_attach", format!("Could not reattach to the server-side agent: {error}")))?;
    let bootstrap_data = match bootstrap_remote(&mut channel, &bootstrap_payload).await {
        Ok(data) => data,
        Err(error) => {
            let _ = channel.eof().await; let _ = channel.close().await;
            return Err(StillError::friendly("agent_attach", format!("Could not start the server-side transport: {error}")));
        }
    };
    let (outbound, outbound_rx) = mpsc::unbounded_channel();
    let (cancel, cancel_rx) = mpsc::unbounded_channel();
    let (close, close_rx) = mpsc::unbounded_channel();
    let row = if let Some(row) = existing {
        let mut thread = row.lock().await;
        if thread.transport_active { return Ok(thread.snapshot.clone()); }
        thread.outbound = outbound; thread.cancel = cancel; thread.close = close;
        thread.permission = None; thread.pending_input_id = None;
        thread.snapshot.pending_permission = None; thread.snapshot.pending_input = None;
        thread.snapshot.state = "connecting".into(); thread.snapshot.last_error = None;
        thread.awaiting_catch_up = true;
        thread.capability_remote_cursor = thread.snapshot.remote_cursor;
        if mark_capabilities_stale(&mut thread.snapshot) { emit_capabilities(&mut thread).await; }
        if mark_todos_stale(&mut thread.snapshot) { emit_todos(&mut thread).await; }
        thread.transport_active = true;
        thread.transport_epoch = thread.transport_epoch.saturating_add(1);
        drop(thread); row
    } else {
        let lease = agent_store::lease(&app, args.conversation_id).await?;
        let messages = agent_store::history_messages(&app, saved.conversation_id.clone()).await?;
        let recovering_uncertain = saved.recovery_required || matches!(saved.state.as_str(), "submissionUnknown" | "rewinding");
        let mut snapshot = saved;
        snapshot.state = "connecting".into(); snapshot.last_error = None;
        let stale_changed = mark_capabilities_stale(&mut snapshot);
        let todo_stale_changed = mark_todos_stale(&mut snapshot);
        let capability_remote_cursor = snapshot.remote_cursor;
        let row = Arc::new(Mutex::new(Thread {
            prompt: snapshot.prompt_id.clone(), snapshot, app, outbound, cancel, close,
            permission: None, pending_input_id: None, config_requests: HashMap::new(), response_delivery: None,
            transport_active: true, transport_epoch: 1, recovering_uncertain, resume_session_id: None, early_updates: Vec::new(), cleanup_error: None,
            unsaved: VecDeque::new(), history_lease: Some(lease), messages, history_request: None, reconcile_request: None,
            load_session: false, capability_notice: None,
            awaiting_catch_up: true, capability_remote_cursor, subagent_requests: HashMap::new(), prompt_delivery: None, config_batch_active: false, cancel_delivery: None,
        }));
        if stale_changed {
            let mut thread = row.lock().await;
            emit_capabilities(&mut thread).await;
        }
        if todo_stale_changed { let mut thread = row.lock().await; emit_todos(&mut thread).await; }
        row
    };
    let snapshot = row.lock().await.snapshot.clone();
    registry().lock().await.insert(args.execution_id, row.clone());
    let cwd = snapshot.cwd.clone();
    tokio::spawn(run(channel,row,outbound_rx,cancel_rx,close_rx,cwd,bootstrap_data));
    Ok(snapshot)
}
#[tauri::command]
pub async fn still_agent_snapshot(args: IdArgs) -> Result<Snapshot, StillError> {
    let row = find_thread(&args.execution_id).await?;
    let thread = row.lock().await;
    let mut snapshot = thread.snapshot.clone();
    snapshot.active_message_ids = Some(thread.messages.iter().filter_map(|message| message.message_id.clone()).collect());
    Ok(snapshot)
}
#[tauri::command]
pub async fn still_agent_reconcile(args: IdArgs) -> Result<(), StillError> {
    let row = find_thread(&args.execution_id).await?;
    let mut thread = row.lock().await;
    if thread.snapshot.recovery_reason.is_some() {
        return Err(StillError::friendly("agent_worker_unavailable", WORKER_UNAVAILABLE));
    }
    if !thread.snapshot.persistent || !thread.transport_active {
        return Err(StillError::friendly("agent_reconcile_offline", "Reconnect this conversation to its server before checking the remote agent."));
    }
    if thread.reconcile_request.is_some() {
        return Err(StillError::friendly("agent_reconcile_busy", "A status check is already in progress."));
    }
    let request_id = next_request_id();
    let (reply, receive) = oneshot::channel();
    thread.reconcile_request = Some(PendingReconcile { request_id, reply });
    let request = if let Some(message_id) = &thread.snapshot.pending_message_id {
        json!({"jsonrpc":"2.0","id":request_id,"method":"_still/prompt_receipt","params":{"messageId":message_id}})
    } else { json!({"jsonrpc":"2.0","id":request_id,"method":"_still/status","params":{}}) };
    if thread.outbound.send(request).is_err() {
        thread.reconcile_request = None;
        return Err(StillError::friendly("agent_reconcile_offline", "The status request could not reach the remote worker."));
    }
    drop(thread);
    match tokio::time::timeout(Duration::from_secs(15), receive).await {
        Ok(Ok(Ok(()))) => Ok(()),
        Ok(Ok(Err(message))) => Err(StillError::friendly("agent_reconcile_failed", message)),
        _ => {
            let mut thread = row.lock().await;
            if thread.reconcile_request.as_ref().is_some_and(|pending| pending.request_id == request_id) { thread.reconcile_request = None; }
            Err(StillError::friendly("agent_reconcile_unknown", "The server did not confirm the agent's status. No prompt was resent; try the status check again."))
        }
    }
}
#[tauri::command]
pub async fn still_agent_cancel(args: IdArgs) -> Result<(), StillError> {
    let row = find_thread(&args.execution_id).await?;
    let mut thread = row.lock().await;
    if !thread.snapshot.turn_active {
        return Err(StillError::friendly(
            "agent_turn_idle",
            "There is no active prompt to cancel.",
        ));
    }
    if thread.snapshot.continuity {
        if thread.awaiting_catch_up || !thread.transport_active || thread.cancel_delivery.is_some() {
            return Err(StillError::friendly("agent_cancel_busy", "Wait for the conversation to catch up or the previous cancellation to finish."));
        }
        let id = next_request_id();
        let (reply, receive) = oneshot::channel();
        thread.cancel_delivery = Some((id, reply));
        if thread.outbound.send(json!({"jsonrpc":"2.0","id":id,"method":"session/cancel","params":{"sessionId":thread.snapshot.agent_session_id,"_meta":{"promptId":thread.snapshot.prompt_id}}})).is_err() {
            thread.cancel_delivery = None;
            return Err(StillError::friendly("agent_process_lost", "The connection closed; cancellation was not sent."));
        }
        drop(thread);
        return match tokio::time::timeout(Duration::from_secs(15), receive).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(message))) => Err(StillError::friendly("agent_cancel_failed", message)),
            _ => Err(StillError::friendly("agent_cancel_unknown", "Cancellation was not confirmed. Check the current turn before retrying.")),
        };
    }
    thread.cancel.send(()).map_err(|_| {
        StillError::friendly(
            "agent_process_lost",
            "The remote agent disconnected; cancellation was not sent.",
        )
    })
}
#[tauri::command]
pub async fn still_agent_subagent_reply(args: SubagentReplyArgs) -> Result<(), StillError> {
    if args.request_id.is_empty() || args.request_id.len() > 160 || args.request_id.chars().any(char::is_control) {
        return Err(StillError::friendly("agent_subagent_request", "Invalid subagent request identity."));
    }
    if args.result.is_some() == args.error.is_some() {
        return Err(StillError::friendly("agent_subagent_reply", "Provide either a result or an error."));
    }
    let row = find_thread(&args.execution_id).await?;
    let thread = row.lock().await;
    if !thread.subagent_requests.contains_key(&args.request_id) {
        return Err(StillError::friendly("agent_subagent_stale", "This subagent request is no longer pending."));
    }
    let response = if let Some(result) = args.result {
        json!({"jsonrpc":"2.0","id":args.request_id,"result":result})
    } else {
        json!({"jsonrpc":"2.0","id":args.request_id,"error":{"code":-32000,"message":args.error.unwrap_or_else(|| "Subagent operation failed.".into())}})
    };
    if serde_json::to_vec(&response).map_or(true, |value| value.len() > 256 * 1024) {
        return Err(StillError::friendly("agent_subagent_reply", "Subagent result exceeds the response size limit."));
    }
    thread.outbound.send(response).map_err(|_| StillError::friendly("agent_process_lost", "The parent agent disconnected before the subagent result could be returned."))?;
    Ok(())
}
#[tauri::command]
pub async fn still_agent_close(args: IdArgs) -> Result<(), StillError> {
    let Some(row) = registry().lock().await.get(&args.execution_id).cloned() else {
        return Ok(());
    };
    let mut thread = row.lock().await;
    flush_history(&mut thread).await?;
    if let Some(error) = &thread.cleanup_error {
        return Err(StillError::friendly("agent_close_unknown", error));
    }
    if thread.snapshot.turn_active || thread.history_request.is_some() {
        return Err(StillError::friendly(
            "agent_busy",
            "Stop the agent before deleting this conversation.",
        ));
    }
    let (reply, response) = oneshot::channel();
    let sent = thread.close.send(reply).is_ok();
    drop(thread);
    if sent {
        tokio::time::timeout(Duration::from_secs(10), response).await
            .map_err(|_| StillError::friendly("agent_close_unknown", "Agent shutdown was not confirmed. Refresh before deleting this conversation."))?
            .map_err(|_| StillError::friendly("agent_close_unknown", "Agent shutdown acknowledgement was lost. Refresh before deleting this conversation."))?
            .map_err(|message| StillError::friendly("agent_close_unknown", message))?;
        // The worker distinguishes confirmed EOF from its bounded shutdown timeout.
    }
    registry().lock().await.remove(&args.execution_id);
    row.lock().await.history_lease.take();
    Ok(())
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputArgs {
    execution_id: String,
    request_id: Value,
    answers: Option<Value>,
}
#[tauri::command]
pub async fn still_agent_input(args: InputArgs) -> Result<(), StillError> {
    let row = find_thread(&args.execution_id).await?;
    let mut thread = row.lock().await;
    if thread.pending_input_id.as_ref() != Some(&args.request_id) {
        return Err(StillError::friendly(
            "agent_input_stale",
            "This question is no longer pending.",
        ));
    }
    let title = thread.snapshot.pending_input.as_ref().and_then(|request| request["title"].as_str()).unwrap_or("Agent needs your input").to_owned();
    let answered = args.answers.is_some();
    let result = if let Some(answers) = args.answers {
        json!({"action":"accept","content":answers})
    } else {
        json!({"action":"decline"})
    };
    let outcome = json!({"requestId":args.request_id,"kind":"question","title":title,"outcome":if answered {"answered"} else {"dismissed"}});
    let response = queue_request_response(&mut thread,args.request_id,result,outcome).await?;
    drop(thread);
    await_request_delivery(response).await
}
#[tauri::command]
pub async fn still_agent_respond(args: PermissionArgs) -> Result<(), StillError> {
    let row = find_thread(&args.execution_id).await?;
    let mut thread = row.lock().await;
    let permission = thread.permission.as_ref().ok_or_else(|| {
        StillError::friendly("agent_permission_expired", "Approval is no longer pending.")
    })?;
    let id = permission.id.clone();
    if id != args.request_id {
        return Err(StillError::friendly(
            "agent_permission_stale",
            "This approval belongs to a different request.",
        ));
    }
    let selected = permission.options.iter().find(|option| {
        option.get("optionId").and_then(Value::as_str) == Some(args.option_id.as_str())
    });
    let Some(selected) = selected else {
        return Err(StillError::friendly(
            "agent_permission_invalid",
            "Choose an option the remote agent actually offered.",
        ));
    };
    let title = thread.snapshot.pending_permission.as_ref().and_then(|request| request["title"].as_str()).unwrap_or("Permission required").to_owned();
    let option_name = selected.get("name").and_then(Value::as_str).unwrap_or(&args.option_id).to_owned();
    let option_kind = selected.get("kind").and_then(Value::as_str).unwrap_or("");
    let outcome_kind = if option_kind.starts_with("reject") { "rejected" } else if option_kind.starts_with("allow") { "approved" } else { "uncertain" };
    let outcome = json!({"requestId":args.request_id,"kind":"permission","title":title,"outcome":outcome_kind,"responseLabel":option_name});
    let result = json!({"outcome":{"outcome":"selected","optionId":args.option_id}});
    let response = queue_request_response(&mut thread,args.request_id,result,outcome).await?;
    drop(thread);
    await_request_delivery(response).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn caller_assigned_conversation_id_is_a_create_unless_resume_is_explicit() {
        assert_eq!(resume_requested(None, None), Ok(false));
        assert_eq!(resume_requested(Some("new-subagent-id"), None), Ok(false));
        assert_eq!(resume_requested(Some("saved-conversation"), Some("provider-session")), Ok(true));
        assert!(resume_requested(None, Some("provider-session")).is_err());
        assert!(resume_requested(Some("saved-conversation"), Some("")).is_err());
    }

    fn custom_fixture() -> CustomAgent {
        CustomAgent { id: "custom-fixture".into(), host_key: "server-a".into(), name: "Orbit CLI".into(), executable: "/opt/agent with spaces".into(), args: vec!["--acp".into(), "literal $(touch never)".into(), "".into()], transport: "acp-v1".into() }
    }
    #[test]
    fn custom_definition_validates_identity_server_and_literal_arguments() {
        let agent = custom_fixture();
        assert!(validate_custom(&agent.id, Some(&agent)).is_ok());
        assert!(validate_custom(&agent.id, None).is_err());
        assert!(validate_custom("codex", Some(&agent)).is_err());
        assert!(validate_custom_host(Some(&agent), "server-a").is_ok());
        assert!(validate_custom_host(Some(&agent), "server-b").is_err());
        assert_eq!(agent_transport(&agent.id), "acp-v1");
        assert!(definition(&agent.id).is_some());
        for executable in ["cli --acp", "./cli", "$(evil)", "", "bad\npath"] {
            let mut invalid = agent.clone(); invalid.executable = executable.into();
            assert!(validate_custom(&invalid.id, Some(&invalid)).is_err());
        }
        let mut invalid = agent.clone(); invalid.args = vec!["bad\0arg".into()];
        assert!(validate_custom(&invalid.id, Some(&invalid)).is_err());
        invalid.args = vec![String::new(); 65];
        assert!(validate_custom(&invalid.id, Some(&invalid)).is_err());
        invalid.args = vec!["a".repeat(4096); 5];
        assert!(validate_custom(&invalid.id, Some(&invalid)).is_err());
        assert!(!custom_id("custom-bad/id"));
    }
    #[test]
    fn custom_launch_payload_preserves_command_without_shell_and_attach_never_relaunches() {
        let agent = custom_fixture();
        let (_, raw) = persistent_command("custom-execution", "conversation", "/srv/project", &agent.id, &agent.executable, true, 0, None, None, None, Some(&agent), None).unwrap();
        let payload: Value = serde_json::from_slice(&base64::engine::general_purpose::STANDARD.decode(raw).unwrap()).unwrap();
        assert_eq!(payload["command"], json!([agent.executable, "--acp", "literal $(touch never)", ""]));
        assert_eq!(payload["agentId"], agent.id);
        assert_eq!(payload["env"], json!({}));
        assert!(persistent_command("custom-execution", "conversation", "/srv/project", &agent.id, &agent.executable, true, 0, None, None, None, None, None).is_err());
        let (_, raw) = persistent_command("custom-execution", "conversation", "/srv/project", &agent.id, "", false, 9, None, None, None, None, None).unwrap();
        let payload: Value = serde_json::from_slice(&base64::engine::general_purpose::STANDARD.decode(raw).unwrap()).unwrap();
        assert_eq!(payload["command"], json!([]));
        assert_eq!(payload["after"], 9);
    }
    #[test]
    fn custom_snapshot_retains_original_launch_in_history_headers() {
        let mut snapshot = capability_snapshot(validate_capabilities(&capability_fixture(), "execution-1", "pi", "session-1", "/srv/project").unwrap());
        let custom = custom_fixture();
        snapshot.agent_id = custom.id.clone(); snapshot.custom_agent = Some(custom.clone());
        snapshot.capabilities = None;
        let restored: Snapshot = serde_json::from_value(serde_json::to_value(snapshot.history_header()).unwrap()).unwrap();
        assert_eq!(restored.custom_agent, Some(custom));
    }

    #[test]
    fn root_workers_receive_verified_subagent_eligibility_and_children_do_not() {
        let agents = vec![
            SubagentAgent { agent_id: "codex".into(), executable: Some("/opt/codex/bin/codex".into()), available: true, reason: None },
            SubagentAgent { agent_id: "claude".into(), executable: None, available: false, reason: Some("Needs sign-in\nrun claude".into()) },
            SubagentAgent { agent_id: "custom-x".into(), executable: Some("/bin/x".into()), available: true, reason: None },
            SubagentAgent { agent_id: "pi".into(), executable: Some("pi; rm -rf /".into()), available: true, reason: None },
        ];
        let decode = |raw: String| -> Value { serde_json::from_slice(&base64::engine::general_purpose::STANDARD.decode(raw).unwrap()).unwrap() };
        let (_, root) = persistent_command_with("agent-root", "root", "/srv/project", "opencode", "opencode", true, 0, None, None, None, None, None, Some(&agents)).unwrap();
        let root = decode(root);
        assert_eq!(root["subagentAgents"], json!([
            {"agentId":"codex","executable":"/opt/codex/bin/codex","available":true},
            {"agentId":"claude","available":false,"reason":"Needs sign-inrun claude"},
        ]));
        let (_, child) = persistent_command_with("agent-child", "child", "/srv/project", "opencode", "opencode", true, 0, None, None, None, None, Some("root"), Some(&agents)).unwrap();
        assert!(decode(child).get("subagentAgents").is_none());
        let (_, attach) = persistent_command_with("agent-root", "root", "/srv/project", "opencode", "", false, 3, None, None, None, None, None, Some(&agents)).unwrap();
        assert!(decode(attach).get("subagentAgents").is_none(), "an attach never relaunches the worker, so it carries no eligibility");
    }
    #[test]
    fn persistent_agent_bootstrap_streams_large_sources_over_stdin() {
        let runtime = ProviderRuntime {
            transport: "codex-app-server".into(),
            executable: Some("/usr/local/bin/codex".into()),
            version: Some("codex-cli 0.52.0".into()),
            version_source: Some("executable".into()),
            version_observed_at: Some(1_793_372_400_000),
        };
        let (command, payload) = persistent_command("agent-test-1", "conversation-1", "/srv/project", "opencode", "opencode", true, 0, Some(&runtime), None, None, None, Some("parent-1")).unwrap();
        assert!(command.len() < 8 * 1024, "SSH exec command must stay far below Linux's 128 KiB argument limit");
        assert!(!command.contains(&payload), "base64 configuration belongs on stdin, never in the SSH exec argument");
        assert!(payload.len() > 128 * 1024, "test fixture should exercise the Linux per-argument overflow boundary");
        let decoded = base64::engine::general_purpose::STANDARD.decode(payload).unwrap();
        let config: Value = serde_json::from_slice(&decoded).unwrap();
        assert_eq!(config["source"], include_str!("../agent-host/supervisor.mjs"));
        assert_eq!(config["todosSource"], include_str!("../agent-host/todos.mjs"));
        assert_eq!(config["command"][3], include_str!("../agent-host/bridge.mjs"));
        assert_eq!(config["providerRuntime"]["transport"], "codex-app-server");
        assert_eq!(config["parentConversationId"], "parent-1");
        let worker_env: Value = serde_json::from_str(config["env"]["STILL_PROVIDER_RUNTIME"].as_str().unwrap()).unwrap();
        assert_eq!(worker_env, config["providerRuntime"], "the worker must receive the same launch-time runtime facts");

        let (attach_command, attach_payload) = persistent_command("agent-test-1", "conversation-1", "/srv/project", "opencode", "", false, 17, None, None, None, None, Some("parent-1")).unwrap();
        assert!(attach_command.len() < 8 * 1024);
        assert!(attach_payload.len() < 1024, "reattach does not need to retransmit bundled source code");
        let attach_config: Value = serde_json::from_slice(&base64::engine::general_purpose::STANDARD.decode(attach_payload).unwrap()).unwrap();
        assert!(attach_config.get("source").is_none());
        assert!(attach_config.get("providerRuntime").is_none(), "reattach keeps the worker's existing facts");
        assert_eq!(attach_config["command"], json!([]));
    }
    #[test]
    fn provider_runtime_transports_and_version_output_stay_bounded() {
        for (id, transport) in [("opencode", "http-v2+sse"), ("codex", "codex-app-server"), ("claude", "claude-stream-json"), ("pi", "pi-rpc"), ("gemini", "acp-v1")] {
            assert_eq!(agent_transport(id), transport);
        }
        let parsed = parse_versions("STILL_NODE:22.1.0\nSTILL_VERSION:codex:codex-cli 0.52.0\nSTILL_VERSION:pi:\nSTILL_VERSION::1.2.3\nSTILL_VERSION:claude:2.0.1 (Claude Code)");
        assert_eq!(parsed.get("codex").map(String::as_str), Some("codex-cli 0.52.0"));
        assert_eq!(parsed.get("claude").map(String::as_str), Some("2.0.1 (Claude Code)"));
        assert_eq!(parsed.len(), 2, "empty ids/versions and the Node line are not provider versions");
        let unknown = ProviderRuntime { transport: "pi-rpc".into(), executable: Some("pi".into()), version: None, version_source: None, version_observed_at: None };
        let (_, payload) = persistent_command("agent-test-2", "conversation-2", "/srv/project", "pi", "pi", true, 0, Some(&unknown), None, None, None, None).unwrap();
        let config: Value = serde_json::from_slice(&base64::engine::general_purpose::STANDARD.decode(payload).unwrap()).unwrap();
        assert!(config["providerRuntime"].get("version").is_none(), "an unknown version stays absent rather than guessed");
        assert_eq!(config["providerRuntime"]["transport"], "pi-rpc");
    }
    #[test]
    fn resumed_todo_seed_stays_in_stdin_config_and_never_in_the_ssh_command() {
        let repeated_title = "😀".repeat(500);
        let repeated_detail = "🧭".repeat(500);
        let items = (0..100)
            .map(|index| json!({
                "id":format!("task-{index}"),"title":repeated_title,"status":"pending",
                "createdBy":"agent","updatedBy":"agent","createdAt":1,"startedAt":1,
                "detail":repeated_detail
            }))
            .collect::<Vec<_>>();
        let seed = json!({"revision":12,"items":items,"activeId":"task-0"});
        let seed_bytes = serde_json::to_vec(&seed).unwrap();
        assert!(seed_bytes.len() > 128 * 1024, "fixture should exceed Linux's per-argument limit if copied into argv");
        assert!(seed_bytes.len() < 1024 * 1024, "valid seed remains under the private file limit");
        let (command, payload) = persistent_command("agent-seed-1", "conversation-seed", "/srv/project", "pi", "pi", true, 0, None, Some(&seed), None, None, None).unwrap();
        assert!(command.len() < 8 * 1024);
        assert!(!command.contains("Resume the prior checklist") && !command.contains("task-0"));
        let config: Value = serde_json::from_slice(&base64::engine::general_purpose::STANDARD.decode(payload).unwrap()).unwrap();
        assert_eq!(config["todoSeed"], seed, "native passes only its validated snapshot through bootstrap stdin");
        assert!(config["todoSeed"].get("toolAvailable").is_none());
    }
    #[test]
    fn replacement_seed_requires_the_saved_host_folder_provider_and_explicit_session() {
        let mut saved = capability_snapshot(validate_capabilities(&capability_fixture(), "execution-1", "pi", "session-1", "/srv/project").unwrap());
        assert!(validate_resume_scope(&saved, "host", "pi", "/srv/project", Some("session-1")).is_ok());
        for (host, agent, cwd, session) in [
            ("other-account", "pi", "/srv/project", Some("session-1")),
            ("host", "codex", "/srv/project", Some("session-1")),
            ("host", "pi", "/other-folder", Some("session-1")),
            ("host", "pi", "/srv/project", Some("wrong-session")),
            ("host", "pi", "/srv/project", None),
        ] { assert!(validate_resume_scope(&saved, host, agent, cwd, session).is_err()); }
        saved.resumable = false;
        assert!(validate_resume_scope(&saved, "host", "pi", "/srv/project", Some("session-1")).is_err());
        saved.resumable = true; saved.turn_active = true;
        assert!(validate_resume_scope(&saved, "host", "pi", "/srv/project", Some("session-1")).is_err());
    }
    #[test]
    fn legacy_managed_execution_must_be_explicitly_closed_before_replacement() {
        let mut legacy = capability_snapshot(validate_capabilities(&capability_fixture(), "execution-1", "pi", "session-1", "/srv/project").unwrap());
        legacy.capabilities = None;
        legacy.todos = None;
        assert!(validate_replacement_execution(&legacy, "conversation-1").is_err(), "native ownership guard does not depend on the upgraded worker report");
        assert!(validate_replacement_execution(&legacy, "another-conversation").is_ok());
        assert!(validate_resume_scope(&legacy, "host", "pi", "/srv/project", Some("session-1")).is_ok(), "an explicitly resumed closed legacy snapshot remains compatible");
    }
    #[test]
    fn worker_loss_recovery_is_durable_and_does_not_clear_uncertain_operations() {
        let mut saved = capability_snapshot(validate_capabilities(&capability_fixture(), "execution-1", "pi", "session-1", "/srv/project").unwrap());
        saved.state = "error".into();
        saved.recovery_reason = Some(RecoveryReason::WorkerUnavailable);
        let restored: Snapshot = serde_json::from_value(serde_json::to_value(saved.history_header()).unwrap()).unwrap();
        assert_eq!(restored.recovery_reason, Some(RecoveryReason::WorkerUnavailable));
        assert!(validate_resume_scope(&restored, "host", "pi", "/srv/project", Some("session-1")).is_ok());
        saved.recovery_required = true;
        assert!(validate_resume_scope(&saved, "host", "pi", "/srv/project", Some("session-1")).is_err());
        saved.recovery_required = false; saved.state = "submissionUnknown".into();
        assert!(validate_resume_scope(&saved, "host", "pi", "/srv/project", Some("session-1")).is_err());
        let event: Event = serde_json::from_value(json!({"sequence":1,"type":"threadError","recoveryReason":"workerUnavailable"})).unwrap();
        assert_eq!(event.recovery_reason, Some(RecoveryReason::WorkerUnavailable));
    }
    #[test]
    fn missing_modules_and_network_failures_are_not_proof_of_worker_death() {
        assert!(legacy_worker_unavailable("Persistent worker is not available. The remote server may have restarted."));
        assert!(legacy_worker_unavailable("The remote agent process has ended. Resume its provider session explicitly."));
        assert!(legacy_worker_unavailable("The remote agent worker has ended; resume its saved provider session explicitly."));
        assert!(!legacy_worker_unavailable("Cannot find module '/home/user/transport.mjs'"));
        assert!(!legacy_worker_unavailable("SSH connection timed out"));
        assert!(!legacy_worker_unavailable("Permission denied"));
    }
    #[test]
    fn bootstrap_buffered_worker_reports_are_consumed_without_another_ssh_packet() {
        let report = json!({"jsonrpc":"2.0","method":"_still/unavailable","params":{"executionId":"execution-1","reason":"workerUnavailable","message":"Already stopped λ"}});
        let mut buffer = serde_json::to_vec(&report).unwrap();
        let mut discarding = false; let mut issue = None;
        assert!(next_agent_frame(&mut buffer, &mut discarding, &mut issue).is_none(), "split records must wait for their newline");
        buffer.push(b'\n');
        assert_eq!(next_agent_frame(&mut buffer, &mut discarding, &mut issue), Some(report));
        assert!(buffer.is_empty() && issue.is_none() && !discarding);
    }
    #[test]
    fn native_frame_recovery_discards_oversized_tails_but_keeps_the_next_worker_report() {
        let mut buffer = vec![b'x'; FRAME_LIMIT + 1];
        let mut discarding = false; let mut issue = None;
        assert!(next_agent_frame(&mut buffer, &mut discarding, &mut issue).is_none());
        assert!(discarding && issue.is_some());
        let report = json!({"method":"_still/unavailable","params":{"executionId":"execution-1","reason":"workerUnavailable"}});
        buffer.extend_from_slice(b"not a JSON record\n");
        buffer.extend_from_slice(&serde_json::to_vec(&report).unwrap()); buffer.push(b'\n');
        assert_eq!(next_agent_frame(&mut buffer, &mut discarding, &mut issue), Some(report));
        assert!(buffer.is_empty() && !discarding);
    }
    #[test]
    fn replacement_bootstrap_carries_explicit_recovery_scope_but_never_a_prompt() {
        let previous = json!({"executionId":"old-execution","agentSessionId":"saved-session"});
        let (command, payload) = persistent_command("new-execution", "conversation", "/srv/project", "pi", "pi", true, 0, None, None, Some(&previous), None, None).unwrap();
        let config: Value = serde_json::from_slice(&base64::engine::general_purpose::STANDARD.decode(payload).unwrap()).unwrap();
        assert_eq!(config["recoverFrom"], previous);
        assert!(config["recoverySource"].as_str().unwrap().contains("recoverExecutionOwner"));
        assert!(config.get("prompt").is_none());
        assert!(!command.contains("old-execution") && !command.contains("saved-session"));
    }
    #[test]
    fn discovery_availability_reports_identity_without_claiming_support() {
        let runtime = ProviderRuntime { transport: "acp-v1".into(), executable: Some("/home/user/.local/bin/gemini".into()), version: None, version_source: None, version_observed_at: None };
        assert_eq!(serde_json::to_value(&runtime).unwrap(), json!({"transport":"acp-v1","executable":"/home/user/.local/bin/gemini"}));
    }
    fn capability_fixture() -> Value {
        json!({
            "schemaVersion":1,"executionId":"execution-1","agentSessionId":"session-1","cwd":"/srv/project",
            "configGeneration":2,"observedAt":1234,"freshness":"stale","ignoredMetadata":"drop me",
            "providerRuntime":{"transport":"pi-rpc","executable":"/usr/bin/pi","version":"Pi 0.9.1","versionSource":"executable","versionObservedAt":1230,"ignoredRuntime":"drop me"},
            "features":{
                "sharedTodos":{"status":"supported","evidence":"observed","reason":"An authenticated tool call succeeded."},
                "providerPlans":{"status":"unsupported","evidence":"adapter","reason":"This integration does not consume provider plans."},
                "providerTaskProjection":{"status":"unsupported","evidence":"adapter","reason":"Native tasks are not synchronized."},
                "clientTodoWrite":{"status":"unsupported","evidence":"adapter","reason":"The agent owns Todo changes."},
                "unknownFeature":{"status":"supported","evidence":"observed","reason":"Ignored."}
            }
        })
    }
    fn capability_snapshot(report: CapabilityReport) -> Snapshot {
        Snapshot {
            conversation_id: "conversation-1".into(), host_key: "host".into(),
            execution_id: "execution-1".into(), local_session_id: "local".into(),
            agent_id: "pi".into(), agent_name: "Pi".into(), custom_agent: None, parent_conversation_id: None, agent_session_id: Some("session-1".into()),
            cwd: "/srv/project".into(), state: "detached".into(), transcript: Vec::new(),
            pending_permission: None, last_error: None, last_sequence: 0, turn_active: false,
            config_options: Vec::new(), commands: Vec::new(), pending_input: None, resumable: true,
            history_capabilities: json!({"revert":false,"retry":false}), active_message_ids: None,
            persistent: true, continuity: false, remote_imported: false, config_generation: 0, pending_message_id: None, remote_cursor: 12, prompt_id: None, recovery_required: false,
            recovery_reason: None,
            todos: None, todo_sync: None, capabilities: Some(report),
        }
    }
    #[test]
    fn capability_wire_validation_binds_scope_drops_unknowns_and_owns_freshness() {
        let report = validate_capabilities(&capability_fixture(), "execution-1", "pi", "session-1", "/srv/project").unwrap();
        assert_eq!(report.freshness, "current", "worker-supplied freshness is never trusted");
        assert_eq!(report.config_generation, 2);
        assert_eq!(report.provider_runtime.transport, "pi-rpc");
        let saved = serde_json::to_value(report).unwrap();
        assert!(saved.get("ignoredMetadata").is_none());
        assert!(saved["providerRuntime"].get("ignoredRuntime").is_none());
        assert!(saved["features"].get("unknownFeature").is_none());
        assert_eq!(saved["features"]["sharedTodos"]["evidence"], "observed");
    }
    #[test]
    fn capability_wire_validation_rejects_scope_claim_and_size_violations() {
        let raw = capability_fixture();
        assert!(validate_capabilities(&raw, "another-execution", "pi", "session-1", "/srv/project").is_err());
        assert!(validate_capabilities(&raw, "execution-1", "pi", "another-session", "/srv/project").is_err());
        assert!(validate_capabilities(&raw, "execution-1", "pi", "session-1", "/another/project").is_err());
        let mut wrong_transport = raw.clone();
        wrong_transport["providerRuntime"]["transport"] = json!("acp-v1");
        assert!(validate_capabilities(&wrong_transport, "execution-1", "pi", "session-1", "/srv/project").is_err());
        let mut promoted = raw.clone();
        promoted["features"]["clientTodoWrite"] = json!({"status":"supported","evidence":"observed","reason":"User editing is enabled."});
        assert!(validate_capabilities(&promoted, "execution-1", "pi", "session-1", "/srv/project").is_err());
        let mut missing_evidence = raw.clone();
        missing_evidence["features"]["sharedTodos"].as_object_mut().unwrap().remove("evidence");
        assert!(validate_capabilities(&missing_evidence, "execution-1", "pi", "session-1", "/srv/project").is_err());
        let mut malformed_evidence = raw.clone();
        malformed_evidence["features"]["sharedTodos"]["status"] = json!("unverified");
        malformed_evidence["features"]["sharedTodos"]["evidence"] = json!(true);
        assert!(validate_capabilities(&malformed_evidence, "execution-1", "pi", "session-1", "/srv/project").is_err());
        let mut malformed_source = raw.clone();
        malformed_source["providerRuntime"]["versionSource"] = json!(false);
        assert!(validate_capabilities(&malformed_source, "execution-1", "pi", "session-1", "/srv/project").is_err());
        let mut unsafe_generation = raw.clone();
        unsafe_generation["configGeneration"] = json!(9_007_199_254_740_992u64);
        assert!(validate_capabilities(&unsafe_generation, "execution-1", "pi", "session-1", "/srv/project").is_err());
        let mut too_large = raw;
        too_large["features"]["sharedTodos"]["reason"] = json!("r".repeat(241));
        assert!(validate_capabilities(&too_large, "execution-1", "pi", "session-1", "/srv/project").is_err());
    }
    #[test]
    fn restored_capabilities_are_stale_and_invalid_optional_data_is_discarded() {
        let report = validate_capabilities(&capability_fixture(), "execution-1", "pi", "session-1", "/srv/project").unwrap();
        let mut snapshot = capability_snapshot(report);
        assert!(mark_capabilities_stale(&mut snapshot));
        assert_eq!(snapshot.capabilities.as_ref().unwrap().freshness, "stale");
        assert!(!mark_capabilities_stale(&mut snapshot), "stale transitions are idempotent");
        let header = serde_json::to_value(snapshot.history_header()).unwrap();
        assert_eq!(header["capabilities"]["freshness"], "stale");
        assert_eq!(header["transcript"], json!([]));

        let mut corrupted = capability_fixture();
        corrupted["freshness"] = json!("current");
        corrupted["features"]["sharedTodos"]["status"] = json!("invented");
        let capability: CapabilityReport = serde_json::from_value(corrupted).unwrap();
        let mut snapshot = capability_snapshot(capability);
        restore_capabilities(&mut snapshot);
        assert!(snapshot.capabilities.is_none(), "invalid optional capability data must not break conversation restoration");

        let mut missing = serde_json::to_value(capability_snapshot(
            validate_capabilities(&capability_fixture(), "execution-1", "pi", "session-1", "/srv/project").unwrap(),
        )).unwrap();
        missing["capabilities"] = json!({"schemaVersion":1,"broken":true});
        let restored: Snapshot = serde_json::from_value(missing).unwrap();
        assert!(restored.capabilities.is_none(), "malformed optional metadata does not reject the whole snapshot");
    }
    #[test]
    fn capability_order_uses_generation_and_worker_event_cursor_not_remote_clocks() {
        let base = validate_capabilities(&capability_fixture(), "execution-1", "pi", "session-1", "/srv/project").unwrap();
        let mut old_generation = base.clone(); old_generation.config_generation = 1;
        assert!(capability_is_older(Some(&base), &old_generation, 8, 12));
        let mut later_generation = base.clone(); later_generation.config_generation = 3;
        later_generation.observed_at = 1;
        assert!(!capability_is_older(Some(&base), &later_generation, 8, 12));
        assert!(capability_is_older(Some(&base), &later_generation, 13, 12));
    }
    #[test]
    fn capability_freshness_requires_catch_up_and_no_pending_settings_or_history() {
        assert_eq!(capability_observation_freshness(true, true, false, false, false), "current");
        for (fresh, live, catching_up, config, history) in [
            (false, true, false, false, false), (true, false, false, false, false),
            (true, true, true, false, false), (true, true, false, true, false),
            (true, true, false, false, true),
        ] { assert_eq!(capability_observation_freshness(fresh, live, catching_up, config, history), "stale"); }
    }
    #[test]
    fn config_acknowledgements_cannot_refresh_old_generation_capability_evidence() {
        let report = validate_capabilities(&capability_fixture(), "execution-1", "pi", "session-1", "/srv/project").unwrap();
        let mut snapshot = capability_snapshot(report);
        snapshot.config_options = vec![json!({"id":"model","type":"select","currentValue":"a"})];
        let (reply, _receive) = oneshot::channel();
        let pending = PendingConfig {
            id: "model".into(), value: json!("b"), previous_capabilities: snapshot.capabilities.clone(),
            previous_config: effective_config_key(&snapshot.config_options), previous_capability_cursor: 12, reply,
        };
        mark_capabilities_stale(&mut snapshot);
        assert!(restore_rejected_capability_report(&mut snapshot, &pending, 12), "a rejected unchanged setting may restore its previously current report");
        mark_capabilities_stale(&mut snapshot);
        snapshot.config_options[0]["currentValue"] = json!("b");
        assert!(!restore_rejected_capability_report(&mut snapshot, &pending, 12));
        assert!(!confirm_config_capability_report(&mut snapshot, &pending, 12));
        assert!(!confirm_config_capability_report(&mut snapshot, &pending, 13), "a newer event cursor alone is not new-model evidence");
        snapshot.capabilities.as_mut().unwrap().config_generation += 1;
        assert!(confirm_config_capability_report(&mut snapshot, &pending, 13));
        assert_eq!(snapshot.capabilities.as_ref().unwrap().freshness, "current");
        assert_eq!(effective_config_key(&[json!({"id":"b","type":"select","currentValue":1}),json!({"id":"a","type":"select","currentValue":2})]),
            effective_config_key(&[json!({"id":"a","type":"select","currentValue":2}),json!({"id":"b","type":"select","currentValue":1})]));
        assert!(invalidate_for_provider_session(&mut snapshot, Some("forked-session")));
    }
    #[test]
    fn only_direct_gemini_load_session_advertisement_fills_missing_resume_metadata() {
        assert!(provider_resumable("gemini", None, true, "gemini-session"));
        assert!(!provider_resumable("gemini", None, false, "gemini-session"));
        assert!(!provider_resumable("pi", None, true, "pi-session"));
        assert!(!provider_resumable("gemini", Some(false), true, "gemini-session"));
        assert!(provider_resumable("pi", Some(true), false, "pi-session"));
    }
    #[test]
    fn todo_snapshots_reject_stale_revisions_invalid_status_and_duplicate_ids() {
        let valid=json!({"protocolVersion":3,"revision":7,"activeId":"task-2","toolAvailable":true,"available":true,"items":[{"id":"task-1","title":"Read project files","status":"completed","createdBy":"agent","updatedBy":"agent","startedAt":100,"completedAt":12000,"durationMs":11900},{"id":"task-2","title":"Run checks","status":"pending","createdBy":"agent","updatedBy":"agent","startedAt":13000,"detail":"Running focused checks"}]});
        assert_eq!(validate_todos(&valid).unwrap(),valid);
        assert!(validate_todos(&json!({"protocolVersion":3,"revision":9_007_199_254_740_992u64,"toolAvailable":false,"available":true,"items":[]})).is_err());
        assert!(validate_todos(&json!({"protocolVersion":3,"revision":1,"toolAvailable":false,"available":true,"items":[{"id":"same","title":"A","status":"in_progress","createdBy":"user","updatedBy":"user"}]})).is_err());
        let duplicate=json!({"protocolVersion":3,"revision":1,"toolAvailable":false,"available":true,"items":[{"id":"same","title":"A","status":"pending","createdBy":"user","updatedBy":"user"},{"id":"same","title":"B","status":"pending","createdBy":"agent","updatedBy":"agent"}]});
        assert!(validate_todos(&duplicate).is_err());
        assert!(validate_todos(&json!({"protocolVersion":3,"revision":1,"activeId":"task-1","toolAvailable":false,"available":true,"items":[{"id":"task-1","title":"Finished","status":"completed","createdBy":"agent","updatedBy":"agent"}]})).is_err());
    }
    fn todo_fixture(revision: u64) -> Value {
        json!({"protocolVersion":3,"revision":revision,"activeId":"task-1","toolAvailable":true,"available":true,
            "items":[{"id":"task-1","title":"Keep the shared list","status":"pending","createdBy":"agent","updatedBy":"agent","startedAt":10,"detail":"Checking restore."}]})
    }
    #[test]
    fn todo_revision_equality_separates_tasks_from_availability_and_deduplicates_updates() {
        let mut snapshot = capability_snapshot(validate_capabilities(&capability_fixture(), "execution-1", "pi", "session-1", "/srv/project").unwrap());
        let original = todo_fixture(7);
        assert!(update_todos(&mut snapshot, Some(&original), TodoObservation::Live));
        assert!(!update_todos(&mut snapshot, Some(&original), TodoObservation::Live));
        let mut readiness = original.clone(); readiness["toolAvailable"] = json!(false);
        assert!(update_todos(&mut snapshot, Some(&readiness), TodoObservation::Live));
        assert_eq!(todo_task_state(snapshot.todos.as_ref().unwrap()), todo_task_state(&original));
        let mut conflict = original.clone(); conflict["items"][0]["title"] = json!("Divergent task at the same revision");
        assert!(update_todos(&mut snapshot, Some(&conflict), TodoObservation::Live));
        assert_eq!(snapshot.todos, Some(readiness));
        assert_eq!(snapshot.todo_sync.as_ref().unwrap().state, "conflict");
        assert!(!update_todos(&mut snapshot, Some(&conflict), TodoObservation::Live));
        assert!(!update_todos(&mut snapshot, Some(&todo_fixture(6)), TodoObservation::Replay));
        assert!(update_todos(&mut snapshot, Some(&original), TodoObservation::CatchUp));
        assert_eq!(snapshot.todo_sync.as_ref().unwrap().state, "current");
    }
    #[test]
    fn authoritative_lower_todo_revision_conflicts_without_rolling_back_the_saved_list() {
        let mut snapshot = capability_snapshot(validate_capabilities(&capability_fixture(), "execution-1", "pi", "session-1", "/srv/project").unwrap());
        let original = todo_fixture(7);
        update_todos(&mut snapshot, Some(&original), TodoObservation::Live);
        assert!(!update_todos(&mut snapshot, Some(&todo_fixture(0)), TodoObservation::Replay));
        assert_eq!(snapshot.todo_sync.as_ref().unwrap().state, "current");
        assert!(update_todos(&mut snapshot, Some(&todo_fixture(0)), TodoObservation::CatchUp));
        assert_eq!(snapshot.todos, Some(original.clone()));
        assert_eq!(snapshot.todo_sync.as_ref().unwrap().reason.as_deref(), Some(TODO_CONFLICT_REASON));
        assert!(!update_todos(&mut snapshot, None, TodoObservation::CatchUp), "an absent report cannot clear a known conflict");
        assert!(!update_todos(&mut snapshot, Some(&original), TodoObservation::Replay), "replay alone cannot claim catch-up completed");
        assert!(update_todos(&mut snapshot, Some(&todo_fixture(8)), TodoObservation::Live));
        assert_eq!(snapshot.todo_sync.as_ref().unwrap().state, "current");
    }
    #[test]
    fn invalid_todo_metadata_is_nonfatal_and_offline_state_preserves_service_facts_and_turns() {
        let mut snapshot = capability_snapshot(validate_capabilities(&capability_fixture(), "execution-1", "pi", "session-1", "/srv/project").unwrap());
        snapshot.state = "inputRequired".into(); snapshot.turn_active = true;
        snapshot.pending_permission = Some(json!({"requestId":"approval","title":"Run checks"}));
        let original = todo_fixture(7);
        update_todos(&mut snapshot, Some(&original), TodoObservation::Live);
        assert!(mark_todos_stale(&mut snapshot));
        assert_eq!(snapshot.todos, Some(original.clone()), "disconnect observation cannot rewrite service/readiness flags");
        let mut invalid = original.clone(); invalid["items"][0]["status"] = json!("in_progress");
        assert!(update_todos(&mut snapshot, Some(&invalid), TodoObservation::Live));
        assert_eq!(snapshot.todo_sync.as_ref().unwrap().state, "unavailable");
        assert!(!update_todos(&mut snapshot, Some(&invalid), TodoObservation::Live));
        assert_eq!(snapshot.todos, Some(original));
        assert_eq!(snapshot.state, "inputRequired");
        assert!(snapshot.turn_active);
        assert_eq!(snapshot.pending_permission.as_ref().unwrap()["requestId"], "approval");
        let mut complete = todo_fixture(8); complete.as_object_mut().unwrap().remove("activeId"); complete["items"][0]["status"] = json!("completed");
        update_todos(&mut snapshot, Some(&complete), TodoObservation::Live);
        assert!(snapshot.turn_active, "a finished checklist is not a finished turn");
        assert_eq!(snapshot.state, "inputRequired");
        restore_todos(&mut snapshot);
        assert_eq!(snapshot.todo_sync.as_ref().unwrap().state, "stale");
        assert_eq!(snapshot.todos, Some(complete));
    }
    #[test]
    fn request_ids_do_not_reuse_prompt_receipts_after_reattachment() {
        let first = next_request_id();
        let remote_maximum = first.saturating_add(1000);
        IDS.fetch_max(remote_maximum,Ordering::SeqCst);
        assert!(next_request_id() > remote_maximum);
        let a = next_request_id(); let b = next_request_id(); assert!(b > a);
    }
    #[cfg(unix)]
    #[test]
    #[ignore = "requires an X display and the existing localhost SSH test key; uses a temporary ACP test peer, not a model"]
    fn native_continuity_discovers_and_replays_another_clients_worker_over_verified_ssh() {
        use tauri::Manager;
        let mut context = tauri::generate_context!();
        context.config_mut().identifier = format!("dev.still.continuity-test-{}", agent_store::timestamp());
        context.config_mut().app.windows.clear();
        let app = tauri::Builder::default().any_thread().manage(AppState::new()).build(context).unwrap();
        let handle = app.handle().clone();
        let storage = handle.path().app_data_dir().unwrap();
        tauri::async_runtime::block_on(async {
            let state = app.state::<AppState>();
            let home = std::env::var("HOME").unwrap();
            let secret = std::fs::read_to_string(format!("{home}/.ssh/still_poc_test")).unwrap();
            let id = format!("native-continuity-{}", agent_store::timestamp());
            let project = std::env::temp_dir().join(format!("still-continuity-project-{id}"));
            std::fs::create_dir_all(&project).unwrap();
            let peer = project.join("peer.mjs");
            std::fs::write(&peer, r#"#!/usr/bin/env node
import readline from 'node:readline';
const send=m=>process.stdout.write(JSON.stringify(m)+'\n');
readline.createInterface({input:process.stdin}).on('line',line=>{const m=JSON.parse(line);
if(m.method==='initialize')send({jsonrpc:'2.0',id:m.id,result:{protocolVersion:1,agentInfo:{name:'Continuity test peer'}}});
else if(['session/new','session/load'].includes(m.method))send({jsonrpc:'2.0',id:m.id,result:{sessionId:'same-provider-session',configOptions:[]}});
else if(m.method==='session/prompt'){const racing=m.params.prompt[0].text==='closing-race';send({jsonrpc:'2.0',method:'session/update',params:{sessionId:'same-provider-session',update:{sessionUpdate:'agent_message_chunk',content:{type:'text',text:racing?'Output during rejected shutdown':'Native shared output'}}}});const finish=()=>send({jsonrpc:'2.0',id:m.id,result:{stopReason:'end_turn'}});if(racing)setTimeout(finish,1000);else finish();}
});
"#).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&peer, std::fs::Permissions::from_mode(0o700)).unwrap();
            let connected = crate::commands::still_connect(handle.clone(), state.clone(), crate::core::SshConnectArgs {
                host:"127.0.0.1".into(),port:22,username:std::env::var("USER").unwrap(),auth_kind:"privateKey".into(),secret:Some(secret),remember:Some(false),
                tmux_session:Some("unused-continuity-test".into()),working_directory:None,ssh_only:Some(true),cols:None,rows:None,client_id:Some(id.clone()),
            }).await.unwrap();
            tokio::time::timeout(Duration::from_secs(20), async {
                loop { if state.sessions.lock().await.get(&connected.session_id).unwrap().lock().await.status == SessionStatus::Live { break }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }).await.unwrap();
            let host = json!(["127.0.0.1",22,std::env::var("USER").unwrap()]).to_string();
            let custom = CustomAgent { id:"custom-continuity-test".into(),host_key:host,name:"Continuity test peer".into(),executable:peer.to_string_lossy().into(),args:vec![],transport:"acp-v1".into() };
            let start = still_agent_start(handle.clone(),state.clone(),StartArgs {
                native_session_id:connected.session_id.clone(),local_session_id:id.clone(),agent_id:custom.id.clone(),cwd:Some(project.to_string_lossy().into()),executable:None,
                resume_session_id:None,conversation_id:Some(id.clone()),custom_agent:Some(custom),parent_conversation_id:None,subagent_agents:None,
            }).await.unwrap();
            tokio::time::timeout(Duration::from_secs(20),async {
                loop { let snapshot=still_agent_snapshot(IdArgs{execution_id:start.execution_id.clone()}).await.unwrap();
                    if snapshot.state=="working" && snapshot.continuity { break }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }).await.unwrap();
            let (remote,payload)=persistent_command(&start.execution_id,&id,project.to_str().unwrap(),"custom-continuity-test","",false,0,None,None,None,None,None).unwrap();
            let mut other=ssh_worker::open_agent_exec(&connected.session_id,&remote).await.unwrap();
            let mut buffer=bootstrap_remote(&mut other,&payload).await.unwrap();
            send(&other,&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).await.unwrap();
            send(&other,&json!({"jsonrpc":"2.0","id":3,"method":"session/new","params":{}})).await.unwrap();
            let receive_until = |buffer: &mut Vec<u8>, wanted: &str| -> bool {
                String::from_utf8_lossy(buffer).contains(wanted)
            };
            tokio::time::timeout(Duration::from_secs(10),async {
                while !receive_until(&mut buffer,"_still/caught_up") {
                    if let Some(ChannelMsg::Data{data})=other.wait().await {buffer.extend_from_slice(&data)}
                }
            }).await.unwrap();
            send(&other,&json!({"jsonrpc":"2.0","id":101,"method":"session/prompt","params":{"sessionId":"same-provider-session","prompt":[{"type":"text","text":"Message from the other device"}],"_meta":{"messageId":"other-device-message","expectedConfigGeneration":0}}})).await.unwrap();
            tokio::time::timeout(Duration::from_secs(10),async {
                loop { let snapshot=still_agent_snapshot(IdArgs{execution_id:start.execution_id.clone()}).await.unwrap();
                    if snapshot.state=="complete" && snapshot.transcript.iter().any(|event| event.text.as_deref()==Some("Native shared output")) {
                        assert_eq!(snapshot.agent_session_id.as_deref(),Some("same-provider-session"));
                        assert!(snapshot.transcript.iter().any(|event| event.message_id.as_deref()==Some("other-device-message")&&event.text.as_deref()==Some("Message from the other device")));break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }).await.unwrap();
            let library=still_agent_remote_library(handle.clone(),state.clone(),RemoteLibraryArgs{native_session_id:connected.session_id.clone(),after:None}).await.unwrap();
            assert!(library["rows"].as_array().unwrap().iter().any(|row|row["conversationId"]==id));
            still_agent_send(SendArgs{execution_id:start.execution_id.clone(),message:"Reply from native client".into(),message_id:Some("native-message".into()),source:None,config:Vec::new()}).await.unwrap();
            tokio::time::timeout(Duration::from_secs(10),async {
                while !receive_until(&mut buffer,"native-message") {
                    if let Some(ChannelMsg::Data{data})=other.wait().await {buffer.extend_from_slice(&data)}
                }
            }).await.unwrap();
            tokio::time::timeout(Duration::from_secs(10),async {
                while still_agent_snapshot(IdArgs{execution_id:start.execution_id.clone()}).await.unwrap().turn_active {tokio::time::sleep(Duration::from_millis(50)).await}
            }).await.unwrap();
            // Queue a local close while preventing its reader from observing the
            // other client's newly accepted turn. This is the real close/send race,
            // not a forced provider restart or an optimistic local busy flag.
            tokio::time::sleep(Duration::from_millis(100)).await;
            let native_row = find_thread(&start.execution_id).await.unwrap();
            let thread = native_row.lock().await;
            let (reply, response) = oneshot::channel();
            thread.close.send(reply).unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            send(&other,&json!({"jsonrpc":"2.0","id":102,"method":"session/prompt","params":{"sessionId":"same-provider-session","prompt":[{"type":"text","text":"closing-race"}],"_meta":{"messageId":"closing-race-message","expectedConfigGeneration":0}}})).await.unwrap();
            tokio::time::timeout(Duration::from_secs(10),async {
                while !receive_until(&mut buffer,"closing-race-message") {
                    if let Some(ChannelMsg::Data{data})=other.wait().await {buffer.extend_from_slice(&data)}
                }
            }).await.unwrap();
            drop(thread);
            let rejected = tokio::time::timeout(Duration::from_secs(10),response).await.unwrap().unwrap().unwrap_err();
            assert!(rejected.contains("busy"), "shutdown must not close the other client's turn: {rejected}");
            tokio::time::timeout(Duration::from_secs(10),async {
                loop {
                    let snapshot = still_agent_snapshot(IdArgs{execution_id:start.execution_id.clone()}).await.unwrap();
                    if !snapshot.turn_active && snapshot.transcript.iter().any(|event| event.text.as_deref()==Some("Output during rejected shutdown")) {
                        assert!(snapshot.transcript.iter().any(|event| event.message_id.as_deref()==Some("closing-race-message")));
                        assert_eq!(snapshot.agent_session_id.as_deref(),Some("same-provider-session"));
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }).await.unwrap();
            let _=other.eof().await;let _=other.close().await;
            still_agent_close(IdArgs{execution_id:start.execution_id.clone()}).await.unwrap();
            crate::commands::still_disconnect(state.clone(),crate::commands::IdArgs{session_id:connected.session_id}).await.unwrap();
            // This directory was created by this test and contains only its peer.
            std::fs::remove_dir_all(project).unwrap();
        });
        std::fs::remove_dir_all(storage).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires localhost SSH fixture and installed Pi/Claude/Codex/OpenCode; performs no model prompts"]
    async fn native_catalogs_initialise_over_verified_ssh_without_tmux() {
        use crate::{core, hostkeys};
        let root = std::path::PathBuf::from("/tmp/opencode")
            .join(format!("still-agent-catalog-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        unsafe {
            std::env::set_var("STILL_KNOWN_HOSTS", root.join("known-hosts.json"));
        }
        let (_, public, _) = ssh_worker::probe_host_key("127.0.0.1", 22).await.unwrap();
        hostkeys::store_trusted("127.0.0.1", 22, public.trim()).unwrap();
        let home = std::env::var("HOME").unwrap();
        let secret = std::fs::read_to_string(format!("{home}/.ssh/still_poc_test")).unwrap();
        let config = core::SshConfig {
            host: "127.0.0.1".into(),
            port: 22,
            username: std::env::var("USER").unwrap(),
            tmux_session: "still-unused-agent-test".into(),
            ssh_only: true,
            working_directory: None,
            cols: 80,
            rows: 24,
        };
        let (events, mut receiver) = mpsc::unbounded_channel();
        let (_input, input_rx) = mpsc::unbounded_channel();
        let (_resize, resize_rx) = mpsc::unbounded_channel();
        let (shutdown, shutdown_rx) = oneshot::channel();
        let worker = tokio::spawn(ssh_worker::run_session(
            "native-catalog-fixture".into(),
            config,
            None,
            Some(secret),
            events,
            input_rx,
            resize_rx,
            shutdown_rx,
        ));
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match receiver.recv().await.unwrap() {
                    core::SessionEvent::Status {
                        status: core::SessionStatus::Live,
                    } => break,
                    core::SessionEvent::Error { error } => {
                        panic!("SSH fixture failed: {}", error.message)
                    }
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        let cwd = remote_cwd("native-catalog-fixture", root.to_str().unwrap())
            .await
            .unwrap();
        let commands = root.join(".opencode/commands/team");
        let skills = root.join(".opencode/skills/still-check");
        std::fs::create_dir_all(&commands).unwrap();
        std::fs::create_dir_all(&skills).unwrap();
        std::fs::write(commands.join("review.md"), "---\ndescription: Still catalog fixture\n---\nReview $ARGUMENTS.").unwrap();
        std::fs::write(skills.join("SKILL.md"), "---\nname: Still Check\ndescription: Verify the preflight inventory\n---\nInspect the fixture.").unwrap();
        let catalog = still_agent_catalog(CatalogArgs { native_session_id:"native-catalog-fixture".into(),agent_id:"opencode".into(),cwd:cwd.clone(),executable:None }).await.unwrap();
        let entries = catalog["commands"].as_array().unwrap();
        assert!(entries.iter().any(|command| command["name"] == "team/review"));
        assert!(entries.iter().any(|command| command["name"] == "skill:still-check"));
        for id in ["pi", "claude", "codex", "opencode"] {
            let command = login_command(&format!(
                "cd -- {} || exit 73; exec env STILL_AGENT_DRIVER={} STILL_AGENT_EXECUTABLE={} node --input-type=module -e {}",
                quote(&cwd),
                quote(id),
                quote(id),
                quote(include_str!("../agent-host/bridge.mjs"))
            ));
            let mut channel = ssh_worker::open_agent_exec("native-catalog-fixture", &command)
                .await
                .unwrap();
            send(&channel, &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}})).await.unwrap();
            send(&channel, &json!({"jsonrpc":"2.0","id":3,"method":"session/new","params":{"cwd":cwd,"mcpServers":[]}})).await.unwrap();
            let mut bytes = Vec::new();
            let result = tokio::time::timeout(Duration::from_secs(45), async {
                while let Some(message) = channel.wait().await {
                    match message {
                        ChannelMsg::Data { data } => {
                            bytes.extend_from_slice(&data);
                            assert!(bytes.len() <= FRAME_LIMIT);
                            while let Some(end) = bytes.iter().position(|byte| *byte == b'\n') {
                                let line = bytes.drain(..=end).collect::<Vec<_>>();
                                let frame: Value = serde_json::from_slice(&line)
                                    .expect("real native SSH stdout must be JSONL");
                                if frame.get("id").and_then(Value::as_u64) == Some(3) {
                                    return frame;
                                }
                            }
                        }
                        ChannelMsg::Eof | ChannelMsg::Close => {
                            panic!("{id} exited before returning its catalog")
                        }
                        _ => {}
                    }
                }
                panic!("{id} stream closed during initialization")
            })
            .await
            .unwrap();
            let _ = channel.eof().await;
            let _ = channel.close().await;
            assert!(result.get("error").is_none(), "{id}: {}", result);
            assert!(
                result
                    .pointer("/result/sessionId")
                    .and_then(Value::as_str)
                    .is_some()
            );
            assert!(
                !result
                    .pointer("/result/configOptions")
                    .and_then(Value::as_array)
                    .unwrap()
                    .is_empty()
            );
        }
        let _ = shutdown.send(());
        tokio::time::timeout(Duration::from_secs(5), worker)
            .await
            .unwrap()
            .unwrap();
    }
    #[test]
    fn streaming_history_keeps_messages_not_thousands_of_token_frames() {
        let mut history = vec![Event::new("userMessage")];
        for sequence in 1..=2000 {
            let mut event = Event::new("assistantChunk");
            event.sequence = sequence;
            event.text = Some("x".into());
            append_history(&mut history, event);
        }
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].sequence, 1);
        assert_eq!(history[1].text.as_ref().unwrap().len(), 2000);
        append_history(&mut history, Event::new("toolStart"));
        append_history(&mut history, Event::new("assistantChunk"));
        assert_eq!(history.len(), 4);
    }
    #[test]
    fn output_windows_bound_bytes_and_endless_chunks_without_changing_original_events() {
        let mut history = Vec::new();
        for sequence in 1..=1500 {
            let mut event = Event::new("assistantChunk");
            event.sequence = sequence; event.text = Some("x".repeat(4096));
            append_history(&mut history, event);
        }
        assert!(history.len() <= HISTORY_LIMIT);
        assert!(agent_history::json_size(&history) <= agent_history::PAGE_BYTES + HISTORY_LIMIT + 2);
        assert!(history.iter().all(|event| event.text.as_ref().unwrap().len() <= agent_history::EVENT_BYTES / 2));
        assert_eq!(history.last().unwrap().end_sequence, Some(1500));
        let mut original = Event::new("toolUpdate");
        original.raw_output = Some(json!({"output":"x".repeat(2_000_000)}));
        let preview = display_event(&original);
        assert_eq!(original.raw_output.as_ref().unwrap()["output"].as_str().unwrap().len(), 2_000_000);
        assert_eq!(preview.preview_truncated, Some(true));
        assert!(agent_history::json_size(&preview) <= agent_history::EVENT_BYTES);
        let mut configuration = Event::new("configOptions");
        configuration.config_options = Some(vec![json!({"id":"model","description":"x".repeat(100_000)})]);
        assert_eq!(serde_json::to_value(display_event(&configuration)).unwrap(), serde_json::to_value(configuration).unwrap());
    }
    #[test]
    fn acknowledged_revert_clears_trimmed_and_resumed_snapshots_at_the_requested_boundary() {
        let event = |value| serde_json::from_value::<Event>(value).unwrap();
        let mut full = vec![
            event(json!({"sequence":1,"attemptId":"old","type":"userMessage","messageId":"first","text":"Keep"})),
            event(json!({"sequence":2,"attemptId":"old","type":"assistantChunk","text":"Kept reply"})),
            event(json!({"sequence":3,"attemptId":"old","type":"userMessage","messageId":"second","text":"Revert"})),
            event(json!({"sequence":4,"attemptId":"old","type":"assistantChunk","text":"Removed reply"})),
        ];
        apply_history_event(&mut full, &event(json!({"sequence":5,"attemptId":"old","type":"messageCheckpoint","messageId":"second","checkpoint":{"provider":"codex","turnId":"turn-two"}})));
        assert_eq!(full[2].checkpoint.as_ref().unwrap()["turnId"], "turn-two");
        let boundary = event(json!({"sequence":6,"attemptId":"old","type":"historyReverted","messageId":"second","checkpoint":{"sequence":3,"attemptId":"old"}}));
        let mut trimmed = full[3..].to_vec();
        apply_history_event(&mut trimmed, &boundary);
        assert!(trimmed.is_empty());
        apply_history_event(&mut full, &boundary);
        assert_eq!(full.len(), 2);
        assert_eq!(full[0].message_id.as_deref(), Some("first"));
        let mut resumed = vec![event(json!({"sequence":1,"attemptId":"new","type":"assistantChunk","text":"Later process output"}))];
        let resumed_boundary = event(json!({"sequence":3,"attemptId":"new","type":"historyReverted","messageId":"second","checkpoint":{"sequence":3,"attemptId":"old"}}));
        apply_history_event(&mut resumed, &resumed_boundary);
        assert!(resumed.is_empty());
    }
    #[test]
    fn legacy_controls_only_fill_missing_categories() {
        let result = json!({"modes":{"currentModeId":"ask","availableModes":[{"id":"ask","name":"Ask"},{"id":"code","name":"Code"}]},"models":{"currentModelId":"a","availableModels":[{"modelId":"a","name":"Model A"}]}});
        let mut options = vec![
            json!({"id":"modern-model","category":"model","type":"select","currentValue":"x","options":[{"value":"x","name":"X"}]}),
        ];
        add_legacy_config(&mut options, &result);
        assert_eq!(options.len(), 2);
        assert_eq!(options[1]["id"], "still:mode");
        assert!(config_value_is_advertised(
            &json!(options),
            "still:mode",
            &json!("code")
        ));
        assert!(!config_value_is_advertised(
            &json!(options),
            "still:mode",
            &json!("unsafe")
        ));
    }
    #[test]
    fn executable_overrides_are_literal_absolute_paths() {
        let def = definition("pi").unwrap();
        assert_eq!(executable(&def, None).unwrap(), "pi");
        assert!(executable(&def, Some("npx pi-acp")).is_err());
        assert!(executable(&def, Some("/path\nwith/control")).is_err());
        assert_eq!(
            executable(&def, Some("/home/user/custom bin/pi-acp")).unwrap(),
            "/home/user/custom bin/pi-acp"
        );
    }
    #[test]
    fn directory_script_preserves_home_expansion_and_quotes_input() {
        assert!(
            directory_script("~/project a")
                .unwrap()
                .contains("\"$HOME\"/'project a'")
        );
        assert!(directory_script("~").unwrap().contains("cd -- \"$HOME\""));
        assert!(
            directory_script("/srv/a'$(touch pwned)")
                .unwrap()
                .contains("'\\''")
        );
        assert!(directory_script("/srv/a\nb").is_err());
        assert!(login_command("printf ok").contains("-lc"));
    }
    #[test]
    fn model_config_is_detected_only_from_agent_advertisement() {
        let options = json!([{"id":"reasoning","category":"thought_level","type":"select"},{"id":"model","category":"model","type":"select"}]);
        let advertised = options.as_array().unwrap();
        assert_eq!(
            advertised
                .iter()
                .find(
                    |option| option.get("category").and_then(Value::as_str) == Some("model")
                        && option.get("type").and_then(Value::as_str) == Some("select")
                )
                .and_then(|option| option.get("id"))
                .and_then(Value::as_str),
            Some("model")
        );
        let none = json!([]);
        assert_eq!(
            none.as_array()
                .unwrap()
                .iter()
                .find(|option| option.get("category").and_then(Value::as_str) == Some("model")),
            None
        );
    }
    #[test]
    fn config_values_must_be_offered_by_agent() {
        let options = json!([{"id":"model","type":"select","options":[{"value":"a"},{"name":"group","options":[{"value":"b"}]}]}]);
        assert!(config_value_is_advertised(&options, "model", &json!("a")));
        assert!(config_value_is_advertised(&options, "model", &json!("b")));
        assert!(!config_value_is_advertised(
            &options,
            "model",
            &json!("evil")
        ));
    }
}
fn config_value_is_advertised(options: &Value, id: &str, value: &Value) -> bool {
    options
        .as_array()
        .and_then(|options| {
            options
                .iter()
                .find(|option| option.get("id").and_then(Value::as_str) == Some(id))
        })
        .is_some_and(|option| {
            option.get("type").and_then(Value::as_str) == Some("boolean") && value.is_boolean()
                || option.get("type").and_then(Value::as_str) == Some("select")
                    && option
                        .get("options")
                        .and_then(Value::as_array)
                        .is_some_and(|values| {
                            values.iter().any(|entry| {
                                entry.get("value") == Some(value)
                                    || entry.get("options").and_then(Value::as_array).is_some_and(
                                        |nested| {
                                            nested
                                                .iter()
                                                .any(|item| item.get("value") == Some(value))
                                        },
                                    )
                            })
                        })
        })
}
