//! Native PTY and its app-owned local terminal worker. No SSH or tmux.

use crate::core::{SessionEvent, SessionStatus, StillError};
use anyhow::{Context, Result, bail};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::Deserialize;
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};
use tokio::sync::{mpsc, oneshot};

const MIN_COLS: u16 = 20;
const MAX_COLS: u16 = 500;
const MIN_ROWS: u16 = 5;
const MAX_ROWS: u16 = 200;

pub struct LocalPty {
    master: Box<dyn MasterPty + Send>,
    reader: Box<dyn Read + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child + Send + Sync>,
}

impl LocalPty {
    pub fn spawn(cwd: &Path, cols: u16, rows: u16, shell: Option<&str>) -> Result<Self> {
        let cwd = fs::canonicalize(cwd).with_context(|| {
            format!(
                "Could not resolve local working directory {}",
                cwd.display()
            )
        })?;
        if !cwd.is_dir() {
            bail!("Local working directory is not a directory.");
        }
        #[cfg(windows)]
        let cwd = {
            use std::path::{Component, Prefix};
            let mut components = cwd.components();
            match components.next() {
                Some(Component::Prefix(prefix)) => match prefix.kind() {
                    Prefix::VerbatimDisk(drive) => {
                        // cmd.exe treats the \\?\C:\ prefix as unsupported UNC.
                        let mut directory = PathBuf::from(format!("{}:", char::from(drive)));
                        directory.push(components.as_path());
                        if fs::canonicalize(&directory)? != cwd {
                            bail!(
                                "Local working directory requires unsupported Windows verbatim-path semantics."
                            );
                        }
                        directory
                    }
                    Prefix::Disk(_) => cwd,
                    _ => bail!("Choose a working directory on a Windows drive, such as C:\\Users."),
                },
                _ => {
                    bail!("Choose a working directory on a Windows drive, such as C:\\Users.");
                }
            }
        };

        let shell = shell
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
            .or_else(default_shell);
        let Some(shell) = shell else {
            bail!("No supported local shell was found.");
        };
        let mut command = CommandBuilder::new(&shell);
        command.cwd(cwd);
        command.env("TERM", "xterm-256color");

        let system = native_pty_system();
        let pair = system
            .openpty(pty_size(cols.into(), rows.into()))
            .context("Could not allocate a local pseudo-terminal")?;
        let reader = pair
            .master
            .try_clone_reader()
            .context("Could not read local terminal output")?;
        let writer = pair
            .master
            .take_writer()
            .context("Could not write to local terminal")?;
        let child = pair
            .slave
            .spawn_command(command)
            .with_context(|| format!("Could not start local shell {shell}"))?;
        Ok(Self {
            master: pair.master,
            reader,
            writer,
            child,
        })
    }

    pub fn reader(&mut self) -> &mut (dyn Read + Send) {
        &mut *self.reader
    }
    pub fn writer(&mut self) -> &mut (dyn Write + Send) {
        &mut *self.writer
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        self.master
            .resize(pty_size(cols.into(), rows.into()))
            .context("Could not resize local terminal")
    }

    pub fn try_wait(&mut self) -> std::io::Result<Option<portable_pty::ExitStatus>> {
        self.child.try_wait()
    }

    pub fn terminate(&mut self) -> std::io::Result<()> {
        self.child.kill()
    }
}

