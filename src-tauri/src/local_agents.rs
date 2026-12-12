//! Private, loopback-only host for the portable workspace. The CLI never sees
//! Still's SSH credentials or another T3 installation's data directory.
use std::{fs, net::TcpListener, path::Path, process::Stdio, time::Duration};
use tauri::Manager;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    sync::Mutex,
    time::timeout,
};

const START_TIMEOUT: Duration = Duration::from_secs(40);

#[derive(Default)]
pub struct LocalAgents(Mutex<Option<Host>>);

struct Host {
    child: Child,
    port: u16,
    #[cfg(windows)]
    _job: std::os::windows::io::OwnedHandle,
    _lock: fs::File,
}

#[cfg(windows)]
fn own_process_tree(child: &Child) -> std::io::Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::JobObjects::*;
    let process = child
        .raw_handle()
        .ok_or_else(std::io::Error::last_os_error)?;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // The job is unnamed and non-inheritable. Only our spawned tree belongs to
    // it, so even an abrupt exit cannot leave its listener and providers behind.
    unsafe {
        let raw = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if raw.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(raw);
        if SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of_val(&limits) as u32,
        ) == 0
            || AssignProcessToJobObject(job.as_raw_handle(), process) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(job)
    }
}

// A saved T3 environment identifies its route by origin. Never silently swap
// ports on restart or pair to a different service occupying the saved port.
fn local_port(base: &Path) -> Result<u16, &'static str> {
    let path = base.join("loopback-port");
    match fs::read_to_string(&path) {
        Ok(value) => value
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|p| *p > 1023)
            .ok_or("invalidPort"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let socket =
                TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).map_err(|_| "portBusy")?;
            let port = socket.local_addr().map_err(|_| "portBusy")?.port();
            fs::write(path, port.to_string()).map_err(|_| "storage")?;
            Ok(port)
        }
        Err(_) => Err("storage"),
    }
}

fn pairing_link(line: &str, port: u16) -> Option<String> {
    let text = line.trim();
    let link = text
        .strip_prefix("pairingUrl: ")
        .or_else(|| text.strip_prefix("Pairing URL: "))?;
    let token = link.strip_prefix(&format!("http://127.0.0.1:{port}/pair#token="))?;
    if token.is_empty()
        || token.len() > 4096
        || token.contains(['&', '?', '#'])
        || token.contains(char::is_whitespace)
    {
        return None;
    }
    Some(link.to_owned())
}

fn command(exe: &Path, base: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.current_dir(base)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (name, _) in std::env::vars_os() {
        if name
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("T3CODE_")
        {
            cmd.env_remove(name);
        }
    }
    cmd.env_remove("VITE_DEV_SERVER_URL")
        .env_remove("NODE_OPTIONS")
        .env("T3CODE_HOME", base)
        .env("T3CODE_AUTO_BOOTSTRAP_PROJECT_FROM_CWD", "false");
    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    cmd
}

