// SPDX-License-Identifier: Apache-2.0

//! `owo-osrsd` binary entry point:
//! - Default daemon mode: connects outbound-only to `owod.sock` (`service_id: "osrs"`).
//! - `--bridge-stdio --socket <path>`: OwO-signed child relay helper forwarding `u32 BE` JSON
//!   frames 1:1 between `stdin`/`stdout` and `owod.sock`.
//! - `--doctor [--socket <path>] [--json]`: verifies `owod.sock` peer auth, RuneLite JRE,
//!   repository JARs, capture directory hygiene, and bundled bridge plugin JAR.
//! - `--version`: prints package version.

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use owo_osrsd::bridge_stdio::run_bridge_stdio;
use owo_osrsd::daemon::{connect_and_run, default_peer_auth_policy, resolve_socket_path};
use owo_osrsd::launcher::{
    LauncherConfig, collect_repository_jars, expand_owo_home, validate_executable_path,
    validate_jar_path,
};
use owo_osrsd::service::OsrsService;
use serde::Serialize;

fn print_usage() {
    println!(
        "Usage:\n\
         \x20 owo-osrsd [--socket <path>]\n\
         \x20 owo-osrsd --bridge-stdio [--socket <path>]\n\
         \x20 owo-osrsd --doctor [--socket <path>] [--json]\n\
         \x20 owo-osrsd --version\n\
         \n\
         Connects outbound-only to owod.sock ($OWO_CTL_SOCK or ${{OWO_HOME}}/global/run/owod.sock)."
    );
}

