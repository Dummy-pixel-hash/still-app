//! Explicit, temporary Windows drive mounts for Agents projects.

use crate::core::StillError;

fn error(code: &str, message: &str) -> StillError {
    StillError::friendly(code, message)
}

fn safe_project(cwd: &str) -> bool {
    // The canonical POSIX path is passed as one Cygwin argv entry, never to a shell.
    cwd == "/"
        || cwd.strip_prefix('/').is_some_and(|tail| {
            cwd.len() <= 4096
                && !cwd.contains(['\\', '"', '\''])
                && !cwd.chars().any(char::is_control)
                && tail.split('/').all(|part| !matches!(part, "" | "." | ".."))
        })
}

fn windows_component(part: &str) -> bool {
    if part.is_empty()
        || part.ends_with([' ', '.'])
        || part.contains(['\\', ':', '<', '>', '|', '"', '?', '*'])
        || part.chars().any(char::is_control)
    {
        return false;
    }
    // Windows reserves device names even with a following extension.
    let stem = part
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) && !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| {
            matches!(
                n,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn project_relative<'a>(cwd: &str, path: Option<&'a str>) -> Result<&'a str, StillError> {
    let invalid = || {
        error(
            "explorer_path",
            "This path can’t be shown in Windows Explorer.",
        )
    };
    let Some(path) = path else {
        return Ok("");
    };
    if path.is_empty() || path.starts_with("//") || path.len() > 4096 {
        return Err(invalid());
    }
    let path = path
        .strip_suffix('/')
        .filter(|_| path != "/")
        .unwrap_or(path);
    let relative = if path.starts_with('/') {
        if path == cwd {
            return Ok("");
        }
        path.strip_prefix(cwd.trim_end_matches('/'))
            .and_then(|tail| tail.strip_prefix('/'))
            .ok_or_else(|| {
                error(
                    "explorer_outside_project",
                    "This path is outside the conversation’s project.",
                )
            })?
    } else {
        path.strip_prefix("./").unwrap_or(path)
    };
    // Keep the mounted Win32 path within Explorer's normal path limit. No device,
    // alternate stream, UNC, drive, traversal, or Windows normalization aliases.
    if relative.encode_utf16().count() > 256 || !relative.split('/').all(windows_component) {
        return Err(invalid());
    }
    Ok(relative)
}

#[cfg(windows)]
pub(crate) mod windows {
    use super::*;
    use crate::{
        commands::AppState,
        core::{LiveSession, SessionStatus},
    };
    use russh_sftp::{
        client::{SftpSession, error::Error as SftpError},
        protocol::StatusCode,
    };
    use serde::{Deserialize, Serialize};
    use std::{
        collections::HashMap,
        ffi::OsString,
        os::windows::{ffi::OsStringExt, fs::MetadataExt},
        path::{Component, PathBuf, Prefix},
        process::Stdio,
        ptr::{null, null_mut},
        sync::{Arc, OnceLock, Weak},
        time::{Duration, Instant},
    };
    use tokio::{
        io,
        process::Command,
        sync::{Mutex, oneshot},
        task::JoinHandle,
        time::{sleep, timeout},
    };
    use windows_sys::{
        Win32::{
            Storage::FileSystem::{
                FILE_ATTRIBUTE_REPARSE_POINT, GetLogicalDrives, GetVolumeInformationW,
            },
            System::{
                Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
                Registry::{
                    HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6432KEY,
                    RRF_SUBKEY_WOW6464KEY, RegGetValueW,
                },
            },
            UI::{
                Shell::{SHOpenFolderAndSelectItems, SHParseDisplayName, ShellExecuteW},
                WindowsAndMessaging::SW_SHOWNORMAL,
            },
        },
        core::w,
    };

    const IO_TIMEOUT: Duration = Duration::from_secs(8);
    const MOUNT_TIMEOUT: Duration = Duration::from_secs(10);
    const MAX_DRIVES: usize = 4;

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub(crate) struct ExplorerArgs {
        native_session_id: String,
        host_key: String,
        cwd: String,
        path: Option<String>,
        action: Action,
    }

    #[derive(Deserialize, PartialEq, Eq)]
    #[serde(rename_all = "camelCase")]
    enum Action {
        Status,
        Open,
        Mount,
        Disconnect,
    }

    #[derive(Serialize)]
    pub(crate) struct ExplorerResult {
        drive: Option<String>,
    }

    #[derive(Clone, Copy)]
    struct Drive {
        letter: u8,
        serial: u32,
    }

