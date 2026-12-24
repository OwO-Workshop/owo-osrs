// SPDX-License-Identifier: Apache-2.0

//! Tiers 2–5 integration, adversarial, and real hermetic `owod` + `owo` CLI + `owo mcp`
//! Control Parity (`PROG-104`) conformance suite for `owo-osrsd` and `--bridge-stdio`.
//!
//! Strictly hermetic: never touches live `~/.owo/global/run/owod.sock`, `/Applications`,
//! or `~/.runelite`, and never launches real RuneLite or requires a Jagex login.

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::env;
use std::fs::{self, File, Permissions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use owo_osrsd::capture::{MAX_PNG_BYTES, PNG_MAGIC};
use owo_osrsd::daemon::{ReconnectConfig, connect_and_run_with_shutdown};
use owo_osrsd::launcher::{BRIDGE_PLUGIN_JAR_NAME, LauncherConfig};
use owo_osrsd::service::{OSRS_TOOL_NAMES, OsrsService};
use owo_osrsd::state::{OSRS_SERVICE_ID, OSRS_SESSION_STATE_KEY, OSRS_STATE_MAX_BYTES};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::time::{sleep, timeout};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);
const CLI_CMD_TIMEOUT: Duration = Duration::from_secs(12);
const MCP_RPC_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone)]
struct OwoBinaries {
    owod: PathBuf,
    owo: PathBuf,
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111) != 0
}

fn find_in_path(binary_name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(binary_name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn candidate_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    // Prefer sibling debug builds so unsigned `cargo test` peers connect without Team-ID rejection.
    for profile in ["debug", "release"] {
        for ancestor in manifest_dir.ancestors().skip(1).take(4) {
            for repo_name in ["owo-core-v2", "owo-core"] {
                dirs.push(ancestor.join(repo_name).join("target").join(profile));
            }
        }
    }

    if let Some(owo_home) = env::var_os("OWO_HOME").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(owo_home).join("global/releases/current/bin"));
    }
    if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(home).join(".owo/global/releases/current/bin"));
    }
    dirs
}

fn find_companion_binary(anchor: &Path, companion_name: &str) -> Option<PathBuf> {
    if let Some(sibling) = anchor
        .parent()
        .map(|p| p.join(companion_name))
        .filter(|p| is_executable_file(p))
    {
        return Some(sibling);
    }
    for dir in candidate_bin_dirs() {
        let candidate = dir.join(companion_name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    find_in_path(companion_name)
}

fn parse_explicit_bin_env(var_name: &str) -> TestResult<Option<PathBuf>> {
    let Some(raw) = env::var_os(var_name).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let path = PathBuf::from(raw);
    if !is_executable_file(&path) {
        return Err(format!(
            "{var_name} is set to '{}' which is not an executable file",
            path.display()
        )
        .into());
    }
    Ok(Some(path))
}

fn resolve_owod_and_owo_bins() -> TestResult<Option<OwoBinaries>> {
    let env_owod = parse_explicit_bin_env("OWOD_BIN")?;
    let env_owo = parse_explicit_bin_env("OWO_BIN")?;

    match (env_owod, env_owo) {
        (Some(owod), Some(owo)) => Ok(Some(OwoBinaries { owod, owo })),
        (Some(owod), None) => Ok(find_companion_binary(&owod, "owo").map(|owo| OwoBinaries {
            owod,
            owo,
        })),
        (None, Some(owo)) => Ok(find_companion_binary(&owo, "owod").map(|owod| OwoBinaries {
            owod,
            owo,
        })),
        (None, None) => {
            for dir in candidate_bin_dirs() {
                let owod = dir.join("owod");
                let owo = dir.join("owo");
                if is_executable_file(&owod) && is_executable_file(&owo) {
                    return Ok(Some(OwoBinaries { owod, owo }));
                }
            }
            let Some(owod) = find_in_path("owod") else {
                return Ok(None);
            };
            let Some(owo) = find_in_path("owo") else {
                return Ok(None);
            };
            Ok(Some(OwoBinaries { owod, owo }))
        }
    }
}

fn require_conformance_env_enabled() -> bool {
    env::var("OWO_REQUIRE_OWOD_CONFORMANCE")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

fn require_owod_and_owo_bins() -> TestResult<Option<OwoBinaries>> {
    if let Some(bins) = resolve_owod_and_owo_bins()? {
        return Ok(Some(bins));
    }
    let msg = "owod/owo binaries not found (checked OWOD_BIN/OWO_BIN, sibling owo-core target/{debug,release}, $OWO_HOME/global/releases/current/bin, PATH)";
    if require_conformance_env_enabled() {
        return Err(msg.into());
    }
    eprintln!("SKIP owod_conformance: {msg}");
    Ok(None)
}

/// Hermetic isolated `OWO_HOME` (`0700` layout) keeping `owod.sock` under macOS 104 B `SUN_LEN`.
struct TempOwoHome {
    root: PathBuf,
    data_dir: PathBuf,
    sock: PathBuf,
    logs_dir: PathBuf,
    runelite_home: PathBuf,
    repo_dir: PathBuf,
    bin_dir: PathBuf,
}

impl TempOwoHome {
    fn new(label: &str) -> TestResult<Self> {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(format!("/tmp/owos-{label}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for rel in [
            "",
            "global",
            "global/run",
            "global/captures",
            "global/db",
            "global/components",
            "logs",
            "bin",
            "runelite",
            "runelite/repository2",
        ] {
            let dir = if rel.is_empty() {
                root.clone()
            } else {
                root.join(rel)
            };
            fs::create_dir_all(&dir)?;
            fs::set_permissions(&dir, Permissions::from_mode(0o700))?;
        }
        let data_dir = root.join("global");
        let sock = root.join("global/run/owod.sock");
        let logs_dir = root.join("logs");
        let runelite_home = root.join("runelite");
        let repo_dir = root.join("runelite/repository2");
        let bin_dir = root.join("bin");
        fs::write(repo_dir.join("runelite-client.jar"), b"PK\x03\x04stub-rl")?;
        Ok(Self {
            root,
            data_dir,
            sock,
            logs_dir,
            runelite_home,
            repo_dir,
            bin_dir,
        })
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    fn sock(&self) -> &Path {
        &self.sock
    }

    fn create_log_file(&self, name: &str) -> TestResult<(PathBuf, File)> {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = self.logs_dir.join(format!("{name}-{seq}.log"));
        let file = File::create(&path)?;
        Ok((path, file))
    }

    fn write_executable(&self, name: &str, script: &str) -> TestResult<PathBuf> {
        let path = self.bin_dir.join(name);
        fs::write(&path, script)?;
        fs::set_permissions(&path, Permissions::from_mode(0o700))?;
        Ok(path)
    }
}

impl Drop for TempOwoHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct ChildGuard {
    name: &'static str,
    child: Option<Child>,
    reaped: bool,
    stderr_log: Option<PathBuf>,
}

impl ChildGuard {
    fn new(name: &'static str, child: Child, stderr_log: Option<PathBuf>) -> Self {
        Self {
            name,
            child: Some(child),
            reaped: false,
            stderr_log,
        }
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.reaped {
            return Ok(None);
        }
        match self.child.as_mut() {
            Some(c) => {
                let st = c.try_wait()?;
                if st.is_some() {
                    self.reaped = true;
                }
                Ok(st)
            }
            None => Ok(None),
        }
    }

    fn read_stderr_lossy(&self) -> String {
        let Some(ref path) = self.stderr_log else {
            return String::new();
        };
        fs::read(path)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default()
    }

    async fn stop_gracefully(mut self) -> TestResult<ExitStatus> {
        let mut child = self
            .child
            .take()
            .ok_or_else(|| format!("{} already stopped", self.name))?;
        if self.reaped {
            return Err(format!("{} already exited and reaped", self.name).into());
        }
        if let Some(status) = child.try_wait()? {
            self.reaped = true;
            return Ok(status);
        }
        let pid = i32::try_from(child.id())?;
        if pid > 0 {
            // SAFETY: Sending SIGTERM to our own live, unreaped child process PID.
            let _ = unsafe { libc::kill(pid, libc::SIGTERM) };
        }
        let status = tokio::task::spawn_blocking(move || {
            for _ in 0..80 {
                if let Some(st) = child.try_wait()? {
                    return Ok::<_, io::Error>(st);
                }
                thread::sleep(Duration::from_millis(50));
            }
            let _ = child.kill();
            child.wait()
        })
        .await??;
        self.reaped = true;
        Ok(status)
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.reaped {
            return;
        }
        if let Some(mut child) = self.child.take() {
            if matches!(child.try_wait(), Ok(Some(_))) {
                self.reaped = true;
                return;
            }
            if let Ok(pid) = i32::try_from(child.id())
                && pid > 0
            {
                // SAFETY: Sending SIGTERM to our own live, unreaped child during teardown.
                unsafe {
                    let _ = libc::kill(pid, libc::SIGTERM);
                }
            }
            for _ in 0..20 {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    self.reaped = true;
                    return;
                }
                thread::sleep(Duration::from_millis(25));
            }
            let _ = child.kill();
            let _ = child.wait();
            self.reaped = true;
        }
    }
}

struct CmdResult {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

async fn run_command_with_timeout(
    mut cmd: Command,
    owo_home: &TempOwoHome,
    label: &str,
    limit: Duration,
) -> TestResult<CmdResult> {
    let (out_path, out_file) = owo_home.create_log_file(&format!("{label}-out"))?;
    let (err_path, err_file) = owo_home.create_log_file(&format!("{label}-err"))?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file));

    let label_owned = label.to_owned();
    let status = tokio::task::spawn_blocking(move || -> Result<ExitStatus, io::Error> {
        let mut child = cmd.spawn()?;
        let deadline = Instant::now() + limit;
        loop {
            if let Some(st) = child.try_wait()? {
                return Ok(st);
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "command '{label_owned}' timed out after {}s",
                        limit.as_secs()
                    ),
                ));
            }
            thread::sleep(Duration::from_millis(10));
        }
    })
    .await??;

    Ok(CmdResult {
        status,
        stdout: fs::read(&out_path)?,
        stderr: fs::read(&err_path)?,
    })
}

