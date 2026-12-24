# OwO OSRS (`owo-osrs`)

Follow workspace rules in `../AGENTS.md` and the OwO Harness rules.

## Repository Layout

Single package combining the OwO Control daemon (`owo-osrsd`), signed `--bridge-stdio` IPC helper, and the RuneLite bridge plugin:
- `owo-osrsd` (Rust binary, `service_id: "osrs"`): Connects outbound-only to `owod.sock` (`u32` BE JSON, zero side sockets, zero `std::net::`), manages local RuneLite direct-JRE process-group lifecycle (`setpgid(0, 0)`), exposes `osrs.launch`, `osrs.close`, `osrs.status`, `osrs.capture` (`osrs.screenshot` alias, `supports_capture: true`), and publishes `StateTable` key `osrs.session` (`<= 4_096` B JSON).
- `owo-osrsd --bridge-stdio --socket <path>`: OwO-signed child relay helper spawned by the Java 11 RuneLite plugin. Because live signed `owod` enforces OwO's Apple Team ID while RuneLite's bundled JRE is signed by Eclipse Adoptium, the plugin spawns `owo-osrsd --bridge-stdio` (located via `OWO_OSRSD_BIN`) which connects to `owod.sock` via `owo-ctl` verified peer-auth and relays `u32 BE` length-prefixed JSON frames 1:1 over anonymous `stdin`/`stdout` pipes — zero side sockets and zero `owod` security weakening.
- `runelite-plugin/` (Java 11 Gradle project, `owo-osrs-bridge`): Connects through `owo-osrsd --bridge-stdio` as a normal `PeerRole::Client` (keeping `service_id: "osrs"` unique), docks its own `JFrame` (`0` TCC), reports notifications to `"attn"`, captures screenshots via RuneLite `DrawManager` (`0` TCC), and exits cleanly on `osrs.cmd.close`.
- `owo-component.json`: OwO v2 component manifest (`schema_version: 2`, `service_id: "osrs"`, `display_name: "Old School RuneScape (OSRS)"`, `bundle_name: "OwO OSRS.app"`, `launch.on_demand: true`, `launch.run_at_load: false`, `launch.label: "dev.owo.osrsd"`).

## Hard Rules

- Single-socket IPC via `~/.owo/global/run/owod.sock` only — zero side sockets, zero TCP, zero `std::net::` (`CHARTER.md` §3).
- Zero shell invocation (`sh -c`) and zero `/tmp` scratch/socket paths in production code.
- Zero Accessibility TCC and zero Screen Recording TCC (`JFrame` self-docking + `DrawManager` in-process screenshots).
- Zero personal usernames, home paths, or volume paths in any tracked file (`ADR-0002`).
- Rust: `#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]`, zero `todo!()`, `unimplemented!()`, or `dbg!()`; keep `cargo test --locked` and `cargo clippy --locked --all-targets -- -D warnings` clean.
- Tier 5 Control Parity: every human action (`launch`, `close`, `status`, `capture` / `screenshot`) must work identically across UI, `owo osrs ...` / `owo capture osrs` CLI, and `owo mcp` (`owo_osrs_*`) through `owod`.

## Ticket runbook

- Merge level: Free rein. Agents may merge after reviews and checks pass (`RULE-013`).
- Deploy: no deploy. Merging to `main` ships nothing on its own; releases are bottled separately via `OwO-Workshop/homebrew-owo`.
- Merge deploys: no.
- Autonomous deploy: no.
- Deploy window and freeze: none.