fn resolve_effective_socket(cli_socket: Option<&Path>) -> Result<PathBuf, String> {
    match cli_socket {
        Some(p) => {
            let expanded = expand_owo_home(p);
            resolve_socket_path(Some(&expanded))
        }
        None => resolve_socket_path(None),
    }
    .map_err(|err| format!("cannot resolve owod socket path: {err}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum DoctorStatus {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct DoctorCheck {
    id: &'static str,
    status: DoctorStatus,
    detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct DoctorReport {
    version: String,
    socket_path: String,
    ok: bool,
    checks: Vec<DoctorCheck>,
}

fn check_owod_socket(socket_path: &Path) -> DoctorCheck {
    let policy = match default_peer_auth_policy() {
        Ok(p) => p,
        Err(err) => {
            return DoctorCheck {
                id: "owod_socket",
                status: DoctorStatus::Fail,
                detail: format!("peer-auth policy error for {}: {err}", socket_path.display()),
            };
        }
    };
    match owo_ctl::transport::connect_verified_with_policy(
        socket_path,
        Duration::from_secs(2),
        &policy,
    ) {
        Ok((_stream, _peer)) => DoctorCheck {
            id: "owod_socket",
            status: DoctorStatus::Pass,
            detail: format!("verified connection to {}", socket_path.display()),
        },
        Err(err) => DoctorCheck {
            id: "owod_socket",
            status: DoctorStatus::Fail,
            detail: format!("unable to verify {}: {err}", socket_path.display()),
        },
    }
}

fn check_runelite_jre(cfg: &LauncherConfig) -> DoctorCheck {
    let raw = cfg.raw_executable_path();
    match validate_executable_path(&raw, "osrs.jre_path") {
        Ok(canonical) => DoctorCheck {
            id: "runelite_jre",
            status: DoctorStatus::Pass,
            detail: format!("verified executable {}", canonical.display()),
        },
        Err(err) if fs::symlink_metadata(&raw).is_err() => DoctorCheck {
            id: "runelite_jre",
            status: DoctorStatus::Warn,
            detail: format!("RuneLite JRE not installed at {} ({err})", raw.display()),
        },
        Err(err) => DoctorCheck {
            id: "runelite_jre",
            status: DoctorStatus::Fail,
            detail: format!("invalid RuneLite JRE {}: {err}", raw.display()),
        },
    }
}

fn check_runelite_repo(cfg: &LauncherConfig) -> DoctorCheck {
    let Some(repo_dir) = cfg.effective_repo_dir() else {
        return DoctorCheck {
            id: "runelite_repo",
            status: DoctorStatus::Warn,
            detail: "HOME unset; cannot inspect ~/.runelite/repository2".to_owned(),
        };
    };
    match collect_repository_jars(&repo_dir) {
        Ok(jars) => DoctorCheck {
            id: "runelite_repo",
            status: DoctorStatus::Pass,
            detail: format!("{} JARs found in {}", jars.len(), repo_dir.display()),
        },
        Err(err) if fs::symlink_metadata(&repo_dir).is_err() => DoctorCheck {
            id: "runelite_repo",
            status: DoctorStatus::Warn,
            detail: format!(
                "RuneLite repository2 not yet populated at {} ({err})",
                repo_dir.display()
            ),
        },
        Err(err) => DoctorCheck {
            id: "runelite_repo",
            status: DoctorStatus::Warn,
            detail: format!("RuneLite repository2 check warning: {err}"),
        },
    }
}

fn check_captures_dir(cfg: &LauncherConfig) -> DoctorCheck {
    let Some(owo_home) = cfg.effective_owo_home() else {
        return DoctorCheck {
            id: "captures_dir",
            status: DoctorStatus::Fail,
            detail: "neither OWO_HOME nor HOME is set".to_owned(),
        };
    };
    let captures_dir = owo_home.join("global").join("captures");
    match fs::symlink_metadata(&captures_dir) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => DoctorCheck {
            id: "captures_dir",
            status: DoctorStatus::Fail,
            detail: format!(
                "{} must be a regular non-symlink directory",
                captures_dir.display()
            ),
        },
        Ok(meta) => {
            let mode = meta.permissions().mode() & 0o777;
            if mode == 0o700 {
                DoctorCheck {
                    id: "captures_dir",
                    status: DoctorStatus::Pass,
                    detail: format!("{} (mode 0700)", captures_dir.display()),
                }
            } else {
                DoctorCheck {
                    id: "captures_dir",
                    status: DoctorStatus::Warn,
                    detail: format!(
                        "{} has mode {:04o}; will enforce 0700 on capture",
                        captures_dir.display(),
                        mode
                    ),
                }
            }
        }
        Err(_) => DoctorCheck {
            id: "captures_dir",
            status: DoctorStatus::Pass,
            detail: format!("{} (will be created 0700 on first capture)", captures_dir.display()),
        },
    }
}

fn check_bridge_plugin_jar(cfg: &LauncherConfig) -> DoctorCheck {
    let Some(jar_path) = cfg.raw_bridge_jar_source() else {
        return DoctorCheck {
            id: "bridge_plugin_jar",
            status: DoctorStatus::Warn,
            detail: "cannot resolve bundle Resources path for owo-osrs-bridge.jar".to_owned(),
        };
    };
    if fs::symlink_metadata(&jar_path).is_err() {
        return DoctorCheck {
            id: "bridge_plugin_jar",
            status: DoctorStatus::Warn,
            detail: format!(
                "bundled bridge plugin not present at {} (optional until plugin packaged)",
                jar_path.display()
            ),
        };
    }
    match validate_jar_path(&jar_path, "bridge_plugin_jar") {
        Ok(canonical) => DoctorCheck {
            id: "bridge_plugin_jar",
            status: DoctorStatus::Pass,
            detail: format!("bundled bridge plugin ready at {}", canonical.display()),
        },
        Err(err) => DoctorCheck {
            id: "bridge_plugin_jar",
            status: DoctorStatus::Fail,
            detail: format!("invalid bundled bridge plugin: {err}"),
        },
    }
}

fn run_doctor(socket_path: &Path, json_output: bool) -> ExitCode {
    let cfg = LauncherConfig::default();
    let checks = vec![
        check_owod_socket(socket_path),
        check_runelite_jre(&cfg),
        check_runelite_repo(&cfg),
        check_captures_dir(&cfg),
        check_bridge_plugin_jar(&cfg),
    ];
    let ok = checks.iter().all(|c| c.status != DoctorStatus::Fail);
    let report = DoctorReport {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        socket_path: socket_path.to_string_lossy().into_owned(),
        ok,
        checks,
    };

    if json_output {
        match serde_json::to_string_pretty(&report) {
            Ok(text) => println!("{text}"),
            Err(err) => {
                eprintln!("owo-osrsd: failed serializing doctor report: {err}");
                return ExitCode::from(1);
            }
        }
    } else {
        println!(
            "owo-osrsd {} doctor (socket={})",
            report.version, report.socket_path
        );
        for check in &report.checks {
            let tag = match check.status {
                DoctorStatus::Pass => "PASS",
                DoctorStatus::Warn => "WARN",
                DoctorStatus::Fail => "FAIL",
            };
            println!("  [{tag}] {}: {}", check.id, check.detail);
        }
    }

    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let mut cli_socket: Option<PathBuf> = None;
    let mut bridge_stdio = false;
    let mut doctor = false;
    let mut json_output = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => {
                let Some(val) = args.next().filter(|v| !v.is_empty()) else {
                    eprintln!("owo-osrsd: --socket requires a path");
                    return ExitCode::from(2);
                };
                cli_socket = Some(PathBuf::from(val));
            }
            "--bridge-stdio" => {
                bridge_stdio = true;
            }
            "--doctor" => {
                doctor = true;
            }
            "--json" => {
                json_output = true;
            }
            "--version" | "-V" => {
                println!("owo-osrsd {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "--help" | "-h" => {
                print_usage();
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("owo-osrsd: unknown argument '{other}'");
                print_usage();
                return ExitCode::from(2);
            }
        }
    }

    if bridge_stdio && doctor {
        eprintln!("owo-osrsd: --bridge-stdio and --doctor are mutually exclusive");
        return ExitCode::from(2);
    }

    let socket_path = match resolve_effective_socket(cli_socket.as_deref()) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("owo-osrsd: {msg}");
            return ExitCode::from(1);
        }
    };

    if doctor {
        return run_doctor(&socket_path, json_output);
    }

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("owo-osrsd: failed initializing Tokio runtime: {err}");
            return ExitCode::from(1);
        }
    };

    if bridge_stdio {
        let code = match rt.block_on(run_bridge_stdio(&socket_path)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("owo-osrsd --bridge-stdio: {err}");
                ExitCode::from(1)
            }
        };
        // `tokio::io::stdin()` uses an uncancellable blocking read thread; do not let
        // `Runtime::drop` block forever after `owod.sock` closes while parent stdin stays open.
        rt.shutdown_background();
        return code;
    }

    let service = Arc::new(OsrsService::new(LauncherConfig {
        socket_path: Some(socket_path.clone()),
        ..LauncherConfig::default()
    }));

    match rt.block_on(connect_and_run(&socket_path, service)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("owo-osrsd: {err}");
            ExitCode::from(1)
        }
    }
}