async fn spawn_real_owod(bins: &OwoBinaries, owo_home: &TempOwoHome) -> TestResult<ChildGuard> {
    let (stderr_path, stderr_file) = owo_home.create_log_file("owod-stderr")?;
    let child = Command::new(&bins.owod)
        .args(["serve", "--data-dir"])
        .arg(owo_home.data_dir())
        .arg("--socket")
        .arg(owo_home.sock())
        .env("OWO_HOME", owo_home.root())
        .env("OWO_LAUNCHCTL", "forbid")
        .env("OWO_APP_BUNDLE_DIRS", "")
        .env_remove("OWO_CTL_SOCK")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file))
        .spawn()?;
    let mut guard = ChildGuard::new("owod", child, Some(stderr_path));

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(status) = guard.try_wait()? {
            let stderr = guard.read_stderr_lossy();
            return Err(format!("owod exited prematurely ({status}): {stderr}").into());
        }
        if StdUnixStream::connect(owo_home.sock()).is_ok() {
            return Ok(guard);
        }
        sleep(Duration::from_millis(25)).await;
    }

    let stderr = guard.read_stderr_lossy();
    let _ = guard.stop_gracefully().await;
    Err(format!(
        "timed out waiting for owod socket at {}: {stderr}",
        owo_home.sock().display()
    )
    .into())
}

async fn run_owo_cli(
    bins: &OwoBinaries,
    owo_home: &TempOwoHome,
    args: &[&str],
) -> TestResult<CmdResult> {
    let mut cmd = Command::new(&bins.owo);
    cmd.args(args)
        .env("OWO_HOME", owo_home.root())
        .env("OWO_CTL_SOCK", owo_home.sock())
        .env("OWO_LAUNCHCTL", "forbid")
        .env("OWO_APP_BUNDLE_DIRS", "");
    run_command_with_timeout(cmd, owo_home, "owo-cli", CLI_CMD_TIMEOUT).await
}