impl LocalAgents {
    async fn start(
        &self,
        exe: &Path,
        base: &Path,
        pair: bool,
    ) -> Result<Option<String>, &'static str> {
        let mut state = self.0.lock().await;
        if let Some(host) = state.as_mut() {
            if host.child.try_wait().map_err(|_| "start")?.is_none() {
                if !pair {
                    return Ok(None);
                }
                // A user explicitly reconnecting after removal needs a fresh, single-use link.
                let output = timeout(
                    START_TIMEOUT,
                    command(exe, base)
                        .args(["pair", "--ttl", "2m", "--base-dir"])
                        .arg(base)
                        .output(),
                )
                .await
                .map_err(|_| "timeout")?
                .map_err(|_| "pair")?;
                if !output.status.success() {
                    return Err("pair");
                }
                return String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .find_map(|line| pairing_link(line, host.port))
                    .map(Some)
                    .ok_or("pair");
            }
            *state = None;
        }
        if !exe.is_file() {
            return Err("missing");
        }
        fs::create_dir_all(base).map_err(|_| "storage")?;
        let lock = fs::File::options()
            .create(true)
            .write(true)
            .truncate(false)
            .open(base.join("still.lock"))
            .map_err(|_| "storage")?;
        lock.try_lock().map_err(|_| "busy")?;
        let port = local_port(base)?;
        let mut child = command(exe, base)
            .args([
                "--mode",
                "web",
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--no-browser",
                "--base-dir",
            ])
            .arg(base)
            .spawn()
            .map_err(|_| "start")?;
        #[cfg(windows)]
        let job = own_process_tree(&child).map_err(|_| "start")?;
        let mut lines = BufReader::new(child.stdout.take().ok_or("start")?).lines();
        let link = timeout(START_TIMEOUT, async {
            while let Some(line) = lines.next_line().await.map_err(|_| "start")? {
                if let Some(link) = pairing_link(&line, port) {
                    return Ok(link);
                }
            }
            Err("start")
        })
        .await
        .map_err(|_| "timeout")??;
        // Drain output without logging it, even when the panel is closed.
        tokio::spawn(async move {
            let _ = tokio::io::copy(&mut lines.into_inner(), &mut tokio::io::sink()).await;
        });
        *state = Some(Host {
            child,
            port,
            #[cfg(windows)]
            _job: job,
            _lock: lock,
        });
        Ok(pair.then_some(link))
    }
}

#[tauri::command]
pub async fn still_local_agents(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, LocalAgents>,
    pair: bool,
) -> Result<Option<String>, &'static str> {
    if !cfg!(windows)
        || window.label() != "main"
        || window.config().identifier != "dev.still.workspace.preview"
    {
        return Err("unavailable");
    }
    let exe = window
        .path()
        .resource_dir()
        .map_err(|_| "missing")?
        .join("still-local/t3.exe");
    let base = window
        .path()
        .app_local_data_dir()
        .map_err(|_| "storage")?
        .join("local-agents");
    state.start(&exe, &base, pair).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_accepts_the_requested_loopback_endpoint() {
        for marker in ["  pairingUrl: ", "Pairing URL: "] {
            let link = "http://127.0.0.1:14001/pair#token=test";
            assert_eq!(
                pairing_link(&format!("{marker}{link}"), 14001).as_deref(),
                Some(link)
            );
        }
        for value in [
            "http://127.0.0.1:14000/pair#token=test",
            "http://remote:14001/pair#token=test",
            "http://127.0.0.1:14001/pair#token=",
            "http://127.0.0.1:14001/pair#token=x&host=wrong",
        ] {
            assert!(pairing_link(&format!("pairingUrl: {value}"), 14001).is_none());
        }
    }

    #[tokio::test]
    async fn packaged_host_starts_repairs_and_reuses_the_same_origin() {
        let Some(exe) = std::env::var_os("STILL_TEST_T3_EXE") else {
            return;
        };
        let exe = Path::new(&exe);
        let base = std::env::temp_dir().join(format!("still-host-{}", uuid::Uuid::new_v4()));
        let state = LocalAgents::default();
        let first = state.start(exe, &base, true).await.unwrap().unwrap();
        assert!(state.start(exe, &base, false).await.unwrap().is_none());
        let next = state.start(exe, &base, true).await.unwrap().unwrap();
        assert!(first != next, "pairing must issue a fresh credential");
        assert_eq!(first.split('#').next(), next.split('#').next());
        let mut host = state.0.lock().await.take().unwrap();
        host.child.kill().await.unwrap();
        drop(host);
        assert!(state.start(exe, &base, false).await.unwrap().is_none());
        let mut host = state.0.lock().await.take().unwrap();
        assert_eq!(host.port, local_port(&base).unwrap());
        host.child.kill().await.unwrap();
        drop(host);
        let _ = fs::remove_dir_all(base);
    }
}
