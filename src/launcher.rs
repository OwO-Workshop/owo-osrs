// SPDX-License-Identifier: Apache-2.0

//! Safe direct-JRE RuneLite launcher with zero shell execution, validated path overrides,
//! atomic `owo-osrs-bridge.jar` sideloading, and dedicated process-group (`setpgid(0, 0)`)
//! lifecycle management.

use std::env;
use std::fs::{self, Metadata, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::process::{Child, Command};

use crate::error::OsrsError;

/// Default macOS RuneLite bundled JRE executable path.
pub const DEFAULT_RUNELITE_APP_PATH: &str = "/Applications/RuneLite.app";

/// Relative path from `RuneLite.app` to its bundled JRE `java` binary.
pub const RUNELITE_APP_JRE_REL: &str = "Contents/Resources/jre/bin/java";

/// Main class invoked directly to preserve `--developer-mode` and `~/.runelite/sideloaded-plugins/`.
pub const RUNELITE_MAIN_CLASS: &str = "net.runelite.client.RuneLite";

/// Filename staged into `~/.runelite/sideloaded-plugins/`.
pub const BRIDGE_PLUGIN_JAR_NAME: &str = "owo-osrs-bridge.jar";

/// Default grace period waiting for `osrs.cmd.close` to exit RuneLite cleanly.
pub const DEFAULT_CLOSE_GRACE: Duration = Duration::from_secs(3);

/// Default grace period waiting for `killpg(SIGTERM)` before escalating to `killpg(SIGKILL)`.
pub const DEFAULT_SIGTERM_GRACE: Duration = Duration::from_secs(2);

static STAGE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Configuration and validated overrides for launching local RuneLite.
#[derive(Debug, Clone)]
pub struct LauncherConfig {
    pub jre_path: Option<PathBuf>,
    pub runelite_path: Option<PathBuf>,
    pub repo_dir: Option<PathBuf>,
    pub play_kit_jar: Option<PathBuf>,
    pub runelite_home: Option<PathBuf>,
    pub bridge_jar_source: Option<PathBuf>,
    pub owo_home: Option<PathBuf>,
    pub socket_path: Option<PathBuf>,
    pub osrsd_bin: Option<PathBuf>,
    pub close_grace: Duration,
    pub sigterm_grace: Duration,
}

impl Default for LauncherConfig {
    fn default() -> Self {
        Self {
            jre_path: None,
            runelite_path: None,
            repo_dir: None,
            play_kit_jar: None,
            runelite_home: None,
            bridge_jar_source: None,
            owo_home: None,
            socket_path: None,
            osrsd_bin: None,
            close_grace: DEFAULT_CLOSE_GRACE,
            sigterm_grace: DEFAULT_SIGTERM_GRACE,
        }
    }
}

impl LauncherConfig {
    /// Resolves effective `OWO_HOME` (`explicit` -> `$OWO_HOME` -> `$HOME/.owo`).
    #[must_use]
    pub fn effective_owo_home(&self) -> Option<PathBuf> {
        if let Some(ref p) = self.owo_home {
            return Some(p.clone());
        }
        default_owo_home()
    }

    /// Resolves effective RuneLite user directory (`explicit` -> `$HOME/.runelite`).
    #[must_use]
    pub fn effective_runelite_home(&self) -> Option<PathBuf> {
        if let Some(ref p) = self.runelite_home {
            return Some(p.clone());
        }
        env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|h| PathBuf::from(h).join(".runelite"))
    }

    /// Resolves effective RuneLite `repository2` directory (`repo_dir` override -> `<runelite_home>/repository2`).
    #[must_use]
    pub fn effective_repo_dir(&self) -> Option<PathBuf> {
        if let Some(ref p) = self.repo_dir {
            return Some(p.clone());
        }
        self.effective_runelite_home()
            .map(|h| h.join("repository2"))
    }

    /// Resolves the candidate executable path before validation.
    #[must_use]
    pub fn raw_executable_path(&self) -> PathBuf {
        if let Some(ref jre) = self.jre_path {
            return jre.clone();
        }
        if let Some(ref rl) = self.runelite_path {
            let is_app_bundle = rl
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("app"));
            if is_app_bundle {
                return rl.join(RUNELITE_APP_JRE_REL);
            }
            return rl.clone();
        }
        Path::new(DEFAULT_RUNELITE_APP_PATH).join(RUNELITE_APP_JRE_REL)
    }

    /// Resolves the candidate bundled `owo-osrs-bridge.jar` path alongside `owo-osrsd`.
    #[must_use]
    pub fn raw_bridge_jar_source(&self) -> Option<PathBuf> {
        if let Some(ref explicit) = self.bridge_jar_source {
            return Some(explicit.clone());
        }
        let bin = self
            .osrsd_bin
            .clone()
            .or_else(|| env::current_exe().ok())?;
        let resources_jar = bin
            .parent()?
            .parent()?
            .join("Resources")
            .join(BRIDGE_PLUGIN_JAR_NAME);
        Some(resources_jar)
    }
}

