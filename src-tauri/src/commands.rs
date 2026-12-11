//! Still production IPC surface.
//!
//! Renderer contract (frontend/src/lib/session.ts):
//! - `still_connect(args)` -> { sessionId, status }  (spawns worker; streams events)
//! - `still_connect_local(args)` / `still_start_local({sessionId})` (ConPTY)
//! - `still_write({sessionId, data: number[]})`      (xterm.js onData -> PTY)
//! - `still_resize({sessionId, cols, rows})`
//! - `still_disconnect({sessionId})`                 (aborts worker; tmux lives on)
//! - `still_status({sessionId})`
//! - `still_forget_secret({host,port,username})`
//! - events: `still://session-event/<sessionId>` { type, ... }
//!
//! Secrets: password/key arrive per-call; if `remember:true` they are written
//! to the OS keyring under connectionKey(). They are NEVER returned to the
//! renderer and never written anywhere else.
//!
//! Disconnect drops the SSH channel (remote tmux stays alive), or stops the
//! app-owned local shell. Reconnect starts a fresh local process.

use crate::core::{LiveSession, SessionEvent, SessionStatus, SshConfig, SshConnectArgs, StillError};
use crate::credential_store::{Entry, Error as CredentialError};
use crate::diag;
use crate::hostkeys;
use crate::ssh_worker;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, State};
use tokio::sync::mpsc;

const LOCAL_PREFIX: &str = "local-pty:";

pub struct AppState {
    pub sessions: crate::core::SessionMap,
    ping_count: std::sync::atomic::AtomicU64,
}

impl AppState {
    pub fn record_ping(&self) -> u64 {
        self.ping_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1
    }