fn pty_size(cols: u32, rows: u32) -> PtySize {
    PtySize {
        cols: cols.clamp(MIN_COLS.into(), MAX_COLS.into()) as u16,
        rows: rows.clamp(MIN_ROWS.into(), MAX_ROWS.into()) as u16,
        pixel_width: 0,
        pixel_height: 0,
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum LocalShell {
    #[default]
    Default,
    Powershell,
    Cmd,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalOptions {
    #[serde(default)]
    shell: LocalShell,
    working_directory: Option<String>,
    cols: Option<u32>,
    rows: Option<u32>,
}

fn local_directory(raw: Option<&str>) -> Result<PathBuf> {
    let directory = match raw.map(str::trim).filter(|path| !path.is_empty()) {
        None | Some("~") => std::env::home_dir().context("Could not find your home folder"),
        Some(path) if Path::new(path).is_absolute() => Ok(PathBuf::from(path)),
        _ => bail!("Enter an absolute local folder path or leave it blank for your home folder."),
    }?;
    #[cfg(windows)]
    if !matches!(directory.components().next(), Some(std::path::Component::Prefix(prefix))
        if matches!(prefix.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)))
    {
        bail!("Choose a working directory on a Windows drive, such as C:\\Users.");
    }
    Ok(directory)
}

fn launch(options: LocalOptions) -> Result<LocalPty> {
    let cwd = local_directory(options.working_directory.as_deref())?;
    let shell = match options.shell {
        LocalShell::Default => default_shell(),
        LocalShell::Powershell => windows_shell("powershell.exe"),
        LocalShell::Cmd => windows_shell("cmd.exe"),
    }
    .context("The selected local shell was not found on this device")?;
    let size = pty_size(options.cols.unwrap_or(80), options.rows.unwrap_or(24));
    LocalPty::spawn(&cwd, size.cols, size.rows, Some(&shell))
}

pub(crate) async fn run_session(
    options: LocalOptions,
    start: oneshot::Receiver<()>,
    events: mpsc::UnboundedSender<SessionEvent>,
    input: mpsc::UnboundedReceiver<Vec<u8>>,
    resize: mpsc::UnboundedReceiver<(u32, u32)>,
    mut shutdown: oneshot::Receiver<()>,
) {
    tokio::select! {
        biased;
        _ = &mut shutdown => return,
        ready = start => if ready.is_err() { return; },
    }
    let output = events.clone();
    let result = tokio::task::spawn_blocking(move || {
        if !matches!(
            shutdown.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ) {
            return Ok(());
        }
        pump_local(launch(options)?, &output, input, resize, shutdown)
    })
    .await;
    let error = match result {
        Ok(Ok(())) => None,
        Ok(Err(error)) => Some(format!("{error:#}")),
        Err(error) => Some(error.to_string()),
    };
    let _ = events.send(match error {
        Some(message) => SessionEvent::Error {
            error: StillError::friendly("local_terminal", message),
        },
        None => SessionEvent::Status {
            status: SessionStatus::Closed,
        },
    });
}

// portable-pty enables ConPTY cursor inheritance. Answer its initial DSR in
// the native worker, even if the xterm view has already been minimized. Only
// the first query is consumed; subsequent shell/application queries go to xterm.
const CURSOR_QUERY: &[u8] = b"\x1b[6n";

fn startup_bytes(pending: &mut Vec<u8>, bytes: &[u8], reply: impl FnOnce() -> bool) -> Vec<u8> {
    pending.extend_from_slice(bytes);
    if let Some(i) = pending
        .windows(CURSOR_QUERY.len())
        .position(|chunk| chunk == CURSOR_QUERY)
    {
        if reply() {
            pending.drain(i..i + CURSOR_QUERY.len());
        }
        return std::mem::take(pending);
    }
    let keep = (1..CURSOR_QUERY.len())
        .rev()
        .find(|&n| pending.ends_with(&CURSOR_QUERY[..n]))
        .unwrap_or(0);
    let tail = pending.split_off(pending.len() - keep);
    std::mem::replace(pending, tail)
}

fn pump_local(
    pty: LocalPty,
    events: &mpsc::UnboundedSender<SessionEvent>,
    mut input: mpsc::UnboundedReceiver<Vec<u8>>,
    mut resize: mpsc::UnboundedReceiver<(u32, u32)>,
    mut shutdown: oneshot::Receiver<()>,
) -> Result<()> {
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        thread,
        time::Duration,
    };

    let LocalPty {
        master,
        mut reader,
        mut writer,
        mut child,
    } = pty;
    let runtime = tokio::runtime::Handle::current();
    let writer_runtime = runtime.clone();
    let (ready_tx, mut ready_rx) = oneshot::channel();
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let ready = AtomicBool::new(!cfg!(windows));

    thread::scope(|scope| {
        scope.spawn(move || {
            let mut buffer = [0; 16 * 1024];
            let mut pending = Vec::new();
            let mut startup = cfg!(windows).then_some(ready_tx);
            loop {
                let count = match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => count,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break, // ConPTY's closed pipe / Unix PTY EOF
                };
                let data = if startup.as_ref().is_some_and(|tx| !tx.is_closed()) {
                    startup_bytes(&mut pending, &buffer[..count], || {
                        startup.take().is_some_and(|tx| tx.send(()).is_ok())
                    })
                } else {
                    pending.extend_from_slice(&buffer[..count]);
                    std::mem::take(&mut pending)
                };
                // Keep draining the pipe during close, even if the UI is gone.
                if !data.is_empty() {
                    let _ = events.send(SessionEvent::Data { data });
                }
            }
            if !pending.is_empty() {
                let _ = events.send(SessionEvent::Data { data: pending });
            }
        });

        let ready = &ready;
        scope.spawn(move || {
            if cfg!(windows) {
                let reply = writer_runtime.block_on(async {
                    tokio::select! {
                        biased;
                        _ = &mut stop_rx => None,
                        result = &mut ready_rx => result.ok().map(|_| true),
                        // Some ConPTY versions don't ask for the cursor. Do
                        // not leave input and resize waiting on those systems.
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {
                            // If the reader already consumed the query, its
                            // queued signal still needs a reply. Otherwise
                            // closing first leaves any late query for xterm.
                            ready_rx.close();
                            Some(ready_rx.try_recv().is_ok())
                        },
                    }
                });
                drop(ready_rx);
                let Some(reply) = reply else {
                    return;
                };
                if reply
                    && writer
                        .write_all(b"\x1b[1;1R")
                        .and_then(|()| writer.flush())
                        .is_err()
                {
                    return;
                }
                ready.store(true, Ordering::Release);
            }
            // A spawned process doesn't yet mean that ConPTY accepts input.
            // Report Live only once the writer can deliver queued keystrokes.
            let _ = events.send(SessionEvent::Status {
                status: SessionStatus::Live,
            });
            while let Some(bytes) = writer_runtime.block_on(async {
                tokio::select! {
                    biased;
                    _ = &mut stop_rx => None,
                    data = input.recv() => data,
                }
            }) {
                if writer
                    .write_all(&bytes)
                    .and_then(|()| writer.flush())
                    .is_err()
                {
                    break;
                }
            }
        });

        let result = runtime.block_on(async {
            let mut check_exit = tokio::time::interval(Duration::from_millis(100));
            let mut latest = None;
            let mut accept_resize = true;
            loop {
                tokio::select! {
                    biased;
                    _ = &mut shutdown => break Ok(()),
                    _ = check_exit.tick() => match child.try_wait() {
                        Ok(Some(_)) => break Ok(()),
                        Ok(None) => {},
                        Err(error) => break Err(error),
                    },
                    size = resize.recv() , if accept_resize => {
                        if let Some(size) = size {
                            latest = Some(size);
                        } else {
                            accept_resize = false;
                        }
                    }
                }
                if ready.load(Ordering::Acquire)
                    && let Some((cols, rows)) = latest.take()
                {
                    let _ = master.resize(pty_size(cols, rows));
                }
            }
        });
        let _ = child.kill();
        // Close the console while the reader is still draining it. Joining
        // the reader before dropping the master can deadlock on Windows.
        drop(master);
        let _ = stop_tx.send(());
        let _ = child.wait();
        result.context("Could not wait for the local shell")
    })
}