/// Resolves default `OWO_HOME` (`$OWO_HOME` -> `$HOME/.owo`).
#[must_use]
pub fn default_owo_home() -> Option<PathBuf> {
    if let Some(raw) = env::var_os("OWO_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(raw));
    }
    env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".owo"))
}

/// Expands leading `${OWO_HOME}` in CLI arguments such as `--socket "${OWO_HOME}/global/run/owod.sock"`.
#[must_use]
pub fn expand_owo_home(path: &Path) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path.to_path_buf();
    };
    if let Some(rest) = text.strip_prefix("${OWO_HOME}")
        && let Some(home) = default_owo_home()
    {
        let trimmed = rest.trim_start_matches('/');
        return if trimmed.is_empty() {
            home
        } else {
            home.join(trimmed)
        };
    }
    path.to_path_buf()
}

/// Pure syntactic validation for configured filesystem paths:
/// rejects empty, relative, NUL/control bytes, and `..` traversal components.
pub fn validate_path_syntax(path: &Path, label: &str) -> Result<(), OsrsError> {
    let raw = path.as_os_str().as_bytes();
    if raw.is_empty() {
        return Err(OsrsError::InvalidParams(format!("{label} cannot be empty")));
    }
    if raw.iter().any(|&b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err(OsrsError::InvalidParams(format!(
            "{label} must not contain NUL or control characters"
        )));
    }
    if !path.is_absolute() {
        return Err(OsrsError::InvalidParams(format!(
            "{label} '{}' must be an absolute path",
            path.display()
        )));
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(OsrsError::InvalidParams(format!(
            "{label} '{}' must not contain '..' traversal segments",
            path.display()
        )));
    }
    Ok(())
}

fn is_world_writable_tmp_prefix(path: &Path) -> bool {
    path == Path::new("/tmp")
        || path.starts_with("/tmp/")
        || path == Path::new("/private/tmp")
        || path.starts_with("/private/tmp/")
        || path == Path::new("/var/tmp")
        || path.starts_with("/var/tmp/")
        || path == Path::new("/private/var/tmp")
        || path.starts_with("/private/var/tmp/")
}

fn current_euid() -> u32 {
    // SAFETY: `libc::geteuid` is thread-safe and takes no arguments.
    unsafe { libc::geteuid() }
}

fn is_trusted_owner(meta: &Metadata, euid: u32) -> bool {
    let uid = meta.uid();
    uid == euid || uid == 0
}