    impl Drive {
        fn name(self) -> String {
            format!("{}:", char::from(self.letter))
        }
        fn root(self) -> String {
            format!("{}\\", self.name())
        }

        fn is_owned(self) -> bool {
            let root = wide(&self.root());
            let mut serial = 0;
            // Never follow a reused drive letter into a different filesystem.
            let ok = unsafe {
                GetVolumeInformationW(
                    root.as_ptr(),
                    null_mut(),
                    0,
                    &mut serial,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    0,
                )
            };
            ok != 0 && serial == self.serial
        }
    }

    struct Mount {
        drive: Drive,
        owner: Weak<Mutex<LiveSession>>,
        stop: oneshot::Sender<()>,
        task: JoinHandle<()>,
    }

    type Mounts = HashMap<(String, String), Mount>;

    fn mounts() -> &'static Mutex<Mounts> {
        static MOUNTS: OnceLock<Mutex<Mounts>> = OnceLock::new();
        MOUNTS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    fn helper() -> Result<PathBuf, StillError> {
        // Use the machine installer registration, never PATH or a renderer-provided executable.
        for view in [RRF_SUBKEY_WOW6464KEY, RRF_SUBKEY_WOW6432KEY] {
            let mut buf = [0u16; 520];
            let mut bytes = std::mem::size_of_val(&buf) as u32;
            let result = unsafe {
                RegGetValueW(
                    HKEY_LOCAL_MACHINE,
                    w!("SOFTWARE\\SSHFS-Win"),
                    w!("InstallDir"),
                    RRF_RT_REG_SZ | view,
                    null_mut(),
                    buf.as_mut_ptr().cast(),
                    &mut bytes,
                )
            };
            if result != 0 {
                continue;
            }
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            let dir = PathBuf::from(OsString::from_wide(&buf[..len]));
            let mut parts = dir.components();
            if !matches!(parts.next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
                || parts.next() != Some(Component::RootDir)
                || !parts.all(|part| matches!(part, Component::Normal(_)))
            {
                continue;
            }
            let file = dir.join("bin").join("sshfs.exe");
            if file.is_file() {
                return Ok(file);
            }
        }
        Err(error(
            "explorer_install",
            "Install WinFsp and SSHFS-Win, then try again.",
        ))
    }

    async fn owner_for(
        state: &AppState,
        args: &ExplorerArgs,
    ) -> Result<Arc<Mutex<LiveSession>>, StillError> {
        let (host, port, user) = serde_json::from_str::<(String, u16, String)>(&args.host_key)
            .map_err(|_| error("explorer_scope", "Choose a remote project first."))?;
        let disconnected = || {
            error(
                "explorer_offline",
                "Connect to this project’s server before opening Explorer.",
            )
        };
        let owner = state
            .sessions
            .lock()
            .await
            .get(&args.native_session_id)
            .cloned()
            .ok_or_else(disconnected)?;
        let session = owner.lock().await;
        if !session.config.ssh_only
            || session.status != SessionStatus::Live
            || session.shutdown_tx.is_none()
        {
            return Err(disconnected());
        }
        if session.config.host.to_lowercase() != host
            || session.config.port != port
            || session.config.username != user
        {
            return Err(error(
                "explorer_scope",
                "The connection does not belong to this project’s server and account.",
            ));
        }
        drop(session);
        Ok(owner)
    }

    async fn require_same_owner(
        state: &AppState,
        args: &ExplorerArgs,
        owner: &Arc<Mutex<LiveSession>>,
    ) -> Result<(), StillError> {
        if Arc::ptr_eq(owner, &owner_for(state, args).await?) {
            return Ok(());
        }
        Err(error(
            "explorer_offline",
            "The SSH connection changed. Open Explorer again.",
        ))
    }

    fn sftp_failure(failure: SftpError) -> StillError {
        match failure {
            SftpError::Status(status) if status.status_code == StatusCode::NoSuchFile => error(
                "explorer_missing",
                "This path no longer exists on the server.",
            ),
            SftpError::Status(status) if status.status_code == StatusCode::PermissionDenied => {
                error(
                    "explorer_permission",
                    "This account cannot access the remote path.",
                )
            }
            _ => error(
                "explorer_sftp",
                "Could not check the remote path over SFTP.",
            ),
        }
    }

    /// Check both names through SFTP, not the SSH shell or the local filesystem.
    /// A chat link never follows a symlink or opens a special file.
    async fn inspect(args: &ExplorerArgs, relative: &str) -> Result<bool, StillError> {
        let result = timeout(IO_TIMEOUT, async {
            let channel = crate::ssh_worker::open_explorer_sftp(&args.native_session_id)
                .await
                .map_err(|_| {
                    error(
                        "explorer_sftp",
                        "The server did not open an SFTP channel. Check that SFTP is enabled.",
                    )
                })?;
            let sftp = SftpSession::new(channel.into_stream())
                .await
                .map_err(sftp_failure)?;
            let result = async {
                // Permission or transient I/O errors should fail this open, not
                // invalidate a writable mount that another app may be using.
                if sftp.canonicalize(&args.cwd).await.map_err(sftp_failure)? != args.cwd
                    || !sftp
                        .symlink_metadata(&args.cwd)
                        .await
                        .map_err(sftp_failure)?
                        .file_type()
                        .is_dir()
                {
                    return Err(error(
                        "explorer_project",
                        "The remote project folder changed. Choose it again in Still.",
                    ));
                }
                if relative.is_empty() {
                    return Ok(true);
                }
                let path = format!("{}/{relative}", args.cwd.trim_end_matches('/'));
                if sftp.canonicalize(&path).await.map_err(sftp_failure)? != path {
                    return Err(error(
                        "explorer_symlink",
                        "Explorer links don’t follow symbolic links.",
                    ));
                }
                let kind = sftp
                    .symlink_metadata(&path)
                    .await
                    .map_err(sftp_failure)?
                    .file_type();
                if kind.is_dir() || kind.is_file() {
                    Ok(kind.is_dir())
                } else {
                    Err(error(
                        "explorer_path",
                        "Only regular files and folders can be shown in Explorer.",
                    ))
                }
            }
            .await;
            let _ = sftp.close().await;
            result
        })
        .await;
        result.map_err(|_| {
            error(
                "explorer_timeout",
                "The server took too long to check the remote path.",
            )
        })?
    }

    async fn connection_ended(owner: &Weak<Mutex<LiveSession>>) {
        loop {
            let Some(owner) = owner.upgrade() else {
                return;
            };
            let session = owner.lock().await;
            if session.status != SessionStatus::Live || session.shutdown_tx.is_none() {
                return;
            }
            drop(session);
            drop(owner);
            sleep(Duration::from_millis(500)).await;
        }
    }

    async fn start_mount(
        state: &AppState,
        args: &ExplorerArgs,
        owner: &Arc<Mutex<LiveSession>>,
        active: &Mounts,
    ) -> Result<Mount, StillError> {
        if active.len() >= MAX_DRIVES {
            return Err(error(
                "explorer_drives",
                "Disconnect another Still drive before mounting this project.",
            ));
        }
        let in_use = unsafe { GetLogicalDrives() };
        let letter = (b'D'..=b'Z')
            .rev()
            .find(|&letter| {
                in_use != 0
                    && in_use & (1 << (letter - b'A')) == 0
                    && !active.values().any(|m| m.drive.letter == letter)
            })
            .ok_or_else(|| {
                error(
                    "explorer_drives",
                    "There’s no free drive letter for this project.",
                )
            })?;
        let drive = Drive {
            letter,
            serial: (uuid::Uuid::new_v4().as_u128() as u32).max(1),
        };
        let helper = helper()?;
        let stream = timeout(
            IO_TIMEOUT,
            crate::ssh_worker::open_explorer_sftp(&args.native_session_id),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| {
            error(
                "explorer_sftp",
                "Could not open the project’s SFTP channel.",
            )
        })?
        .into_stream(); // closes the channel on early return, including a helper startup failure
        require_same_owner(state, args, owner).await?;

        // SSHFS-Win's regular UNC mapper bypasses host verification. Passive mode
        // instead exchanges *only SFTP packets* over these private pipes and does
        // not start SSH. No host, password, key file, or listener is handed to it.
        // `slave` is the flag in the stable SSHFS-Win release; newer builds alias it.
        let opts = format!(
            "slave,ssh_command=/bin/false,uid=-1,gid=-1,umask=077,dir_cache=no,sshfs_sync,volname=Still Remote,VolumeSerialNumber={:08x}",
            drive.serial
        );
        let mut child = Command::new(&helper)
            .current_dir(helper.parent().expect("installer bin directory"))
            .env("CYGWIN", "noglob")
            .args(["-f", "-o", &opts, &format!("still:{}", args.cwd), &drive.name()])
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
            .kill_on_drop(true).spawn()
            .map_err(|_| error("explorer_start", "Could not start SSHFS-Win. Check that it is installed for this Windows device."))?;
        let (stop, cancel) = oneshot::channel();
        let owner = Arc::downgrade(owner);
        let lifetime = owner.clone();
        let task = tokio::spawn(async move {
            let mut input = child.stdin.take().expect("piped stdin");
            let mut output = child.stdout.take().expect("piped stdout");
            let (mut read, mut write) = io::split(stream);
            tokio::select! {
                _ = cancel => {},
                _ = connection_ended(&lifetime) => {},
                _ = child.wait() => {},
                _ = io::copy(&mut read, &mut input) => {},
                _ = io::copy(&mut output, &mut write) => {},
            }
            drop((read, write, input, output));
            // Closing the pipes normally gives SSHFS EOF and time to unmount.
            // Kill only this owned child if it doesn't leave promptly.
            if timeout(Duration::from_secs(2), child.wait()).await.is_err() {
                let _ = child.kill().await;
            }
        });
        let mount = Mount {
            drive,
            owner,
            stop,
            task,
        };
        let deadline = Instant::now() + MOUNT_TIMEOUT;
        while Instant::now() < deadline && !mount.task.is_finished() {
            if unsafe { GetLogicalDrives() } & (1 << (letter - b'A')) != 0 {
                if matches!(
                    timeout(
                        deadline.saturating_duration_since(Instant::now()),
                        tokio::task::spawn_blocking(move || drive.is_owned())
                    )
                    .await,
                    Ok(Ok(true))
                ) {
                    return Ok(mount);
                }
                // The letter can be published before the filesystem can answer
                // volume queries. Only the matching serial counts as ready.
            }
            sleep(Duration::from_millis(100)).await;
        }
        // Dropping the stop sender also tears down a partially started mount.
        Err(error(
            "explorer_mount",
            "The drive did not mount. Check that WinFsp is running and SSHFS-Win is supported on this device.",
        ))
    }

    fn reveal(
        drive: Drive,
        relative: &str,
        directory: bool,
        deadline: Instant,
    ) -> Result<(), StillError> {
        if !drive.is_owned() {
            return Err(error(
                "explorer_drive_gone",
                "The remote drive is no longer available. Open the project again.",
            ));
        }
        let mut path = PathBuf::from(drive.root());
        for part in relative.split('/').filter(|part| !part.is_empty()) {
            path.push(part);
            if std::fs::symlink_metadata(&path)
                .map(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
                .unwrap_or(true)
            {
                return Err(error(
                    "explorer_missing",
                    "This path is no longer available on the mounted drive.",
                ));
            }
        }
        if !std::fs::metadata(&path).is_ok_and(|meta| {
            if directory {
                meta.is_dir()
            } else {
                meta.is_file()
            }
        }) {
            return Err(error(
                "explorer_missing",
                "This path is no longer available on the mounted drive.",
            ));
        }
        if !drive.is_owned() {
            return Err(error(
                "explorer_drive_gone",
                "The remote drive is no longer available. Open the project again.",
            ));
        }
        if Instant::now() >= deadline {
            return Err(error(
                "explorer_timeout",
                "Windows Explorer took too long to respond.",
            ));
        }
        let path = wide(&path.to_string_lossy());
        let failed = || {
            error(
                "explorer_open",
                "Windows couldn’t show this path in Explorer.",
            )
        };
        // COM belongs to this blocking thread. Files are selected, never handed
        // to ShellExecute or their default handler (including scripts/shortcuts).
        unsafe {
            if CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) < 0 {
                return Err(failed());
            }
            let opened = if directory {
                ShellExecuteW(
                    null_mut(),
                    w!("explore"),
                    path.as_ptr(),
                    null(),
                    null(),
                    SW_SHOWNORMAL,
                ) as isize
                    > 32
            } else {
                let mut item = null_mut();
                let found = SHParseDisplayName(path.as_ptr(), null_mut(), &mut item, 0, null_mut())
                    >= 0
                    && !item.is_null();
                let opened = found
                    && Instant::now() < deadline
                    && SHOpenFolderAndSelectItems(item, 0, null(), 0) >= 0;
                CoTaskMemFree(item.cast());
                opened
            };
            CoUninitialize();
            if opened { Ok(()) } else { Err(failed()) }
        }
    }

    #[tauri::command]
    pub(crate) async fn still_agent_explorer(
        window: tauri::WebviewWindow,
        state: tauri::State<'_, AppState>,
        args: ExplorerArgs,
    ) -> Result<ExplorerResult, StillError> {
        if window.label() != "main" || !safe_project(&args.cwd) {
            return Err(error(
                "explorer_project",
                "Choose a canonical remote project folder in Still first.",
            ));
        }
        let relative = project_relative(&args.cwd, args.path.as_deref())?;
        let owner = owner_for(&state, &args).await?;
        let key = (args.native_session_id.clone(), args.cwd.clone());
        let mut active = mounts().lock().await;
        active.retain(|_, mount| !mount.task.is_finished());
        let same_owner = |mount: &Mount| mount.owner.ptr_eq(&Arc::downgrade(&owner));
        if active.get(&key).is_some_and(|mount| !same_owner(mount)) {
            active.remove(&key);
        }

        match args.action {
            Action::Status => {
                return Ok(ExplorerResult {
                    drive: active.get(&key).map(|mount| mount.drive.name()),
                });
            }
            Action::Disconnect => {
                if let Some(mount) = active.remove(&key) {
                    let _ = mount.stop.send(());
                    let _ = mount.task.await;
                }
                return Ok(ExplorerResult { drive: None });
            }
            Action::Open if !active.contains_key(&key) => {
                return Err(error(
                    "explorer_needs_mount",
                    "Mount this project before opening it in Explorer.",
                ));
            }
            _ => {}
        }

        let directory = match inspect(&args, relative).await {
            Ok(directory) => directory,
            Err(failure) => {
                if failure.code == "explorer_project" {
                    active.remove(&key);
                }
                return Err(failure);
            }
        };
        require_same_owner(&state, &args, &owner).await?;
        let started = if !active.contains_key(&key) {
            let mount = start_mount(&state, &args, &owner, &active).await?;
            active.insert(key.clone(), mount);
            true
        } else {
            false
        };
        let result: Result<ExplorerResult, StillError> = async {
            require_same_owner(&state, &args, &owner).await?;
            let drive = active[&key].drive;
            let relative = relative.to_owned();
            let deadline = Instant::now() + IO_TIMEOUT;
            timeout(
                IO_TIMEOUT,
                tokio::task::spawn_blocking(move || reveal(drive, &relative, directory, deadline)),
            )
            .await
            .map_err(|_| {
                error(
                    "explorer_timeout",
                    "Windows Explorer took too long to respond.",
                )
            })?
            .map_err(|_| {
                error(
                    "explorer_open",
                    "Windows couldn’t show this path in Explorer.",
                )
            })??;
            Ok(ExplorerResult {
                drive: Some(drive.name()),
            })
        }
        .await;
        if let Err(ref e) = result {
            if started || e.code == "explorer_drive_gone" {
                active.remove(&key);
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_roots_are_canonical_posix_arguments() {
        for project in ["/", "/home/dev/Build tools", "/home/dev/日本語"] {
            assert!(safe_project(project), "{project}");
        }
        for project in [
            "~/app",
            "//host/share",
            "/srv/a/../b",
            "/srv/./app",
            "/srv//app",
            "/srv/app/",
            "/srv/a\nb",
            "/srv/a\"b",
            "/srv/a\\b",
        ] {
            assert!(!safe_project(project), "{project}");
        }
    }

    #[test]
    fn only_project_paths_can_be_translated_to_win32() {
        for path in ["src/a.ts", "./src/a.ts", "/srv/app/src/a.ts"] {
            assert_eq!(
                project_relative("/srv/app", Some(path)).unwrap(),
                "src/a.ts"
            );
        }
        assert_eq!(project_relative("/srv/app", Some("/srv/app/")).unwrap(), "");
        assert_eq!(
            project_relative("/", Some("/home/dev")).unwrap(),
            "home/dev"
        );
        assert_eq!(
            project_relative("/srv/app", Some("src/New note #2.md")).unwrap(),
            "src/New note #2.md"
        );
        for path in [
            "/srv/app-other/a",
            "/etc/passwd",
            "./../a",
            "src/../src/a",
            "src/./a",
            "//server/share",
            "\\\\server\\share",
            "C:/Windows",
            "src/app:secret",
            "src/NUL.md",
            "src/COM¹.txt",
            "src/CoN .txt",
            "src/docs. ",
            "src/a.",
            "src/a?",
            "src/a\0b",
        ] {
            assert!(project_relative("/srv/app", Some(path)).is_err(), "{path}");
        }
    }
}