async fn run_owo_cli_json(
    bins: &OwoBinaries,
    owo_home: &TempOwoHome,
    args: &[&str],
) -> TestResult<Value> {
    let out = run_owo_cli(bins, owo_home, args).await?;
    if !out.status.success() {
        return Err(format!(
            "owo {:?} failed ({}): stdout={} stderr={}",
            args,
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    let val: Value = serde_json::from_slice(&out.stdout).map_err(|err| {
        format!(
            "owo {:?} returned non-JSON stdout ({err}): {}",
            args,
            String::from_utf8_lossy(&out.stdout)
        )
    })?;
    Ok(val)
}

async fn enable_osrs_plugin(bins: &OwoBinaries, owo_home: &TempOwoHome) -> TestResult {
    let out = run_owo_cli(
        bins,
        owo_home,
        &["config", "set", "plugins.enabled=[\"osrs\"]"],
    )
    .await?;
    if !out.status.success() {
        return Err(format!(
            "owo config set plugins.enabled failed ({}): stdout={} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(())
}

async fn wait_for_osrs_service_online(
    bins: &OwoBinaries,
    owo_home: &TempOwoHome,
) -> TestResult<Value> {
    enable_osrs_plugin(bins, owo_home).await?;
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut last_err = String::new();
    while Instant::now() < deadline {
        match run_owo_cli_json(bins, owo_home, &["--discover", OSRS_SERVICE_ID]).await {
            Ok(val) => {
                let has_osrs = val["services"]
                    .as_array()
                    .is_some_and(|arr| arr.iter().any(|s| s["service_id"] == json!(OSRS_SERVICE_ID)));
                if has_osrs {
                    return Ok(val);
                }
                last_err = format!("discover returned without osrs: {val}");
            }
            Err(err) => {
                last_err = err.to_string();
            }
        }
        sleep(Duration::from_millis(50)).await;
    }
    Err(format!("timed out waiting for osrs service online: {last_err}").into())
}

async fn wait_for_state_predicate<F>(
    bins: &OwoBinaries,
    owo_home: &TempOwoHome,
    mut predicate: F,
) -> TestResult<Value>
where
    F: FnMut(&Value) -> bool,
{
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last = Value::Null;
    while Instant::now() < deadline {
        if let Ok(state_resp) =
            run_owo_cli_json(bins, owo_home, &["--state", OSRS_SERVICE_ID, OSRS_SESSION_STATE_KEY])
                .await
        {
            if let Some(entry) = state_resp["entries"].as_array().and_then(|arr| arr.first())
                && predicate(entry)
            {
                return Ok(state_resp);
            }
            last = state_resp;
        }
        sleep(Duration::from_millis(40)).await;
    }
    Err(format!("timed out waiting for osrs.session predicate; last={last}").into())
}

fn synthetic_valid_png(width: u32, height: u32) -> Vec<u8> {
    fn push_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
        let len = u32::try_from(data.len()).unwrap_or(0);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(chunk_type);
        out.extend_from_slice(data);
        let mut crc_in = Vec::with_capacity(4 + data.len());
        crc_in.extend_from_slice(chunk_type);
        crc_in.extend_from_slice(data);
        let crc = owo_ctl::crc32(&crc_in);
        out.extend_from_slice(&crc.to_be_bytes());
    }

    let mut out = Vec::new();
    out.extend_from_slice(&PNG_MAGIC);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    push_chunk(&mut out, b"IHDR", &ihdr);
    push_chunk(
        &mut out,
        b"IDAT",
        &[0x78, 0x9c, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01],
    );
    push_chunk(&mut out, b"IEND", &[]);
    out
}

fn write_sync_u32_json(writer: &mut impl Write, val: &Value) -> TestResult {
    let bytes = serde_json::to_vec(val)?;
    let len = u32::try_from(bytes.len())?;
    writer.write_all(&len.to_be_bytes())?;
    writer.write_all(&bytes)?;
    writer.flush()?;
    Ok(())
}

fn read_sync_u32_json(reader: &mut impl Read) -> io::Result<Option<Value>> {
    let mut hdr = [0u8; 4];
    match reader.read_exact(&mut hdr) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err),
    }
    let len = usize::try_from(u32::from_be_bytes(hdr))
        .map_err(|_| io::Error::other("length overflow"))?;
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    let val: Value = serde_json::from_slice(&buf)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    Ok(Some(val))
}

#[derive(Clone, Copy)]
enum FakeBridgeScreenshotMode {
    Valid(u32, u32),
    Corrupt,
    Oversized,
}

/// Drives the real compiled `owo-osrsd --bridge-stdio` child process as a fake RuneLite plugin.
struct FakeBridgeClient {
    child: ChildGuard,
    seen_close: Arc<AtomicBool>,
    reader_thread: Option<thread::JoinHandle<()>>,
}

impl FakeBridgeClient {
    async fn spawn(
        owo_home: &TempOwoHome,
        mode: FakeBridgeScreenshotMode,
        initial_bridge_state: Value,
    ) -> TestResult<Self> {
        let sock = owo_home.sock().to_path_buf();
        let root = owo_home.root().to_path_buf();
        let (stderr_path, stderr_file) = owo_home.create_log_file("bridge-stdio-stderr")?;
        tokio::task::spawn_blocking(move || -> TestResult<Self> {
            let bin = env!("CARGO_BIN_EXE_owo-osrsd");
            let mut child = Command::new(bin)
                .args(["--bridge-stdio", "--socket"])
                .arg(&sock)
                .env("OWO_HOME", &root)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::from(stderr_file))
                .spawn()?;

            let mut stdin = child.stdin.take().ok_or("missing bridge-stdio stdin")?;
            let mut stdout = child.stdout.take().ok_or("missing bridge-stdio stdout")?;

            // 1. Handshake as normal PeerRole::Client (keeping service_id="osrs" unique to owo-osrsd).
            write_sync_u32_json(
                &mut stdin,
                &json!({
                    "type": "req",
                    "id": 1,
                    "method": "hello",
                    "params": {
                        "protocol": "owo-ctl",
                        "protocol_version": "2.0.0",
                        "min_protocol_version": "2.0.0",
                        "max_frame_bytes": 262144,
                        "role": "client",
                        "client": {
                            "name": "fake-runelite-bridge",
                            "version": "2.0.0",
                            "pid": std::process::id(),
                            "instance_id": format!("fake-bridge-{}-{}", std::process::id(), TEST_SEQ.fetch_add(1, Ordering::Relaxed)),
                        },
                        "features": [],
                        "capabilities": []
                    }
                }),
            )?;
            let hello_res = wait_for_sync_res(&mut stdout, 1)?;
            if hello_res["ok"] != Value::Bool(true) {
                return Err(format!("bridge-stdio hello failed: {hello_res}").into());
            }

            // 2. Subscribe to `osrs.cmd.screenshot` and `osrs.cmd.close`.
            write_sync_u32_json(
                &mut stdin,
                &json!({
                    "type": "req",
                    "id": 3,
                    "method": "events.subscribe",
                    "params": {
                        "topics": ["osrs.cmd.screenshot", "osrs.cmd.close"]
                    }
                }),
            )?;
            let sub_res = wait_for_sync_res(&mut stdout, 3)?;
            if sub_res["ok"] != Value::Bool(true) {
                return Err(format!("bridge-stdio events.subscribe failed: {sub_res}").into());
            }

            // 3. Report initial bridge_state via `service.call`.
            write_sync_u32_json(
                &mut stdin,
                &json!({
                    "type": "req",
                    "id": 5,
                    "method": "service.call",
                    "params": {
                        "service_id": "osrs",
                        "action": "bridge_state",
                        "arguments": initial_bridge_state
                    }
                }),
            )?;
            let bs_res = wait_for_sync_res(&mut stdout, 5)?;
            if bs_res["ok"] != Value::Bool(true) {
                return Err(format!("bridge-stdio bridge_state failed: {bs_res}").into());
            }

            // 4. Spawn background event responder handling `osrs.cmd.screenshot` and `osrs.cmd.close`.
            let seen_close = Arc::new(AtomicBool::new(false));
            let seen_close_bg = Arc::clone(&seen_close);
            let (tx_req, rx_req) = std::sync::mpsc::channel::<Value>();

            let mut stdin_writer = stdin;
            thread::spawn(move || {
                for frame in rx_req {
                    if write_sync_u32_json(&mut stdin_writer, &frame).is_err() {
                        break;
                    }
                }
            });

            let reader_thread = thread::spawn(move || {
                let mut next_id: u64 = 7;
                while let Ok(Some(frame)) = read_sync_u32_json(&mut stdout) {
                    let ftype = frame.get("type").and_then(Value::as_str).unwrap_or("");
                    if ftype == "ping" {
                        let ts_ms = frame.get("ts_ms").and_then(Value::as_u64).unwrap_or(0);
                        let _ = tx_req.send(json!({ "type": "pong", "ts_ms": ts_ms }));
                        continue;
                    }
                    if ftype != "notify" {
                        continue;
                    }
                    let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
                    if method != "event.emit" && method != "events.emit" {
                        continue;
                    }
                    let params = &frame["params"];
                    let topic = params.get("topic").and_then(Value::as_str).unwrap_or("");
                    if topic == "osrs.cmd.close" {
                        seen_close_bg.store(true, Ordering::SeqCst);
                    } else if topic == "osrs.cmd.screenshot" {
                        let payload = &params["payload"];
                        let Some(request_id) = payload.get("request_id").and_then(Value::as_str) else {
                            continue;
                        };
                        let Some(out_path) = payload.get("out_path").and_then(Value::as_str) else {
                            continue;
                        };
                        let bytes = match mode {
                            FakeBridgeScreenshotMode::Valid(w, h) => synthetic_valid_png(w, h),
                            FakeBridgeScreenshotMode::Corrupt => b"corrupted-not-a-png".to_vec(),
                            FakeBridgeScreenshotMode::Oversized => {
                                let mut big = vec![0u8; MAX_PNG_BYTES + 64];
                                big[..PNG_MAGIC.len()].copy_from_slice(&PNG_MAGIC);
                                big
                            }
                        };
                        let _ = fs::write(out_path, &bytes);
                        let id = next_id;
                        next_id += 2;
                        let _ = tx_req.send(json!({
                            "type": "req",
                            "id": id,
                            "method": "service.call",
                            "params": {
                                "service_id": "osrs",
                                "action": "bridge_screenshot_ready",
                                "arguments": {
                                    "request_id": request_id,
                                    "ok": true,
                                    "out_path": out_path
                                }
                            }
                        }));
                    }
                }
            });

            Ok(Self {
                child: ChildGuard::new("bridge-stdio", child, Some(stderr_path)),
                seen_close,
                reader_thread: Some(reader_thread),
            })
        })
        .await?
    }

    async fn close(mut self) -> TestResult {
        let _ = self.child.stop_gracefully().await;
        if let Some(handle) = self.reader_thread.take() {
            let _ = tokio::task::spawn_blocking(move || handle.join()).await;
        }
        Ok(())
    }
}

fn wait_for_sync_res(stdout: &mut ChildStdout, expected_id: u64) -> TestResult<Value> {
    for _ in 0..32 {
        let Some(frame) = read_sync_u32_json(stdout)? else {
            return Err(format!("EOF waiting for response id={expected_id}").into());
        };
        if frame.get("type").and_then(Value::as_str) == Some("res")
            && frame.get("id").and_then(Value::as_u64) == Some(expected_id)
        {
            return Ok(frame);
        }
    }
    Err(format!("too many non-matching frames waiting for id={expected_id}").into())
}

struct McpStdioSession {
    stdin: Option<ChildStdin>,
    stdout_rx: mpsc::UnboundedReceiver<io::Result<String>>,
    child: ChildGuard,
    next_id: u64,
}

impl McpStdioSession {
    fn spawn(bins: &OwoBinaries, owo_home: &TempOwoHome) -> TestResult<Self> {
        let (stderr_path, stderr_file) = owo_home.create_log_file("owo-mcp-stderr")?;
        let mut child = Command::new(&bins.owo)
            .arg("mcp")
            .env("OWO_HOME", owo_home.root())
            .env("OWO_CTL_SOCK", owo_home.sock())
            .env("OWO_LAUNCHCTL", "forbid")
            .env("OWO_APP_BUNDLE_DIRS", "")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(stderr_file))
            .spawn()?;
        let stdin = child.stdin.take().ok_or("owo mcp missing stdin pipe")?;
        let stdout = child.stdout.take().ok_or("owo mcp missing stdout pipe")?;
        let (tx, rx) = mpsc::unbounded_channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if tx.send(Ok(line)).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err));
                        break;
                    }
                }
            }
        });
        Ok(Self {
            stdin: Some(stdin),
            stdout_rx: rx,
            child: ChildGuard::new("owo-mcp", child, Some(stderr_path)),
            next_id: 1,
        })
    }

    async fn request(&mut self, method: &str, params: Value) -> TestResult<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))?;
        {
            let stdin = self.stdin.as_mut().ok_or("owo mcp stdin closed")?;
            writeln!(stdin, "{line}")?;
            stdin.flush()?;
        }

        let stderr_snapshot = self.child.read_stderr_lossy();
        timeout(MCP_RPC_TIMEOUT, async {
            loop {
                let Some(next) = self.stdout_rx.recv().await else {
                    let stderr = self.child.read_stderr_lossy();
                    return Err::<Value, Box<dyn std::error::Error + Send + Sync>>(
                        format!("owo mcp EOF waiting for '{method}' (id={id}): {stderr}").into(),
                    );
                };
                let resp_line = next?;
                let trimmed = resp_line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let parsed: Value = serde_json::from_str(trimmed)?;
                if parsed.get("id").is_none() {
                    continue;
                }
                if parsed.get("id") == Some(&json!(id)) {
                    return Ok(parsed);
                }
            }
        })
        .await
        .map_err(|_| {
            format!(
                "timed out waiting for owo mcp '{method}' (id={id}): {stderr_snapshot}"
            )
        })?
    }

    fn notify(&mut self, method: &str, params: Value) -> TestResult {
        let line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))?;
        let stdin = self.stdin.as_mut().ok_or("owo mcp stdin closed")?;
        writeln!(stdin, "{line}")?;
        stdin.flush()?;
        Ok(())
    }

    async fn initialize(&mut self) -> TestResult<Value> {
        let resp = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": { "name": "osrs-conformance-test", "version": "2.0.0" }
                }),
            )
            .await?;
        assert!(resp.get("error").is_none(), "MCP initialize failed: {resp}");
        self.notify("notifications/initialized", json!({}))?;
        Ok(resp)
    }

    async fn call_tool(&mut self, name: &str, arguments: Value) -> TestResult<Value> {
        self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
            }),
        )
        .await
    }

    async fn close(mut self) -> TestResult {
        drop(self.stdin.take());
        let _ = self.child.stop_gracefully().await;
        Ok(())
    }
}