/// Resolves `path` and verifies path syntax, symlink escape into temp directories across
/// both leaf and intermediate components, trusted UID ownership, and non-world-writable modes.
fn resolve_hygienic_path(path: &Path, label: &str) -> Result<(PathBuf, Metadata), OsrsError> {
    validate_path_syntax(path, label)?;
    let lmeta = fs::symlink_metadata(path).map_err(|err| {
        OsrsError::NotFound(format!("{label} '{}' not found: {err}", path.display()))
    })?;
    let leaf_is_symlink = lmeta.file_type().is_symlink();
    let canonical = fs::canonicalize(path).map_err(|err| {
        OsrsError::NotFound(format!(
            "{label} '{}' failed to resolve: {err}",
            path.display()
        ))
    })?;

    // Reject both leaf symlinks into /tmp and any intermediate directory symlink that redirects
    // a non-temp path into /tmp, /private/tmp, or /var/tmp.
    let escaped_into_tmp = is_world_writable_tmp_prefix(&canonical)
        && (leaf_is_symlink || !is_world_writable_tmp_prefix(path));
    if escaped_into_tmp {
        return Err(OsrsError::InvalidParams(format!(
            "{label} '{}' resolves via symlink into world-writable temp directory '{}'",
            path.display(),
            canonical.display()
        )));
    }

    let euid = current_euid();
    let target_meta = fs::metadata(&canonical).map_err(|err| {
        OsrsError::NotFound(format!(
            "{label} '{}' unavailable: {err}",
            canonical.display()
        ))
    })?;
    if (target_meta.permissions().mode() & 0o002) != 0 {
        return Err(OsrsError::PermissionDenied(format!(
            "{label} '{}' is world-writable",
            canonical.display()
        )));
    }
    if !is_trusted_owner(&target_meta, euid) {
        return Err(OsrsError::PermissionDenied(format!(
            "{label} '{}' is owned by untrusted uid {}",
            canonical.display(),
            target_meta.uid()
        )));
    }

    if let Some(parent) = canonical.parent() {
        let parent_meta = fs::metadata(parent).map_err(|err| {
            OsrsError::NotFound(format!(
                "{label} parent '{}' unavailable: {err}",
                parent.display()
            ))
        })?;
        if (parent_meta.permissions().mode() & 0o002) != 0 {
            return Err(OsrsError::PermissionDenied(format!(
                "{label} parent directory '{}' is world-writable",
                parent.display()
            )));
        }
        if !is_trusted_owner(&parent_meta, euid) {
            return Err(OsrsError::PermissionDenied(format!(
                "{label} parent directory '{}' is owned by untrusted uid {}",
                parent.display(),
                parent_meta.uid()
            )));
        }
    }

    for ancestor in canonical.ancestors().skip(1) {
        if ancestor == Path::new("/") {
            break;
        }
        let Ok(meta) = fs::metadata(ancestor) else {
            continue;
        };
        let mode = meta.permissions().mode();
        if (mode & 0o002) != 0 && (mode & 0o1000) == 0 {
            return Err(OsrsError::PermissionDenied(format!(
                "{label} ancestor '{}' is world-writable without sticky bit",
                ancestor.display()
            )));
        }
    }

    Ok((canonical, target_meta))
}

/// Validates an executable path: syntax, symlink hygiene, owner UID, non-world-writable target &
/// parent, regular file, and executable bit (`mode & 0o111 != 0`).
pub fn validate_executable_path(path: &Path, label: &str) -> Result<PathBuf, OsrsError> {
    let (canonical, meta) = resolve_hygienic_path(path, label)?;
    if !meta.is_file() {
        return Err(OsrsError::InvalidParams(format!(
            "{label} '{}' is not a regular file",
            canonical.display()
        )));
    }
    if (meta.permissions().mode() & 0o111) == 0 {
        return Err(OsrsError::PermissionDenied(format!(
            "{label} '{}' is not executable",
            canonical.display()
        )));
    }
    Ok(canonical)
}

/// Validates a directory path: syntax, symlink hygiene, owner UID, and directory type.
pub fn validate_dir_path(path: &Path, label: &str) -> Result<PathBuf, OsrsError> {
    let (canonical, meta) = resolve_hygienic_path(path, label)?;
    if !meta.is_dir() {
        return Err(OsrsError::InvalidParams(format!(
            "{label} '{}' is not a directory",
            canonical.display()
        )));
    }
    Ok(canonical)
}