fn windows_shell(name: &str) -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let system = PathBuf::from(std::env::var_os("SystemRoot")?).join("System32");
    let path = match name {
        "cmd.exe" => system.join(name),
        "powershell.exe" => system.join("WindowsPowerShell").join("v1.0").join(name),
        _ => return None,
    };
    (path.is_absolute() && path.is_file()).then(|| path.to_string_lossy().into_owned())
}

fn default_shell() -> Option<String> {
    #[cfg(windows)]
    {
        std::env::var_os("PATH")
            .and_then(|path| {
                std::env::split_paths(&path)
                    .filter(|dir| dir.is_absolute())
                    .map(|dir| dir.join("pwsh.exe"))
                    .find(|path| path.is_file())
                    .map(|path| path.to_string_lossy().into_owned())
            })
            .or_else(|| windows_shell("powershell.exe"))
            .or_else(|| windows_shell("cmd.exe"))
    }
    #[cfg(not(windows))]
    {
        std::env::var("SHELL")
            .ok()
            .filter(|shell| PathBuf::from(shell).is_file())
            .or_else(|| {
                ["/bin/bash", "/bin/zsh", "/bin/sh"]
                    .into_iter()
                    .find(|path| Path::new(path).is_file())
                    .map(str::to_owned)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        env,
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    fn new_requests(output: &[u8], previous_len: usize, query: &[u8]) -> usize {
        output[previous_len.saturating_sub(query.len() - 1)..]
            .windows(query.len())
            .filter(|bytes| *bytes == query)
            .count()
    }

    fn terminal_text(output: &[u8]) -> String {
        // ConPTY may interleave CSI/OSC sequences with prompt or command text.
        let text = String::from_utf8_lossy(output);
        let mut chars = text.chars().peekable();
        let mut plain = String::new();
        while let Some(ch) = chars.next() {
            if ch != '\x1b' {
                plain.push(ch);
                continue;
            }
            match chars.next() {
                Some('[') => {
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' || ch == '\x1b' && chars.next_if_eq(&'\\').is_some() {
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
        plain
    }

    fn has_cwd_marker(output: &[u8], expected: &Path) -> bool {
        terminal_text(output)
            .split("STILL_LOCAL_PTY_OK:")
            .skip(1)
            .any(|part| {
                let Some((reported, _)) = part.split_once(":STILL_LOCAL_PTY_END") else {
                    return false;
                };
                // canonicalize() uses a verbatim \\?\ prefix on Windows, whereas
                // cmd.exe's %CD% need not. Compare directory identities, not spellings.
                Path::new(reported).is_absolute()
                    && fs::canonicalize(reported).is_ok_and(|path| path == expected)
            })
    }

    #[test]
    fn cursor_requests_handle_split_and_repeated_queries_without_replaying_old_ones() {
        assert_eq!(new_requests(b"\x1b[6", 0, CURSOR_QUERY), 0);
        assert_eq!(new_requests(b"\x1b[6n", 3, CURSOR_QUERY), 1);
        assert_eq!(new_requests(b"\x1b[6ntext", 4, CURSOR_QUERY), 0);
        assert_eq!(new_requests(b"\x1b[6ntext\x1b[6n", 8, CURSOR_QUERY), 1);
        assert_eq!(new_requests(b"\x1b[c\x1b[c", 5, b"\x1b[c"), 1);
    }

    #[test]
    fn startup_cursor_reply_preserves_other_bytes_and_queries() {
        let mut pending = Vec::new();
        assert_eq!(
            startup_bytes(&mut pending, b"prefix\x1b[", || panic!("not a query yet")),
            b"prefix"
        );
        assert_eq!(
            startup_bytes(&mut pending, b"6ntext\x1b[6n", || true),
            b"text\x1b[6n"
        );
        assert!(pending.is_empty());
        assert_eq!(
            startup_bytes(&mut pending, b"\x1b[6n", || false),
            b"\x1b[6n"
        );
    }

    async fn worker_round_trip(shell: LocalShell, command: &str, stop_with_exit: bool) {
        let (start, start_rx) = oneshot::channel();
        let (shutdown, shutdown_rx) = oneshot::channel();
        let (events, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let (input, input_rx) = tokio::sync::mpsc::unbounded_channel();
        let (resize, resize_rx) = tokio::sync::mpsc::unbounded_channel();
        let options = LocalOptions {
            shell,
            working_directory: Some(env::current_dir().unwrap().to_string_lossy().into_owned()),
            cols: Some(80),
            rows: Some(24),
        };
        let worker = tokio::spawn(run_session(
            options,
            start_rx,
            events,
            input_rx,
            resize_rx,
            shutdown_rx,
        ));
        assert!(matches!(
            event_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        start.send(()).unwrap();
        let mut output = Vec::new();
        let mut live = false;
        let mut typed_at = None;
        let mut submitted = false;
        let enter = if cfg!(windows) { b'\r' } else { b'\n' };
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                match event_rx.recv().await {
                    Some(SessionEvent::Status {
                        status: SessionStatus::Live,
                    }) => live = true,
                    Some(SessionEvent::Data { data }) => {
                        let previous = output.len();
                        output.extend(data);
                        assert!(
                            output.len() < 256 * 1024,
                            "{shell:?}: excessive shell output"
                        );
                        // Stand in for the xterm parser. The worker handles the
                        // initial cursor request; any queries it forwards need
                        // a terminal reply, including ConPTY's startup DA1.
                        if cfg!(windows) {
                            for (query, response) in [
                                (CURSOR_QUERY, b"\x1b[1;1R".as_slice()),
                                (b"\x1b[c", b"\x1b[?1;2c"),
                                (b"\x1b[0c", b"\x1b[?1;2c"),
                            ] {
                                for _ in 0..new_requests(&output, previous, query) {
                                    input.send(response.to_vec()).unwrap();
                                }
                            }
                        }
                    }
                    other => panic!("{shell:?}: expected shell output, got {other:?}"),
                }
                let text = terminal_text(&output);
                if submitted && text.contains("STILL_WORKER_READY") {
                    break;
                }
                // Live means the PTY writer is ready; a Windows shell can
                // still be initializing its line editor. Type at its prompt.
                if typed_at.is_none() && live && (!cfg!(windows) || text.trim_end().ends_with('>')) {
                    input.send(command.as_bytes().to_vec()).unwrap();
                    typed_at = Some(output.len());
                }
                // xterm delivers Enter as its own input event. Wait for the
                // line editor to echo the end of the command before pressing
                // it, rather than pasting a command and newline in one write.
                if !submitted && let Some(start) = typed_at {
                    let tail = &command[command.len().saturating_sub(5)..];
                    if !cfg!(windows) || terminal_text(&output[start..]).contains(tail) {
                        input.send(vec![enter]).unwrap();
                        submitted = true;
                    }
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "{shell:?}: timed out (live={live}, typed={}, submitted={submitted}); output tail: {:?}", typed_at.is_some(),
                String::from_utf8_lossy(&output[output.len().saturating_sub(1024)..])
            )
        });
        resize.send((120, 40)).unwrap();
        if stop_with_exit {
            input
                .send(if cfg!(windows) {
                    b"exit\r".to_vec()
                } else {
                    b"exit\n".to_vec()
                })
                .unwrap();
        } else {
            shutdown.send(()).unwrap();
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match event_rx.recv().await {
                    Some(SessionEvent::Status {
                        status: SessionStatus::Closed,
                    }) => break,
                    Some(SessionEvent::Data { .. }) => continue,
                    _ => panic!("expected the local worker to report Closed"),
                }
            }
            worker.await.unwrap();
        })
        .await
        .expect("stop the local terminal worker");
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn local_worker_starts_streams_resizes_and_closes() {
        worker_round_trip(
            LocalShell::Default,
            "printf 'STILL_WORKER_%s\\n' READY",
            true,
        )
        .await;
        worker_round_trip(
            LocalShell::Default,
            "printf 'STILL_WORKER_%s\\n' READY",
            false,
        )
        .await;
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn conpty_worker_runs_cmd_without_ssh() {
        worker_round_trip(
            LocalShell::Cmd,
            "@for %i in (READY) do @echo STILL_WORKER_%i",
            true,
        )
        .await;
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn conpty_worker_runs_powershell_without_ssh() {
        worker_round_trip(
            LocalShell::Powershell,
            "[Console]::WriteLine('STILL_WORKER_' + 'READY')",
            false,
        )
        .await;
    }

    #[test]
    fn cwd_marker_requires_real_output_and_accepts_terminal_controls_and_canonical_paths() {
        let cwd = env::current_dir().unwrap();
        let expected = fs::canonicalize(&cwd).unwrap();
        assert!(!has_cwd_marker(
            b"echo STILL_LOCAL_PTY_OK:%CD%:STILL_LOCAL_PTY_END\r\n",
            &expected
        ));
        let output = format!(
            "\x1b[6n\x1b]0;terminal\x07\x1b[?25lSTILL_LOCAL_PTY_OK:{}:STILL_LOCAL_PTY_END\r\n",
            cwd.display()
        );
        assert!(has_cwd_marker(output.as_bytes(), &expected));
    }

    #[test]
    fn pty_runs_a_local_command_in_the_requested_directory_and_resizes() {
        let cwd = env::current_dir().unwrap();
        #[cfg(windows)]
        let shell = "cmd.exe";
        #[cfg(not(windows))]
        let shell = "/bin/sh";

        let mut pty = LocalPty::spawn(&cwd, 80, 24, Some(shell)).unwrap();
        let expected_cwd = fs::canonicalize(&cwd).unwrap();
        #[cfg(windows)]
        let command = b"@echo STILL_LOCAL_PTY_OK:%CD%:STILL_LOCAL_PTY_END\r\n".as_slice();
        #[cfg(not(windows))]
        let command =
            b"printf 'STILL_LOCAL_PTY_OK:%s:STILL_LOCAL_PTY_END\\n' \"$PWD\"\n".as_slice();

        // Start draining before writing/resizing, and keep draining during close:
        // ConPTY shutdown can block if its output pipe is not being consumed.
        let mut reader = pty.master.try_clone_reader().unwrap();
        let (output_tx, output_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let reader_thread = thread::spawn(move || {
            let mut buffer = [0u8; 4096];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => {
                        if output_tx.send(Ok(buffer[..count].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        let _ = output_tx.send(Err(error.to_string()));
                        break;
                    }
                }
            }
            let _ = done_tx.send(());
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut output = Vec::new();
        let mut command_sent = false;
        let observed = loop {
            // portable-pty enables PSEUDOCONSOLE_INHERIT_CURSOR on Windows.
            // Answer its startup cursor query before sending keyboard input.
            if !command_sent && !cfg!(windows) {
                if let Err(error) = pty
                    .writer()
                    .write_all(command)
                    .and_then(|_| pty.writer().flush())
                {
                    break Err(error.to_string());
                }
                command_sent = true;
            }
            let chunk =
                match output_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(Ok(chunk)) => chunk,
                    Ok(Err(error)) => break Err(error),
                    Err(error) => break Err(error.to_string()),
                };
            let previous_len = output.len();
            output.extend_from_slice(&chunk);
            let requests = new_requests(&output, previous_len, CURSOR_QUERY);
            let mut write_error = None;
            for _ in 0..requests {
                if let Err(error) = pty
                    .writer()
                    .write_all(b"\x1b[1;1R")
                    .and_then(|_| pty.writer().flush())
                {
                    write_error = Some(error.to_string());
                    break;
                }
            }
            if let Some(error) = write_error {
                break Err(error);
            }
            if !command_sent && requests > 0 {
                if let Err(error) = pty
                    .writer()
                    .write_all(command)
                    .and_then(|_| pty.writer().flush())
                {
                    break Err(error.to_string());
                }
                command_sent = true;
            }
            if has_cwd_marker(&output, &expected_cwd) {
                break pty.resize(120, 40).map_err(|error| error.to_string());
            }
            if output.len() > 64 * 1024 {
                break Err("PTY output exceeded the smoke-test limit".to_owned());
            }
        };

        let _ = pty.terminate();
        let reap_deadline = Instant::now() + Duration::from_secs(2);
        let reaped = loop {
            match pty.try_wait() {
                Ok(Some(_)) => break true,
                Ok(None) if Instant::now() < reap_deadline => {
                    thread::sleep(Duration::from_millis(10))
                }
                _ => break false,
            }
        };
        drop(pty);
        let reader_done = done_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        if reader_done {
            reader_thread.join().expect("PTY reader thread panicked");
        }
        for chunk in output_rx.try_iter().flatten() {
            output.extend_from_slice(&chunk);
        }
        assert!(
            observed.is_ok(),
            "local PTY failed: {observed:?}; captured output: {:?}",
            String::from_utf8_lossy(&output)
        );
        assert!(reaped, "local PTY child did not exit after termination");
        assert!(
            reader_done,
            "local PTY reader did not stop after closing the terminal"
        );
    }
}