fn extract_mcp_tool_payload(resp: &Value) -> TestResult<Value> {
    if let Some(err) = resp.get("error") {
        return Err(format!("MCP JSON-RPC error: {err}").into());
    }
    let result = resp
        .get("result")
        .ok_or_else(|| format!("MCP response missing result: {resp}"))?;
    if result.get("isError") == Some(&Value::Bool(true)) {
        return Err(format!("MCP tool returned isError=true: {result}").into());
    }
    if let Some(structured) = result.get("structuredContent") {
        return Ok(structured.clone());
    }
    let text = result["content"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
        .ok_or_else(|| format!("MCP tool result missing text content: {result}"))?;
    Ok(serde_json::from_str(text)?)
}

#[tokio::test]
async fn tier5_control_parity_cli_mcp_bridge_stdio_capture_and_lifecycle() -> TestResult {
    let Some(bins) = require_owod_and_owo_bins()? else {
        return Ok(());
    };
    let owo_home = TempOwoHome::new("parity")?;
    let owod = spawn_real_owod(&bins, &owo_home).await?;

    let env_dump = owo_home.logs_dir.join("launcher-env.txt");
    let fake_jre = owo_home.write_executable(
        "fake-java",
        &format!(
            "#!/bin/sh\nprintf 'BIN=%s\\nHOME=%s\\nSOCK=%s\\nARGS=%s\\n' \"$OWO_OSRSD_BIN\" \"$OWO_HOME\" \"$OWO_CTL_SOCK\" \"$*\" > \"{}\"\nwhile true; do sleep 1; done\n",
            env_dump.display()
        ),
    )?;
    let fake_bridge_jar = owo_home.root().join("owo-osrs-bridge.jar");
    fs::write(&fake_bridge_jar, b"PK\x03\x04fake-bridge-plugin-jar")?;
    fs::set_permissions(&fake_bridge_jar, Permissions::from_mode(0o644))?;

    let svc = Arc::new(
        OsrsService::new(LauncherConfig {
            jre_path: Some(fake_jre),
            runelite_home: Some(owo_home.runelite_home.clone()),
            repo_dir: Some(owo_home.repo_dir.clone()),
            bridge_jar_source: Some(fake_bridge_jar),
            owo_home: Some(owo_home.root().to_path_buf()),
            socket_path: Some(owo_home.sock().to_path_buf()),
            close_grace: Duration::from_millis(120),
            sigterm_grace: Duration::from_millis(200),
            ..LauncherConfig::default()
        })
        .with_capture_timeout(Duration::from_secs(4)),
    );

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let daemon_sock = owo_home.sock().to_path_buf();
    let daemon_svc = Arc::clone(&svc);
    let daemon_task = tokio::spawn(async move {
        connect_and_run_with_shutdown(
            &daemon_sock,
            daemon_svc,
            ReconnectConfig::default(),
            shutdown_rx,
        )
        .await
    });

    // 1. Service discovery & manifest check.
    let discover = wait_for_osrs_service_online(&bins, &owo_home).await?;
    let osrs_rec = discover["services"]
        .as_array()
        .and_then(|arr| arr.iter().find(|s| s["service_id"] == json!("osrs")))
        .ok_or("osrs service missing in discover")?;
    let actions = osrs_rec["actions"]
        .as_array()
        .ok_or_else(|| format!("missing actions in discover record: {osrs_rec}"))?;
    let action_names: Vec<&str> = actions
        .iter()
        .filter_map(|a| a["action"].as_str().or_else(|| a["name"].as_str()))
        .collect();
    for expected in OSRS_TOOL_NAMES {
        let short = expected.strip_prefix("osrs.").unwrap_or(expected);
        assert!(
            action_names.contains(&expected) || action_names.contains(&short),
            "missing advertised action '{expected}' in {action_names:?}"
        );
    }

    // 2. Real `owo-osrsd --doctor --json` passes against live hermetic owod (isolated HOME).
    let mut doc_cmd = Command::new(env!("CARGO_BIN_EXE_owo-osrsd"));
    doc_cmd
        .args([
            "--doctor",
            "--socket",
            "${OWO_HOME}/global/run/owod.sock",
            "--json",
        ])
        .env("HOME", owo_home.root())
        .env("OWO_HOME", owo_home.root())
        .env_remove("OWO_CTL_SOCK");
    let doc_out = run_command_with_timeout(doc_cmd, &owo_home, "osrsd-doctor", CLI_CMD_TIMEOUT).await?;
    assert!(
        doc_out.status.success(),
        "doctor failed: stdout={} stderr={}",
        String::from_utf8_lossy(&doc_out.stdout),
        String::from_utf8_lossy(&doc_out.stderr)
    );
    let doc_json: Value = serde_json::from_slice(&doc_out.stdout)?;
    assert_eq!(doc_json["ok"], json!(true));

    // 3. Initial `StateTable` key `osrs.session` is stopped and <= 4096 B.
    let initial_state = wait_for_state_predicate(&bins, &owo_home, |entry| {
        entry["payload"]["state"] == json!("stopped")
    })
    .await?;
    let payload_bytes = serde_json::to_vec(&initial_state["entries"][0]["payload"])?;
    assert!(payload_bytes.len() <= OSRS_STATE_MAX_BYTES);

    // 4. Launch via CLI (`owo osrs launch`), verify atomic plugin staging + env propagation + idempotency.
    let launch1 = run_owo_cli_json(&bins, &owo_home, &["osrs", "launch"]).await?;
    assert_eq!(launch1["launched"], json!(true));
    let launched_pid = launch1["pid"].as_u64().ok_or("missing launch pid")?;
    assert!(launched_pid > 0);

    let staged_jar = owo_home
        .runelite_home
        .join("sideloaded-plugins")
        .join(BRIDGE_PLUGIN_JAR_NAME);
    assert!(staged_jar.is_file(), "expected staged bridge jar at {}", staged_jar.display());

    // Poll until fake launcher finishes writing env dump.
    for _ in 0..100 {
        if fs::metadata(&env_dump).is_ok_and(|m| m.len() > 0) {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    let dumped = fs::read_to_string(&env_dump)?;
    assert!(dumped.contains("net.runelite.client.RuneLite --developer-mode"));
    assert!(dumped.contains(&format!("HOME={}", owo_home.root().display())));
    assert!(dumped.contains(&format!("SOCK={}", owo_home.sock().display())));

    // Second launch is idempotent.
    let launch2 = run_owo_cli_json(&bins, &owo_home, &["osrs", "launch"]).await?;
    assert_eq!(launch2["already_running"], json!(true));
    assert_eq!(launch2["pid"], json!(launched_pid));

    // 5. Connect real `owo-osrsd --bridge-stdio` child acting as the Java RuneLite plugin.
    let bridge = FakeBridgeClient::spawn(
        &owo_home,
        FakeBridgeScreenshotMode::Valid(765, 503),
        json!({
            "bridge_connected": true,
            "docked": true,
            "game_state": "LOGIN_SCREEN",
            "world": 301,
            "subtitle": "World 301 - Login",
            "needs_attention": true,
            "attention_reason": "Ready to log in"
        }),
    )
    .await?;

    wait_for_state_predicate(&bins, &owo_home, |entry| {
        entry["payload"]["bridge_connected"] == json!(true)
            && entry["payload"]["docked"] == json!(true)
            && entry["payload"]["world"] == json!(301)
    })
    .await?;

    // 6. Zero-TCC `owo capture osrs` & `owo capture all`.
    let cap_osrs = run_owo_cli_json(&bins, &owo_home, &["capture", "osrs"]).await?;
    assert_eq!(cap_osrs["ok"], json!(true));
    let cap0 = &cap_osrs["captures"][0]["capture"];
    assert_eq!(cap0["width"], json!(765));
    assert_eq!(cap0["height"], json!(503));
    assert_eq!(cap0["display_mode"], json!("docked"));
    let png_path = cap0["png_path"].as_str().ok_or("missing png_path")?;
    let png_meta = fs::symlink_metadata(png_path)?;
    assert_eq!(png_meta.permissions().mode() & 0o777, 0o600);

    let cap_all = run_owo_cli_json(&bins, &owo_home, &["capture", "all"]).await?;
    assert_eq!(cap_all["ok"], json!(true));

    // 7. Tier 5 MCP Control Parity (`owo mcp` stdio JSON-RPC).
    let mut mcp = McpStdioSession::spawn(&bins, &owo_home)?;
    mcp.initialize().await?;
    let tools_resp = mcp.request("tools/list", json!({})).await?;
    let mcp_tools: Vec<&str> = tools_resp["result"]["tools"]
        .as_array()
        .ok_or("missing MCP tools array")?
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for expected in [
        "owo_osrs_launch",
        "owo_osrs_close",
        "owo_osrs_status",
        "owo_osrs_capture",
        "owo_osrs_screenshot",
    ] {
        assert!(
            mcp_tools.contains(&expected),
            "missing MCP tool '{expected}' in {mcp_tools:?}"
        );
    }

    let mcp_status = extract_mcp_tool_payload(&mcp.call_tool("owo_osrs_status", json!({})).await?)?;
    assert_eq!(mcp_status["running"], json!(true));
    assert_eq!(mcp_status["bridge_connected"], json!(true));
    assert_eq!(mcp_status["world"], json!(301));

    let mcp_shot =
        extract_mcp_tool_payload(&mcp.call_tool("owo_osrs_screenshot", json!({})).await?)?;
    assert_eq!(mcp_shot["width"], json!(765));
    assert_eq!(mcp_shot["height"], json!(503));

    // Close via MCP and verify fake bridge observed `osrs.cmd.close` over `--bridge-stdio`.
    let mcp_close = extract_mcp_tool_payload(&mcp.call_tool("owo_osrs_close", json!({})).await?)?;
    assert_eq!(mcp_close["closed"], json!(true));
    assert!(
        bridge.seen_close.load(Ordering::SeqCst),
        "expected fake bridge to receive osrs.cmd.close over --bridge-stdio"
    );

    // Idempotent second close via MCP.
    let mcp_close2 = extract_mcp_tool_payload(&mcp.call_tool("owo_osrs_close", json!({})).await?)?;
    assert_eq!(mcp_close2["already_stopped"], json!(true));

    mcp.close().await?;
    bridge.close().await?;
    let _ = shutdown_tx.send(true);
    daemon_task.await??;
    let _ = owod.stop_gracefully().await;
    Ok(())
}

#[tokio::test]
async fn tier3_hung_child_escalates_through_killpg_sigkill() -> TestResult {
    let Some(bins) = require_owod_and_owo_bins()? else {
        return Ok(());
    };
    let owo_home = TempOwoHome::new("hung")?;
    let owod = spawn_real_owod(&bins, &owo_home).await?;

    // Ignores SIGTERM and signals readiness so `osrs.close` deterministically escalates to `killpg(SIGKILL)`.
    let ready_file = owo_home.logs_dir.join("stubborn-ready");
    let stubborn = owo_home.write_executable(
        "stubborn-java",
        &format!(
            "#!/bin/sh\ntrap '' TERM\nsleep 30 &\nprintf ok > \"{}\"\nwhile true; do sleep 1; done\n",
            ready_file.display()
        ),
    )?;

    let svc = Arc::new(OsrsService::new(LauncherConfig {
        jre_path: Some(stubborn),
        runelite_home: Some(owo_home.runelite_home.clone()),
        repo_dir: Some(owo_home.repo_dir.clone()),
        owo_home: Some(owo_home.root().to_path_buf()),
        socket_path: Some(owo_home.sock().to_path_buf()),
        close_grace: Duration::from_millis(80),
        sigterm_grace: Duration::from_millis(120),
        ..LauncherConfig::default()
    }));

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let daemon_sock = owo_home.sock().to_path_buf();
    let daemon_svc = Arc::clone(&svc);
    let daemon_task = tokio::spawn(async move {
        connect_and_run_with_shutdown(
            &daemon_sock,
            daemon_svc,
            ReconnectConfig::default(),
            shutdown_rx,
        )
        .await
    });

    let _ = wait_for_osrs_service_online(&bins, &owo_home).await?;
    let launched = run_owo_cli_json(&bins, &owo_home, &["osrs", "launch"]).await?;
    let pgid = i32::try_from(launched["pgid"].as_i64().ok_or("missing pgid")?)?;
    assert!(pgid > 0);
    for _ in 0..100 {
        if ready_file.is_file() {
            break;
        }
        sleep(Duration::from_millis(20)).await;
    }
    assert!(ready_file.is_file(), "stubborn child did not signal readiness");

    let closed = run_owo_cli_json(&bins, &owo_home, &["osrs", "close"]).await?;
    assert_eq!(closed["closed"], json!(true));
    assert_eq!(closed["escalation"], json!("sigkill"));

    // Entire process group (including background `sleep 30` grandchild) must be gone.
    sleep(Duration::from_millis(80)).await;
    // SAFETY: `killpg(pgid, 0)` only checks process-group existence without sending a signal.
    let rc = unsafe { libc::killpg(pgid, 0) };
    assert_eq!(rc, -1, "expected process group {pgid} to be terminated");
    assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));

    let _ = shutdown_tx.send(true);
    daemon_task.await??;
    let _ = owod.stop_gracefully().await;
    Ok(())
}

#[tokio::test]
async fn tier4_adversarial_capture_paths_and_corrupt_or_oversized_png_rejected() -> TestResult {
    let Some(bins) = require_owod_and_owo_bins()? else {
        return Ok(());
    };
    let owo_home = TempOwoHome::new("adv")?;
    let owod = spawn_real_owod(&bins, &owo_home).await?;

    let svc = Arc::new(
        OsrsService::new(LauncherConfig {
            runelite_home: Some(owo_home.runelite_home.clone()),
            repo_dir: Some(owo_home.repo_dir.clone()),
            owo_home: Some(owo_home.root().to_path_buf()),
            socket_path: Some(owo_home.sock().to_path_buf()),
            ..LauncherConfig::default()
        })
        .with_capture_timeout(Duration::from_secs(3)),
    );

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let daemon_sock = owo_home.sock().to_path_buf();
    let daemon_svc = Arc::clone(&svc);
    let daemon_task = tokio::spawn(async move {
        connect_and_run_with_shutdown(
            &daemon_sock,
            daemon_svc,
            ReconnectConfig::default(),
            shutdown_rx,
        )
        .await
    });

    let _ = wait_for_osrs_service_online(&bins, &owo_home).await?;

    // 1. Corrupt PNG bridge test.
    let corrupt_bridge = FakeBridgeClient::spawn(
        &owo_home,
        FakeBridgeScreenshotMode::Corrupt,
        json!({ "bridge_connected": true }),
    )
    .await?;
    wait_for_state_predicate(&bins, &owo_home, |entry| {
        entry["payload"]["bridge_connected"] == json!(true)
    })
    .await?;

    // Path traversal rejected
    let traversal = format!("{}/../escape.png", owo_home.root().display());
    let trav_res = run_owo_cli(&bins, &owo_home, &["capture", "osrs", "--out", &traversal]).await?;
    assert!(!trav_res.status.success(), "traversal out_path must fail");

    // Symlink target rejected
    let real_png = owo_home.root().join("real.png");
    fs::write(&real_png, b"")?;
    let sym_png = owo_home.root().join("sym.png");
    symlink(&real_png, &sym_png)?;
    let sym_arg = sym_png.to_string_lossy().into_owned();
    let sym_res = run_owo_cli(&bins, &owo_home, &["capture", "osrs", "--out", &sym_arg]).await?;
    assert!(!sym_res.status.success(), "symlink out_path must fail");

    // Corrupt PNG rejected
    let corrupt_res = run_owo_cli(&bins, &owo_home, &["capture", "osrs"]).await?;
    assert!(!corrupt_res.status.success(), "corrupt PNG must fail");
    corrupt_bridge.close().await?;

    // 2. Oversized (> 16 MiB) PNG rejected.
    let oversized_bridge = FakeBridgeClient::spawn(
        &owo_home,
        FakeBridgeScreenshotMode::Oversized,
        json!({ "bridge_connected": true }),
    )
    .await?;
    let oversized_res = run_owo_cli(&bins, &owo_home, &["capture", "osrs"]).await?;
    assert!(
        !oversized_res.status.success(),
        "oversized (> 16 MiB) PNG must fail"
    );
    oversized_bridge.close().await?;

    let _ = shutdown_tx.send(true);
    daemon_task.await??;
    let _ = owod.stop_gracefully().await;
    Ok(())
}

#[tokio::test]
async fn tier5_offline_fail_closed_and_duplicate_conflict_clean_exit() -> TestResult {
    let Some(bins) = require_owod_and_owo_bins()? else {
        return Ok(());
    };

    // 1. Offline fail-closed checks (no owod listening).
    let offline_home = TempOwoHome::new("offline")?;
    let mut doc_cmd = Command::new(env!("CARGO_BIN_EXE_owo-osrsd"));
    doc_cmd
        .args(["--doctor", "--socket"])
        .arg(offline_home.sock())
        .arg("--json")
        .env("HOME", offline_home.root())
        .env("OWO_HOME", offline_home.root())
        .env_remove("OWO_CTL_SOCK");
    let doc_out = run_command_with_timeout(doc_cmd, &offline_home, "doctor-offline", CLI_CMD_TIMEOUT).await?;
    assert!(!doc_out.status.success(), "doctor must fail closed when owod is offline");
    let doc_json: Value = serde_json::from_slice(&doc_out.stdout)?;
    assert_eq!(doc_json["ok"], json!(false));

    let cli_offline = run_owo_cli(&bins, &offline_home, &["osrs", "status"]).await?;
    assert!(!cli_offline.status.success(), "owo osrs status must fail closed when owod is offline");

    // 2. Duplicate registration CONFLICT exits cleanly (`Ok(())`) without looping.
    let conflict_home = TempOwoHome::new("conflict")?;
    let owod = spawn_real_owod(&bins, &conflict_home).await?;

    let svc1 = Arc::new(OsrsService::new(LauncherConfig {
        owo_home: Some(conflict_home.root().to_path_buf()),
        ..LauncherConfig::default()
    }));
    let (tx1, rx1) = watch::channel(false);
    let sock1 = conflict_home.sock().to_path_buf();
    let d1 = tokio::spawn(async move {
        connect_and_run_with_shutdown(&sock1, svc1, ReconnectConfig::default(), rx1).await
    });
    let _ = wait_for_osrs_service_online(&bins, &conflict_home).await?;

    // Spawn the real compiled `owo-osrsd` binary (distinct OS PID) and verify it receives
    // `CONFLICT` from `owod` and exits cleanly with status 0 without retrying.
    let mut dup_cmd = Command::new(env!("CARGO_BIN_EXE_owo-osrsd"));
    dup_cmd
        .args(["--socket"])
        .arg(conflict_home.sock())
        .env("OWO_HOME", conflict_home.root())
        .env_remove("OWO_CTL_SOCK");
    let dup_out =
        run_command_with_timeout(dup_cmd, &conflict_home, "osrsd-conflict", Duration::from_secs(5))
            .await?;
    assert!(
        dup_out.status.success(),
        "duplicate owo-osrsd should exit 0 on CONFLICT: status={} stderr={}",
        dup_out.status,
        String::from_utf8_lossy(&dup_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&dup_out.stderr).contains("conflict"),
        "expected duplicate registration conflict log, got: {}",
        String::from_utf8_lossy(&dup_out.stderr)
    );

    let _ = tx1.send(true);
    d1.await??;
    let _ = owod.stop_gracefully().await;
    Ok(())
}

#[tokio::test]
async fn tier3_bridge_stdio_exits_on_owod_disconnect_with_open_stdin_and_live_config_reload()
-> TestResult {
    let Some(bins) = require_owod_and_owo_bins()? else {
        return Ok(());
    };
    let owo_home = TempOwoHome::new("cfgrel")?;
    let owod = spawn_real_owod(&bins, &owo_home).await?;

    // Start owo-osrsd without a jre_path override; then push one live via `owo config set`.
    let svc = Arc::new(OsrsService::new(LauncherConfig {
        runelite_home: Some(owo_home.runelite_home.clone()),
        repo_dir: Some(owo_home.repo_dir.clone()),
        owo_home: Some(owo_home.root().to_path_buf()),
        socket_path: Some(owo_home.sock().to_path_buf()),
        close_grace: Duration::from_secs(2),
        sigterm_grace: Duration::from_millis(200),
        ..LauncherConfig::default()
    }));

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let daemon_sock = owo_home.sock().to_path_buf();
    let daemon_svc = Arc::clone(&svc);
    let daemon_task = tokio::spawn(async move {
        connect_and_run_with_shutdown(
            &daemon_sock,
            daemon_svc,
            ReconnectConfig::default(),
            shutdown_rx,
        )
        .await
    });
    let _ = wait_for_osrs_service_online(&bins, &owo_home).await?;

    let marker = owo_home.logs_dir.join("override-jre.marker");
    let stop_flag = owo_home.logs_dir.join("graceful-stop");
    let custom_jre = owo_home.write_executable(
        "override-java",
        &format!(
            "#!/bin/sh\nprintf ok > \"{}\"\nwhile [ ! -f \"{}\" ]; do sleep 0.05; done\nexit 0\n",
            marker.display(),
            stop_flag.display()
        ),
    )?;

    let cfg_arg = format!("osrs.jre_path={}", custom_jre.display());
    let cfg_out = run_owo_cli(&bins, &owo_home, &["config", "set", &cfg_arg]).await?;
    assert!(
        cfg_out.status.success(),
        "config set osrs.jre_path failed: stderr={}",
        String::from_utf8_lossy(&cfg_out.stderr)
    );
    // Allow `config.changed` -> `config.get` live reload to complete.
    sleep(Duration::from_millis(150)).await;

    let launch_res = run_owo_cli_json(&bins, &owo_home, &["osrs", "launch"]).await?;
    assert_eq!(launch_res["launched"], json!(true));
    for _ in 0..80 {
        if marker.is_file() {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    assert!(marker.is_file(), "live config.changed jre_path override was not used");

    // Simulate RuneLite exiting cleanly on `osrs.cmd.close` (GracefulEvent escalation).
    let stop_flag_clone = stop_flag.clone();
    tokio::spawn(async move {
        sleep(Duration::from_millis(80)).await;
        let _ = fs::write(&stop_flag_clone, b"stop");
    });
    let close_res = run_owo_cli_json(&bins, &owo_home, &["osrs", "close"]).await?;
    assert_eq!(close_res["closed"], json!(true));
    assert_eq!(close_res["escalation"], json!("graceful_event"));

    // Now verify `--bridge-stdio` exits promptly on `owod` disconnect even when parent keeps stdin open!
    let mut bridge_child = Command::new(env!("CARGO_BIN_EXE_owo-osrsd"))
        .args(["--bridge-stdio", "--socket"])
        .arg(owo_home.sock())
        .env("OWO_HOME", owo_home.root())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let _held_stdin = bridge_child
        .stdin
        .take()
        .ok_or("missing bridge-stdio stdin")?;
    // Give `--bridge-stdio` a moment to connect and enter its relay loop.
    sleep(Duration::from_millis(120)).await;

    let _ = shutdown_tx.send(true);
    daemon_task.await??;
    let _ = owod.stop_gracefully().await;

    // With `_held_stdin` still open, `--bridge-stdio` MUST exit within 2s (no Tokio stdin deadlock).
    let exit_status = tokio::task::spawn_blocking(move || -> io::Result<ExitStatus> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(st) = bridge_child.try_wait()? {
                return Ok(st);
            }
            if Instant::now() >= deadline {
                let _ = bridge_child.kill();
                let _ = bridge_child.wait();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "bridge-stdio hung after owod disconnect with stdin open",
                ));
            }
            thread::sleep(Duration::from_millis(20));
        }
    })
    .await??;
    assert!(
        exit_status.success(),
        "bridge-stdio should exit 0 on clean owod EOF, got {exit_status}"
    );
    Ok(())
}