/// Validates a `.jar` file path: syntax, `.jar` suffix, symlink hygiene, owner UID, regular file.
pub fn validate_jar_path(path: &Path, label: &str) -> Result<PathBuf, OsrsError> {
    let has_jar_ext = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("jar"));
    if !has_jar_ext {
        return Err(OsrsError::InvalidParams(format!(
            "{label} '{}' must have a .jar extension",
            path.display()
        )));
    }
    let (canonical, meta) = resolve_hygienic_path(path, label)?;
    if !meta.is_file() {
        return Err(OsrsError::InvalidParams(format!(
            "{label} '{}' is not a regular file",
            canonical.display()
        )));
    }
    Ok(canonical)
}

/// Enumerates regular non-world-writable `.jar` files in `repo_dir` directly in Rust
/// (zero shell globbing), sorted lexicographically for deterministic classpaths.
pub fn collect_repository_jars(repo_dir: &Path) -> Result<Vec<PathBuf>, OsrsError> {
    let canonical_dir = validate_dir_path(repo_dir, "osrs.repo_dir")?;
    let euid = current_euid();
    let mut jars = Vec::new();
    let entries = fs::read_dir(&canonical_dir).map_err(|err| {
        OsrsError::Internal(format!(
            "failed reading repository dir '{}': {err}",
            canonical_dir.display()
        ))
    })?;
    for entry in entries {
        let entry = entry.map_err(|err| {
            OsrsError::Internal(format!(
                "failed iterating repository dir '{}': {err}",
                canonical_dir.display()
            ))
        })?;
        let path = entry.path();
        let Ok(lmeta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if lmeta.file_type().is_symlink() || !lmeta.is_file() {
            continue;
        }
        let is_jar = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("jar"));
        if !is_jar {
            continue;
        }
        if (lmeta.permissions().mode() & 0o002) != 0 || !is_trusted_owner(&lmeta, euid) {
            return Err(OsrsError::PermissionDenied(format!(
                "repository jar '{}' has unsafe permissions or owner",
                path.display()
            )));
        }
        jars.push(path);
    }
    jars.sort();
    if jars.is_empty() {
        return Err(OsrsError::NotFound(format!(
            "no .jar files found in RuneLite repository '{}'",
            canonical_dir.display()
        )));
    }
    Ok(jars)
}