    pub fn new() -> Self {
        Self {
            sessions: crate::core::new_session_map(),
            ping_count: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectResult {
    pub session_id: String,
    pub status: SessionStatus,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteArgs {
    pub session_id: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResizeArgs {
    pub session_id: String,
    pub cols: u32,
    pub rows: u32,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdArgs {
    pub session_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForgetArgs {
    pub host: String,
    pub port: u16,
    pub username: String,
}

fn entry_name(key: &str, kind: &str) -> String {
    format!("{key}/{kind}")
}

fn read_remembered(key: &str, kind: &str) -> Option<String> {
    Entry::new("dev.still.app", &entry_name(key, kind))
        .ok()
        .and_then(|e| e.get_password().ok())
}

fn key_of(host: &str, port: u16, username: &str) -> String {
    format!("still/ssh/{username}@{host}:{port}")
}

#[tauri::command]
pub async fn still_connect(
    app: AppHandle,
    state: State<'_, AppState>,
    args: SshConnectArgs,
) -> Result<ConnectResult, StillError> {
    // DIAG-ONLY: native command entry. `client_id` doubles as the local
    // session id for correlation (no secrets logged — ids + stages only).
    let diag_local = args
        .client_id
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_default();
    let t0 = std::time::Instant::now();
    diag::record("rust", "STILL_CONNECT_ENTERED", &diag_local, "", true, "", "", None);
    let res = still_connect_inner(app, state, args, diag_local.clone()).await;
    match &res {
        Ok(ok) => diag::ok_elapsed(
            "rust",
            "STILL_CONNECT_EXITED_OK",
            &diag_local,
            &ok.session_id,
            t0.elapsed().as_millis(),
        ),
        Err(e) => diag::record(
            "rust",
            "STILL_CONNECT_EXITED_ERR",
            &diag_local,
            "",
            false,
            &e.code,
            &e.message,
            Some(t0.elapsed().as_millis()),
        ),
    }
    res
}

async fn still_connect_inner(
    app: AppHandle,
    state: State<'_, AppState>,
    args: SshConnectArgs,
    diag_local: String,
) -> Result<ConnectResult, StillError> {
    let cfg = args.validate()?;
    if args.client_id.as_deref().is_some_and(|id| id.starts_with(LOCAL_PREFIX)) {
        return Err(StillError::invalid(
            "clientId", "This session ID is reserved for local terminals.",
        ));
    }
    // M5: host-key verification happens inside the worker handshake, BEFORE
    // any credential is used. No secret is sent until the endpoint is trusted.
    let key = args.connection_key(&cfg);

    // Resolve secret: explicit per-call secret wins; else OS keyring.
    let (password, private_key): (Option<String>, Option<String>) =
        match args.auth_kind.as_str() {
            "password" => (
                args.secret
                    .clone()
                    .filter(|s| !s.is_empty())
                    .or_else(|| read_remembered(&key, "password")),
                None,
            ),
            "privateKey" => (
                None,
                args.secret
                    .clone()
                    .filter(|s| !s.is_empty())
                    .or_else(|| read_remembered(&key, "key")),
            ),
            _ => (None, None),
        };

    if args.auth_kind == "password"
        && password.as_deref().map(|s| s.is_empty()).unwrap_or(true)
    {
        return Err(StillError::friendly(
            "auth_missing",
            "No password available. Enter a password or tick Remember to reuse a saved one.",
        ));
    }
    if args.auth_kind == "privateKey"
        && private_key
            .as_deref()
            .map(|s| s.is_empty())
            .unwrap_or(true)
    {
        return Err(StillError::friendly(
            "auth_missing",
            "No private key available. Paste an OpenSSH PEM key.",
        ));
    }

    if args.remember.unwrap_or(false) {
        match args.auth_kind.as_str() {
            "password" => {
                if let Some(pw) = password.clone() {
                    if let Ok(e) =
                        Entry::new("dev.still.app", &entry_name(&key, "password"))
                    {
                        let _ = e.set_password(&pw);
                    }
                }
            }
            "privateKey" => {
                if let Some(k) = private_key.clone() {
                    if let Ok(e) =
                        Entry::new("dev.still.app", &entry_name(&key, "key"))
                    {
                        let _ = e.set_password(&k);
                    }
                }
            }
            _ => {}
        }
    }

    let session_id = args
        .client_id
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            format!(
                "{}-{}",
                cfg.tmux_session,
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0)
            )
        });

    // Reconnect path: drop any previous worker under the same id.
    // Signal its owned shutdown first (same legitimate origin as
    // still_disconnect), then abort as the backstop.
    {
        let mut map = state.sessions.lock().await;
        if let Some(old) = map.remove(&session_id) {
            let mut old = old.lock().await;
            if let Some(tx) = old.shutdown_tx.take() {
                let _ = tx.send(());
            }
            old.abort_handle.abort();
        }
    }

    Ok(spawn_session(
        app, &state, session_id, diag_local,
        Worker::Ssh { config: cfg, password, private_key },
    ).await)
}

enum Worker {
    Ssh {
        config: SshConfig,
        password: Option<String>,
        private_key: Option<String>,
    },
    Local(crate::local_pty::LocalOptions),
}

fn require_local_window(window: &tauri::WebviewWindow) -> Result<(), StillError> {
    if cfg!(windows) && window.label() == "main" {
        Ok(())
    } else {
        Err(StillError::friendly(
            "local_unavailable", "Local terminals are available in the Windows desktop workspace.",
        ))
    }
}

#[tauri::command]
pub async fn still_connect_local(
    window: tauri::WebviewWindow,
    app: AppHandle,
    state: State<'_, AppState>,
    args: crate::local_pty::LocalOptions,
) -> Result<ConnectResult, StillError> {
    require_local_window(&window)?;
    let session_id = format!("{LOCAL_PREFIX}{}", uuid::Uuid::new_v4());
    Ok(spawn_session(app, &state, session_id, String::new(), Worker::Local(args)).await)
}

#[tauri::command]
pub async fn still_start_local(
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
    args: IdArgs,
) -> Result<(), StillError> {
    require_local_window(&window)?;
    let live = state.sessions.lock().await.get(&args.session_id).cloned()
        .ok_or_else(|| StillError::friendly("no_session", "Unknown local terminal."))?;
    let start = live.lock().await.start_tx.take()
        .ok_or_else(|| StillError::friendly("local_start", "This local terminal cannot be started again."))?;
    start.send(()).map_err(|_| StillError::friendly("local_start", "The local terminal closed before it started."))
}

async fn spawn_session(
    app: AppHandle,
    state: &AppState,
    session_id: String,
    diag_local: String,
    worker: Worker,
) -> ConnectResult {
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<SessionEvent>();
    let (input_tx, input_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (resize_tx, resize_rx) = mpsc::unbounded_channel::<(u32, u32)>();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

    let (config, start_tx, start_rx) = match &worker {
        Worker::Ssh { config, .. } => (Some(config.clone()), None, None),
        Worker::Local(_) => {
            let (tx, rx) = tokio::sync::oneshot::channel();
            (None, Some(tx), Some(rx))
        }
    };

    let live = Arc::new(tokio::sync::Mutex::new(LiveSession {
        config,
        status: SessionStatus::Connecting,
        last_error: None,
        input_tx: input_tx.clone(),
        resize_tx: resize_tx.clone(),
        abort_handle: tauri::async_runtime::spawn(async {}),
        // Own the sender for the session lifetime: keeps shutdown pending.
        shutdown_tx: Some(shutdown_tx),
        start_tx,
    }));
    // Replace placeholder with the real worker task.
    // DIAG-ONLY: log spawn + trace forwarded session events (type only).
    diag::ok("rust", "WORKER_SPAWNED", &diag_local, &session_id);
    {
        let mut live_guard = live.lock().await;
        live_guard.abort_handle.abort(); // kill no-op placeholder
        let ev = event_tx;
        let live_weak = Arc::downgrade(&live);
        let app_e = app.clone();
        let sid_e = session_id.clone();
        let sid_run = sid_e.clone();
        let diag_local_e = diag_local.clone();
        let handle = tauri::async_runtime::spawn(async move {
            // Forward worker events -> window events + mirror status.
            let forward = async move {
                // Output coalescing: russh delivers TCP-sized Data chunks,
            // often hundreds of tiny events per second during a
            // fullscreen TUI redraw. Emitting one Tauri event per chunk
            // serializes each into JSON (a per-byte number array) and
            // starves the WebView, which then repaints in bursts — the
            // "breaks into lines" tearing. Batch Data events: flush on
            // >=64KB, after 8ms of no more output, or immediately before
            // any non-data event so ordering (final bytes -> Closed or
            // Error status) is preserved. Byte-stream semantics are
            // unchanged: xterm parses arbitrary chunk boundaries.
            //
            // Non-data events (Status/Error/HostKeyPrompt) are ALWAYS
            // forwarded to the renderer after flushing: the registry
            // (connection state), the error panel, and the Trust/Reject
            // dialog all consume the event stream, not Rust-side state.
            const BATCH_WINDOW: std::time::Duration =
                std::time::Duration::from_millis(8);
            const BATCH_MAX: usize = 64 * 1024;
            const BATCH_CAP: usize = 16 * 1024;
            let topic = format!("still://session-event/{sid_e}");
            let mut batch: Vec<u8> = Vec::with_capacity(BATCH_CAP);
            let flush = |batch: &mut Vec<u8>| {
                if !batch.is_empty() {
                    let data = std::mem::replace(batch, Vec::with_capacity(BATCH_CAP));
                    let _ = app_e.emit(&topic, &SessionEvent::Data { data });
                }
            };
                loop {
                    let event = if batch.is_empty() {
                        match event_rx.recv().await {
                            Some(e) => e,
                            None => break,
                        }
                    } else {
                        match tokio::time::timeout(
                            BATCH_WINDOW,
                            event_rx.recv(),
                        )
                        .await
                        {
                            Ok(Some(e)) => e,
                            // Worker gone: flush the tail, then stop.
                            Ok(None) => {
                                flush(&mut batch);
                                break;
                            }
                            // Quiet window elapsed: emit the frame we have.
                            Err(_) => {
                                flush(&mut batch);
                                continue;
                            }
                        }
                    };
                    match event {
                        SessionEvent::Data { data } => {
                            batch.extend_from_slice(&data);
                            if batch.len() >= BATCH_MAX {
                                flush(&mut batch);
                            }
                        }
                        SessionEvent::Status { status } => {
                            flush(&mut batch);
                            let Some(live) = live_weak.upgrade() else { break };
                            live.lock().await.status = status;
                            diag::record(
                                "rust",
                                "EVENT_EMITTED_STATUS",
                                &diag_local_e,
                                &sid_e,
                                true,
                                "",
                                &format!("{status:?}"),
                                None,
                            );
                            let _ = app_e.emit(
                                &topic,
                                &SessionEvent::Status { status },
                            );
                        }
                        SessionEvent::Error { error } => {
                            flush(&mut batch);
                            let Some(live) = live_weak.upgrade() else { break };
                            {
                                let mut live = live.lock().await;
                                if live.config.is_none() { live.status = SessionStatus::Error; }
                                live.last_error = Some(error.clone());
                            }
                            diag::record(
                                "rust",
                                "EVENT_EMITTED_ERROR",
                                &diag_local_e,
                                &sid_e,
                                false,
                                &error.code,
                                &error.message,
                                None,
                            );
                            let _ = app_e.emit(
                                &topic,
                                &SessionEvent::Error { error },
                            );
                        }
                        SessionEvent::HostKeyPrompt { prompt } => {
                            flush(&mut batch);
                            diag::ok(
                                "rust",
                                "EVENT_EMITTED_HOSTKEY_PROMPT",
                                &diag_local_e,
                                &sid_e,
                            );
                            let _ = app_e.emit(
                                &topic,
                                &SessionEvent::HostKeyPrompt { prompt },
                            );
                        }
                    }
                }
                flush(&mut batch);
                diag::ok("rust", "FORWARD_LOOP_ENDED", &diag_local_e, &sid_e);
            };
            let run = async move {
                match worker {
                    Worker::Ssh { config, password, private_key } => ssh_worker::run_session(
                        sid_run, config, password, private_key, ev, input_rx, resize_rx, shutdown_rx,
                    ).await,
                    Worker::Local(options) => {
                        if let Some(start) = start_rx {
                            crate::local_pty::run_session(options, start, ev, input_rx, resize_rx, shutdown_rx).await;
                        }
                    }
                }
            };
            tokio::join!(forward, run);
        });
        live_guard.abort_handle = handle;
    }
    state.sessions.lock().await.insert(session_id.clone(), live);
    ConnectResult {
        session_id,
        status: SessionStatus::Connecting,
    }
}

#[tauri::command]
pub async fn still_write(
    state: State<'_, AppState>,
    args: WriteArgs,
) -> Result<(), StillError> {
    let map = state.sessions.lock().await;
    let live = map.get(&args.session_id).ok_or_else(|| {
        StillError::friendly("no_session", "Unknown session. Connect first.")
    })?;
    let live = live.lock().await;
    live.input_tx.send(args.data).map_err(|_| {
        StillError::friendly("not_connected", "Session is not connected.")
    })?;
    Ok(())
}

#[tauri::command]
pub async fn still_resize(
    state: State<'_, AppState>,
    args: ResizeArgs,
) -> Result<(), StillError> {
    let map = state.sessions.lock().await;
    let live = map.get(&args.session_id).ok_or_else(|| {
        StillError::friendly("no_session", "Unknown session. Connect first.")
    })?;
    let live = live.lock().await;
    let cols = args.cols.clamp(20, 500);
    let rows = args.rows.clamp(5, 200);
    live.resize_tx.send((cols, rows)).map_err(|_| {
        StillError::friendly("not_connected", "Session is not connected.")
    })?;
    Ok(())
}

/// Out-of-band repaint for a just-remounted terminal surface: makes tmux
/// resend the visible screen to its attached client(s). Best-effort — a
/// repaint arriving late is still correct, and a failed one leaves the
/// existing transcript replay in place.
#[tauri::command]
pub async fn still_refresh(
    state: State<'_, AppState>,
    args: IdArgs,
) -> Result<(), StillError> {
    let tmux_session = {
        let map = state.sessions.lock().await;
        let live = map.get(&args.session_id).ok_or_else(|| {
            StillError::friendly("no_session", "Unknown session. Connect first.")
        })?;
        let live = live.lock().await;
        let Some(config) = &live.config else {
            // The renderer keeps the local terminal parser mounted in memory.
            return Ok(());
        };
        config.tmux_session.clone()
    };
    crate::ssh_worker::refresh_client(&args.session_id, &tmux_session)
        .await
        .map_err(|e| {
            let s = format!("{e:#}");
            if s.contains("unknown session") {
                StillError::friendly("no_session", "Unknown session. Connect first.")
            } else {
                StillError::friendly("refresh_failed", format!("Repaint request failed ({s})."))
            }
        })?;
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadArgs {
    pub session_id: String,
    pub file_name: String,
    /// Standard base64 (no whitespace) of the image bytes. Frontend already
    /// produces this via FileReader; avoids a giant JSON number array.
    pub base64_data: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadResult {
    pub remote_path: String,
}

/// SFTP image upload on the existing authenticated connection.
/// Never touches the PTY, so fullscreen TUIs (agent windows) are safe.
/// Falls back to the legacy PTY script path only when SFTP is unavailable
/// server-side — the frontend decides that from this command's error.
#[tauri::command]
pub async fn still_upload_image(args: UploadArgs) -> Result<UploadResult, StillError> {
    if args.session_id.starts_with(LOCAL_PREFIX) {
        return Err(StillError::friendly("ssh_required", "Image upload requires an SSH terminal. Paste a local file path instead."));
    }
    if args.session_id.trim().is_empty() {
        return Err(StillError::friendly("no_session", "Unknown session. Connect first."));
    }
    if args.base64_data.len() > 7 * 1024 * 1024 {
        return Err(StillError::friendly(
            "too_large",
            "Image too large. Max is 5 MB.",
        ));
    }
    let bytes = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        args.base64_data.trim(),
    )
    .map_err(|_| StillError::friendly("invalid", "Image data is not valid base64."))?;
    if bytes.is_empty() {
        return Err(StillError::friendly("invalid", "Image is empty."));
    }
    let remote_path = crate::ssh_worker::upload_via_sftp(&args.session_id, &args.file_name, bytes)
        .await
        .map_err(|e| {
            let s = format!("{e:#}");
            if s.contains("unknown session") {
                StillError::friendly("no_session", "Unknown session. Connect first.")
            } else if s.contains("too large") {
                StillError::friendly("too_large", "Image too large. Max is 5 MB.")
            } else if s.contains("only image") {
                StillError::friendly("invalid", "Only images can be pasted as files.")
            } else if s.contains("sftp subsystem refused") || s.contains("sftp") {
                StillError::friendly("sftp_unavailable", format!("SFTP upload failed ({s}). Server may disable sftp."))
            } else {
                StillError::friendly("upload_failed", format!("Upload failed ({s})."))
            }
        })?;
    Ok(UploadResult { remote_path })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentAttachmentArgs {
    native_session_id: String,
    conversation_id: String,
    attachment_id: String,
    file_name: String,
    base64_data: String,
}

/// Upload a message attachment through the authenticated SSH connection,
/// independent of any terminal card or PTY.
#[tauri::command]
pub async fn still_agent_upload_attachment(args: AgentAttachmentArgs) -> Result<UploadResult, StillError> {
    if args.native_session_id.trim().is_empty() {
        return Err(StillError::friendly("no_session", "Reconnect to the selected server before uploading attachments."));
    }
    if args.base64_data.len() > 7 * 1024 * 1024 {
        return Err(StillError::friendly("too_large", "Attachment too large. Max is 5 MiB."));
    }
    let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, args.base64_data.trim())
        .map_err(|_| StillError::friendly("invalid", "Attachment data is not valid base64."))?;
    let remote_path = crate::ssh_worker::upload_agent_attachment(&args.native_session_id, &args.conversation_id, &args.attachment_id, &args.file_name, bytes)
        .await.map_err(|error| {
            let detail = format!("{error:#}");
            if detail.contains("unknown session") { StillError::friendly("no_session", "Reconnect to the selected server before uploading attachments.") }
            else if detail.contains("no larger") { StillError::friendly("too_large", "Attachment too large. Max is 5 MiB.") }
            else { StillError::friendly("upload_failed", format!("Attachment upload failed ({detail}).")) }
        })?;
    Ok(UploadResult { remote_path })
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusResult {
    pub status: SessionStatus,
    pub last_error: Option<StillError>,
}

#[tauri::command]
pub async fn still_status(
    state: State<'_, AppState>,
    args: IdArgs,
) -> Result<StatusResult, StillError> {
    // DIAG-ONLY: native command entry/exit + elapsed. No behavior change.
    let t0 = std::time::Instant::now();
    let sid = args.session_id.clone();
    diag::record("rust", "STILL_STATUS_ENTERED", "", &sid, true, "", "", None);
    let map = state.sessions.lock().await;
    let live = map.get(&args.session_id).ok_or_else(|| {
        diag::fail("rust", "STILL_STATUS_EXITED_ERR", "", &sid, "no_session", "Unknown session.");
        StillError::friendly("no_session", "Unknown session.")
    })?;
    let live = live.lock().await;
    let out = StatusResult {
        status: live.status,
        last_error: live.last_error.clone(),
    };
    diag::record(
        "rust",
        "STILL_STATUS_EXITED_OK",
        "",
        &sid,
        true,
        "",
        &format!("{:?}", out.status),
        Some(t0.elapsed().as_millis()),
    );
    Ok(out)
}

#[tauri::command]
pub async fn still_disconnect(
    state: State<'_, AppState>,
    args: IdArgs,
) -> Result<(), StillError> {
    // DIAG-ONLY: native command entry/exit. No behavior change.
    let t0 = std::time::Instant::now();
    let sid = args.session_id.clone();
    diag::record("rust", "STILL_DISCONNECT_ENTERED", "", &sid, true, "", "", None);
    let live = state.sessions.lock().await.remove(&args.session_id);
    if let Some(live) = live {
        // Signal the worker before removing its channels. For local terminals
        // let the worker close ConPTY while the output pipe is still draining.
        let mut guard = live.lock().await;
        if let Some(tx) = guard.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if guard.config.is_some() {
            guard.abort_handle.abort();
            drop(guard);
            crate::agent_git::evict_session(&args.session_id).await;
        }
        // tmux keeps running server-side: we only dropped OUR channel.
        diag::ok_elapsed("rust", "STILL_DISCONNECT_EXITED_OK", "", &sid, t0.elapsed().as_millis());
        Ok(())
    } else {
        diag::fail("rust", "STILL_DISCONNECT_EXITED_ERR", "", &sid, "no_session", "Unknown session.");
        Err(StillError::friendly("no_session", "Unknown session."))
    }
}

/// Open a validated http(s) URL in the OS default browser.
///
/// The renderer is not trusted with an opener: only http/https with a host is
/// passed through. Using the `open` crate avoids a shell entirely (and its
/// ShellExecute feature uses ShellExecuteExW on Windows rather than `cmd /c`).
fn openable_url(raw: &str) -> Result<String, StillError> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > 8192 {
        return Err(StillError::invalid("url", "No link to open."));
    }
    let parsed = url::Url::parse(raw)
        .map_err(|_| StillError::invalid("url", "That is not a valid link."))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(StillError::invalid("url", "Only http and https links can be opened."));
    }
    Ok(parsed.to_string())
}

#[tauri::command]
pub fn still_open_url(url: String) -> Result<(), StillError> {
    let url = openable_url(&url)?;
    open::that_detached(url).map_err(|e| {
        StillError::friendly("open_failed", format!("Could not open the link: {e}"))
    })
}

/// DIAG-ONLY: fire-and-forget frontend checkpoint sink.
/// Writes one JSONL record to the same append-only diagnostic log so the
/// packaged Windows WebView can report reached stages without a console.
/// Never fails (returns unit); args are ids/stages only — never secrets.
#[tauri::command]
pub async fn still_diag_record(args: DiagRecordArgs) -> () {
    diag::record(
        "webview",
        &args.stage,
        &args.local_id,
        &args.native_id,
        args.ok,
        &args.code,
        &args.message,
        args.elapsed_ms,
    );
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagRecordArgs {
    #[serde(default)]
    pub stage: String,
    #[serde(default)]
    pub local_id: String,
    #[serde(default)]
    pub native_id: String,
    #[serde(default = "default_true")]
    pub ok: bool,
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub elapsed_ms: Option<u128>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyArgs {
    pub key_id: String,
}

fn library_key_name(key_id: &str) -> String {
    format!("still/key-library/{key_id}/key")
}

/// Persist SSH key text for a library entry id (OS keyring only).
/// The renderer holds metadata (id, name) — never the secret text.
#[tauri::command]
pub async fn still_save_key(args: KeyArgs, secret: String) -> Result<(), StillError> {
    if args.key_id.trim().is_empty() {
        return Err(StillError::friendly("invalid", "key id required."));
    }
    if secret.trim().is_empty() {
        return Err(StillError::friendly("auth_missing", "Key text is empty."));
    }
    let entry = Entry::new("dev.still.app", &library_key_name(&args.key_id))
        .map_err(|e| StillError::friendly("keyring", format!("Secure storage unavailable: {e}")))?;
    entry
        .set_password(&secret)
        .map_err(|e| StillError::friendly("keyring", format!("Could not save key: {e}")))?;
    Ok(())
}

/// Whether key text exists in the OS keyring for a library entry id.
#[tauri::command]
pub async fn still_has_key(args: KeyArgs) -> Result<bool, StillError> {
    let entry = Entry::new("dev.still.app", &library_key_name(&args.key_id))
        .map_err(|e| StillError::friendly("keyring", format!("Secure storage unavailable: {e}")))?;
    match entry.get_password() {
        Ok(_) => Ok(true),
        Err(CredentialError::NoEntry) => Ok(false),
        Err(e) => Err(StillError::friendly("keyring", format!("Secure storage error: {e}"))),
    }
}

/// Remove key text for a library entry id from the OS keyring.
#[tauri::command]
pub async fn still_forget_key(args: KeyArgs) -> Result<(), StillError> {
    if let Ok(entry) =
        Entry::new("dev.still.app", &library_key_name(&args.key_id))
    {
        let _ = entry.delete_credential();
    }
    Ok(())
}

#[tauri::command]
pub async fn still_forget_secret(args: ForgetArgs) -> Result<(), StillError> {
    let key = key_of(&args.host, args.port, &args.username);
    for kind in ["password", "key"] {
        if let Ok(e) = Entry::new("dev.still.app", &entry_name(&key, kind)) {
            let _ = e.delete_credential();
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn still_has_secret(args: ForgetArgs) -> Result<bool, StillError> {
    let key = key_of(&args.host, args.port, &args.username);
    Ok(read_remembered(&key, "password").is_some()
        || read_remembered(&key, "key").is_some())
}

// ---------------------------------------------------------------------------
// M5 host-key verification IPC (Rust is the authority).
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostArgs {
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostKeyInfo {
    pub host: String,
    pub port: u16,
    pub key_type: String,
    pub fingerprint: String,
    pub openssh_key: String,
    /// None => never trusted; Some(true) => matches; Some(false) => CHANGED.
    pub trusted: Option<bool>,
}

fn host_args_valid(args: &HostArgs) -> Result<(String, u16), StillError> {
    let host = args.host.trim().to_string();
    if host.is_empty() {
        return Err(StillError::invalid("host", "Host is required."));
    }
    if args.port == 0 {
        return Err(StillError::invalid("port", "Port must be 1-65535."));
    }
    Ok((host, args.port))
}

/// Fetch the live server host key WITHOUT authenticating + report trust state.
/// Never sends credentials, never stores trust, never logs key material.
#[tauri::command]
pub async fn still_probe_host(args: HostArgs) -> Result<HostKeyInfo, StillError> {
    let (host, port) = host_args_valid(&args)?;
    let (key_type, openssh, fingerprint) = crate::ssh_worker::probe_host_key(&host, port)
        .await
        .map_err(|e| StillError::friendly("unreachable", format!("Cannot reach the host ({e:#}).")))?;
    let trusted = match hostkeys::lookup_trusted(&host, port) {
        Ok(Some(stored)) => Some(stored.trim() == openssh.trim()),
        Ok(None) => None,
        Err(_) => None, // malformed store => treat as unknown, refuse later
    };
    Ok(HostKeyInfo { host, port, key_type, fingerprint, openssh_key: openssh, trusted })
}

/// Explicit trust: re-probe the LIVE key and store it ONLY if it still equals
/// `expected_openssh` (the exact string the user approved). Refuses on
/// changed-key endpoints unless `force_changed` — which the UI never sets;
/// changed keys must be forgotten explicitly, never silently overwritten.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustArgs {
    pub host: String,
    pub port: u16,
    pub expected_openssh: String,
}

#[tauri::command]
pub async fn still_trust_host(args: TrustArgs) -> Result<HostKeyInfo, StillError> {
    let host = args.host.trim().to_string();
    if host.is_empty() {
        return Err(StillError::invalid("host", "Host is required."));
    }
    if args.port == 0 {
        return Err(StillError::invalid("port", "Port must be 1-65535."));
    }
    if args.expected_openssh.trim().is_empty() {
        return Err(StillError::invalid("hostKey", "No host key to trust."));
    }
    let (key_type, live_openssh, fingerprint) =
        crate::ssh_worker::probe_host_key(&host, args.port)
            .await
            .map_err(|e| StillError::friendly("unreachable", format!("Cannot reach the host ({e:#}).")))?;
    if live_openssh.trim() != args.expected_openssh.trim() {
        return Err(StillError::friendly(
            "host_key_changed",
            "The server key changed since you reviewed it. Trust refused — verify out-of-band.",
        ));
    }
    // Changed-key endpoints: refuse to overwrite silently.
    match hostkeys::lookup_trusted(&host, args.port) {
        Ok(Some(stored)) if stored.trim() != live_openssh.trim() => {
            return Err(StillError::friendly(
                "host_key_changed",
                "A different key is already trusted for this host. Remove it explicitly before trusting a new one.",
            ))
        }
        Err(_) => {
            return Err(StillError::friendly(
                "host_key_changed",
                "Trust data is unreadable, refusing to overwrite. Clear Still's known_hosts file and retry.",
            ))
        }
        _ => {}
    }
    hostkeys::store_trusted(&host, args.port, live_openssh.trim()).map_err(|e| {
        StillError::friendly("keyring", format!("Could not persist host trust: {e:#}"))
    })?;
    Ok(HostKeyInfo {
        host, port: args.port, key_type, fingerprint,
        openssh_key: live_openssh, trusted: Some(true),
    })
}

/// Remove stored trust (surfaces as unknown-host on next connect).
#[tauri::command]
pub async fn still_forget_host(args: HostArgs) -> Result<(), StillError> {
    let (host, port) = host_args_valid(&args)?;
    let _ = hostkeys::forget_trusted(&host, port);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::openable_url;

    #[test]
    fn external_open_accepts_only_http_and_https() {
        assert_eq!(
            openable_url(" https://example.com/a?q=1 ").unwrap(),
            "https://example.com/a?q=1"
        );
        assert!(openable_url("HTTPS://EXAMPLE.COM").is_ok());
        for bad in [
            "",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "mailto:user@example.com",
            "https://",
            "not a url",
        ] {
            assert!(openable_url(bad).is_err(), "accepted {bad:?}");
        }
    }
}