/// Atomically stages the bundled `owo-osrs-bridge.jar` into
/// `<runelite_home>/sideloaded-plugins/owo-osrs-bridge.jar` when present.
pub fn stage_bridge_plugin_jar(config: &LauncherConfig) -> Result<Option<PathBuf>, OsrsError> {
    let Some(src_raw) = config.raw_bridge_jar_source() else {
        return Ok(None);
    };
    if fs::symlink_metadata(&src_raw).is_err() {
        return Ok(None);
    }
    let src = validate_jar_path(&src_raw, "bridge_jar_source")?;
    let runelite_home = config.effective_runelite_home().ok_or_else(|| {
        OsrsError::Unavailable("cannot resolve RuneLite home directory (HOME unset)".to_owned())
    })?;
    validate_path_syntax(&runelite_home, "runelite_home")?;
    if let Ok(meta) = fs::symlink_metadata(&runelite_home) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(OsrsError::PermissionDenied(format!(
                "RuneLite home '{}' must be a non-symlink directory",
                runelite_home.display()
            )));
        }
    } else {
        fs::create_dir_all(&runelite_home).map_err(|err| {
            OsrsError::Internal(format!(
                "failed creating RuneLite home '{}': {err}",
                runelite_home.display()
            ))
        })?;
    }

    let sideload_dir = runelite_home.join("sideloaded-plugins");
    if let Ok(meta) = fs::symlink_metadata(&sideload_dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(OsrsError::PermissionDenied(format!(
                "sideloaded-plugins '{}' must be a non-symlink directory",
                sideload_dir.display()
            )));
        }
    } else {
        fs::create_dir_all(&sideload_dir).map_err(|err| {
            OsrsError::Internal(format!(
                "failed creating '{}': {err}",
                sideload_dir.display()
            ))
        })?;
    }

    let src_bytes = fs::read(&src).map_err(|err| {
        OsrsError::Internal(format!("failed reading '{}': {err}", src.display()))
    })?;
    let src_hash = owo_ctl::sha256_hex(&src_bytes);
    let dest = sideload_dir.join(BRIDGE_PLUGIN_JAR_NAME);

    if let Ok(dest_meta) = fs::symlink_metadata(&dest) {
        if dest_meta.file_type().is_symlink() {
            return Err(OsrsError::PermissionDenied(format!(
                "refusing to overwrite symlink '{}'",
                dest.display()
            )));
        }
        if dest_meta.is_file()
            && dest_meta.len() == u64::try_from(src_bytes.len()).unwrap_or(u64::MAX)
            && let Ok(existing) = fs::read(&dest)
            && owo_ctl::sha256_hex(&existing) == src_hash
        {
            return Ok(Some(dest));
        }
    }

    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = sideload_dir.join(format!(
        ".{BRIDGE_PLUGIN_JAR_NAME}.tmp-{}-{seq}",
        std::process::id()
    ));
    let mut tmp_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&tmp_path)
        .map_err(|err| {
            OsrsError::Internal(format!(
                "failed creating staging file '{}': {err}",
                tmp_path.display()
            ))
        })?;
    if let Err(err) = tmp_file
        .write_all(&src_bytes)
        .and_then(|()| tmp_file.sync_all())
    {
        drop(tmp_file);
        let _ = fs::remove_file(&tmp_path);
        return Err(OsrsError::Internal(format!(
            "failed writing staging file '{}': {err}",
            tmp_path.display()
        )));
    }
    drop(tmp_file);

    if let Err(err) = fs::rename(&tmp_path, &dest) {
        let _ = fs::remove_file(&tmp_path);
        return Err(OsrsError::Internal(format!(
            "failed atomically staging '{}': {err}",
            dest.display()
        )));
    }

    Ok(Some(dest))
}

/// Validated direct-JRE launch plan ready for `Command::new`.
#[derive(Debug, Clone)]
pub struct LaunchPlan {
    pub executable: PathBuf,
    pub args: Vec<String>,
    pub owo_osrsd_bin: Option<PathBuf>,
    pub owo_home: Option<PathBuf>,
    pub socket_path: Option<PathBuf>,
    pub staged_bridge_jar: Option<PathBuf>,
}

/// Validates overrides, resolves repository JARs, stages `owo-osrs-bridge.jar` if present,
/// and builds the exact direct-JRE argv (zero shell, zero globbing).
pub fn build_launch_plan(config: &LauncherConfig) -> Result<LaunchPlan, OsrsError> {
    let raw_exec = config.raw_executable_path();
    let executable = validate_executable_path(&raw_exec, "osrs.jre_path")?;

    let repo_dir = config.effective_repo_dir().ok_or_else(|| {
        OsrsError::Unavailable("cannot resolve RuneLite repository2 directory".to_owned())
    })?;
    let mut jars = collect_repository_jars(&repo_dir)?;
    if let Some(ref play_kit) = config.play_kit_jar {
        let validated_jar = validate_jar_path(play_kit, "osrs.play_kit_jar")?;
        if !jars.contains(&validated_jar) {
            jars.push(validated_jar);
        }
    }

    let classpath = jars
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(":");

    let staged_bridge_jar = stage_bridge_plugin_jar(config)?;

    let args = vec![
        "-Xmx768m".to_owned(),
        "-Xss2m".to_owned(),
        "-XX:CompileThreshold=1500".to_owned(),
        "--add-opens=java.desktop/com.apple.eawt=ALL-UNNAMED".to_owned(),
        "--add-exports=java.desktop/com.apple.eawt=ALL-UNNAMED".to_owned(),
        "-Xdock:name=Old School RuneScape".to_owned(),
        "-cp".to_owned(),
        classpath,
        RUNELITE_MAIN_CLASS.to_owned(),
        "--developer-mode".to_owned(),
    ];

    let owo_osrsd_bin = config
        .osrsd_bin
        .clone()
        .or_else(|| env::current_exe().ok());

    Ok(LaunchPlan {
        executable,
        args,
        owo_osrsd_bin,
        owo_home: config.effective_owo_home(),
        socket_path: config.socket_path.clone(),
        staged_bridge_jar,
    })
}

/// Active RuneLite child tracked with its dedicated process group (`pgid == pid`).
pub struct ManagedChild {
    pub pid: u32,
    pub pgid: libc::pid_t,
    pub child: Child,
}

impl ManagedChild {
    /// Checks whether the child has exited without blocking.
    pub fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }
}

/// Spawns RuneLite directly in its own process group (`setpgid(0, 0)`) with zero shell.
pub fn spawn_managed_child(plan: &LaunchPlan) -> Result<ManagedChild, OsrsError> {
    let mut cmd = Command::new(&plan.executable);
    cmd.args(&plan.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    if let Some(ref bin) = plan.owo_osrsd_bin {
        cmd.env("OWO_OSRSD_BIN", bin);
    }
    if let Some(ref home) = plan.owo_home {
        cmd.env("OWO_HOME", home);
    }
    if let Some(ref sock) = plan.socket_path {
        cmd.env("OWO_CTL_SOCK", sock);
    }

    // SAFETY: `libc::setpgid(0, 0)` is POSIX async-signal-safe and places the spawned child in
    // its own process group (`pgid == pid`) so `killpg` cleanly terminates the entire tree.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let child = cmd.spawn().map_err(|err| {
        OsrsError::Internal(format!(
            "failed spawning '{}': {err}",
            plan.executable.display()
        ))
    })?;
    let pid = child.id().ok_or_else(|| {
        OsrsError::Internal("spawned RuneLite process exited before PID capture".to_owned())
    })?;
    let pgid = libc::pid_t::try_from(pid)
        .map_err(|_| OsrsError::Internal(format!("child PID {pid} overflows pid_t")))?;
    if pgid <= 0 {
        return Err(OsrsError::Internal(format!("invalid child PGID {pgid}")));
    }
    Ok(ManagedChild { pid, pgid, child })
}

/// Sends a POSIX signal to the child's dedicated process group (`killpg`), treating `ESRCH`
/// as already exited.
pub fn signal_process_group(pgid: libc::pid_t, sig: libc::c_int) -> io::Result<()> {
    if pgid <= 0 {
        return Ok(());
    }
    // SAFETY: `libc::killpg` takes plain integer arguments (`pgid > 0`) and touches no memory.
    let rc = unsafe { libc::killpg(pgid, sig) };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        return Ok(());
    }
    Err(err)
}

/// Result of terminating a managed RuneLite process group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopEscalation {
    AlreadyExited,
    GracefulEvent,
    SigTerm,
    SigKill,
}

/// Waits for `child` to exit after `osrs.cmd.close`, escalating to `killpg(SIGTERM)` and then
/// `killpg(SIGKILL)` as needed (or immediately escalating to `killpg(SIGKILL)` when `force=true`).
pub async fn stop_managed_child(
    managed: &mut ManagedChild,
    force: bool,
    close_grace: Duration,
    sigterm_grace: Duration,
) -> Result<StopEscalation, OsrsError> {
    if managed
        .try_wait()
        .map_err(|err| OsrsError::Internal(format!("try_wait failed: {err}")))?
        .is_some()
    {
        return Ok(StopEscalation::AlreadyExited);
    }

    if !force {
        if let Ok(res) = tokio::time::timeout(close_grace, managed.child.wait()).await {
            let _ = res.map_err(|err| OsrsError::Internal(format!("child wait failed: {err}")))?;
            return Ok(StopEscalation::GracefulEvent);
        }

        let _ = signal_process_group(managed.pgid, libc::SIGTERM);
        if let Ok(res) = tokio::time::timeout(sigterm_grace, managed.child.wait()).await {
            let _ = res.map_err(|err| OsrsError::Internal(format!("child wait failed: {err}")))?;
            return Ok(StopEscalation::SigTerm);
        }
    }

    let _ = signal_process_group(managed.pgid, libc::SIGKILL);
    let _ = managed.child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), managed.child.wait()).await;
    Ok(StopEscalation::SigKill)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::symlink;

    fn make_private_temp_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "owo-osrs-launcher-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        Ok(dir)
    }

    #[test]
    fn path_validator_rejects_traversal_nul_relative_non_exec_and_symlink_escapes()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = make_private_temp_dir("validator")?;

        // Traversal & relative
        assert!(validate_executable_path(Path::new("bin/java"), "jre").is_err());
        assert!(validate_executable_path(Path::new("/usr/bin/../bin/true"), "jre").is_err());

        // NUL byte
        let nul_path = PathBuf::from(OsString::from_vec(b"/usr/bin/true\0bad".to_vec()));
        assert!(validate_executable_path(&nul_path, "jre").is_err());

        // Non-executable regular file
        let non_exec = dir.join("not-exec");
        fs::write(&non_exec, b"#!/bin/sh\n")?;
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o600))?;
        assert!(validate_executable_path(&non_exec, "jre").is_err());

        // World-writable directory target
        let ww_dir = dir.join("world-writable");
        fs::create_dir_all(&ww_dir)?;
        fs::set_permissions(&ww_dir, fs::Permissions::from_mode(0o777))?;
        let ww_bin = ww_dir.join("java");
        fs::write(&ww_bin, b"#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(&ww_bin, fs::Permissions::from_mode(0o755))?;
        assert!(validate_executable_path(&ww_bin, "jre").is_err());

        // Leaf symlink resolving into world-writable directory
        let link = dir.join("java-link");
        symlink(&ww_bin, &link)?;
        assert!(validate_executable_path(&link, "jre").is_err());

        // Intermediate directory symlink resolving into `/tmp` must also be rejected!
        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_escape_dir = PathBuf::from(format!("/tmp/owo-osrs-esc-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_escape_dir);
        fs::create_dir_all(&tmp_escape_dir)?;
        fs::set_permissions(&tmp_escape_dir, fs::Permissions::from_mode(0o700))?;
        let tmp_bin = tmp_escape_dir.join("java");
        fs::write(&tmp_bin, b"#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(&tmp_bin, fs::Permissions::from_mode(0o700))?;
        let mid_link = dir.join("fake.app");
        symlink(&tmp_escape_dir, &mid_link)?;
        assert!(validate_executable_path(&mid_link.join("java"), "jre").is_err());
        let _ = fs::remove_dir_all(&tmp_escape_dir);

        // Valid private executable passes
        let good_bin = dir.join("good-java");
        fs::write(&good_bin, b"#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(&good_bin, fs::Permissions::from_mode(0o700))?;
        let validated = validate_executable_path(&good_bin, "jre")?;
        assert!(validated.is_absolute());

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn build_launch_plan_enumerates_jars_and_stages_bridge_jar_atomically_and_refuses_symlink_dest()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = make_private_temp_dir("plan")?;
        let bin = dir.join("fake-java");
        fs::write(&bin, b"#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700))?;

        let rl_home = dir.join("runelite");
        let repo_dir = rl_home.join("repository2");
        fs::create_dir_all(&repo_dir)?;
        fs::write(repo_dir.join("b.jar"), b"jar-b")?;
        fs::write(repo_dir.join("a.jar"), b"jar-a")?;
        fs::write(repo_dir.join("ignored.txt"), b"skip")?;

        let src_bridge = dir.join("owo-osrs-bridge.jar");
        fs::write(&src_bridge, b"PK\x03\x04bridge-jar-bytes")?;
        fs::set_permissions(&src_bridge, fs::Permissions::from_mode(0o644))?;

        let extra_jar = dir.join("play-kit.jar");
        fs::write(&extra_jar, b"PK\x03\x04play-kit")?;
        fs::set_permissions(&extra_jar, fs::Permissions::from_mode(0o644))?;

        let cfg = LauncherConfig {
            jre_path: Some(bin),
            runelite_home: Some(rl_home.clone()),
            repo_dir: Some(repo_dir),
            play_kit_jar: Some(extra_jar),
            bridge_jar_source: Some(src_bridge),
            owo_home: Some(dir.join("owo-home")),
            ..LauncherConfig::default()
        };

        let plan = build_launch_plan(&cfg)?;
        let cp_idx = plan
            .args
            .iter()
            .position(|a| a == "-cp")
            .ok_or("missing -cp arg")?;
        let cp_val = &plan.args[cp_idx + 1];
        assert!(cp_val.contains("a.jar"));
        assert!(cp_val.contains("b.jar"));
        assert!(cp_val.contains("play-kit.jar"));
        assert!(!cp_val.contains("ignored.txt"));
        assert!(plan.args.iter().any(|a| a == RUNELITE_MAIN_CLASS));
        assert!(plan.args.iter().any(|a| a == "--developer-mode"));

        let staged = rl_home
            .join("sideloaded-plugins")
            .join(BRIDGE_PLUGIN_JAR_NAME);
        assert_eq!(plan.staged_bridge_jar.as_deref(), Some(staged.as_path()));
        assert_eq!(fs::read(&staged)?, b"PK\x03\x04bridge-jar-bytes");

        // Replacing staged destination with a symlink must be refused fail-closed.
        let decoy = dir.join("decoy.jar");
        fs::write(&decoy, b"decoy")?;
        fs::remove_file(&staged)?;
        symlink(&decoy, &staged)?;
        assert!(stage_bridge_plugin_jar(&cfg).is_err());

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[tokio::test]
    async fn pgid_spawn_and_sigkill_escalation_terminate_stubborn_child()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = make_private_temp_dir("pgid")?;
        let ready_file = dir.join("ready");
        let stubborn = dir.join("stubborn-java");
        fs::write(
            &stubborn,
            format!(
                "#!/bin/sh\ntrap '' TERM\nprintf ok > \"{}\"\nwhile true; do sleep 1; done\n",
                ready_file.display()
            ),
        )?;
        fs::set_permissions(&stubborn, fs::Permissions::from_mode(0o700))?;

        let rl_home = dir.join("runelite");
        let repo_dir = rl_home.join("repository2");
        fs::create_dir_all(&repo_dir)?;
        fs::write(repo_dir.join("client.jar"), b"jar")?;

        let cfg = LauncherConfig {
            jre_path: Some(stubborn),
            runelite_home: Some(rl_home),
            repo_dir: Some(repo_dir),
            owo_home: Some(dir.join("owo-home")),
            close_grace: Duration::from_millis(80),
            sigterm_grace: Duration::from_millis(120),
            ..LauncherConfig::default()
        };
        let plan = build_launch_plan(&cfg)?;
        let mut child = spawn_managed_child(&plan)?;
        assert_eq!(child.pgid, libc::pid_t::try_from(child.pid)?);

        for _ in 0..100 {
            if ready_file.is_file() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(ready_file.is_file(), "stubborn child did not signal readiness");

        let esc = stop_managed_child(
            &mut child,
            false,
            cfg.close_grace,
            cfg.sigterm_grace,
        )
        .await?;
        assert_eq!(esc, StopEscalation::SigKill);

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
