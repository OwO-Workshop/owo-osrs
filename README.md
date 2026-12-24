# OwO OSRS (`owo-osrs`)

Old School RuneScape (RuneLite) integration for **The OwO Line v2**:

- Launches and closes RuneLite locally through OwO Control (`owo osrs launch`, `owo osrs close`, `⌘N×2` search in OwO Mux, or opt-in shell aliases).
- Spawns RuneLite's bundled JRE directly in its own process group (`setpgid(0, 0)`) with zero shell invocation and automatic `owo-osrs-bridge.jar` staging into `~/.runelite/sideloaded-plugins/`.
- Docks RuneLite's window directly into OwO Mux's center pane with **zero Accessibility TCC** (Mux publishes center-pane bounds to `owod` `StateTable`; the RuneLite bridge moves its own `JFrame`).
- Surfaces RuneLite notifications and optional `ConstsExpPlugin` alerts as `"attn"` on the `"Old School RuneScape"` left-rail tab in OwO Mux, and exposes `osrs.status` + zero-TCC `osrs.capture` / `osrs.screenshot` (`DrawManager` PNG validation + `sha256`) over OwO Control (`owo` CLI, `owo capture osrs`, and `owo mcp`).

## Architecture: Single-Socket IPC & `--bridge-stdio`

`owo-osrs` preserves The OwO Line's strict single-socket architecture (`~/.owo/global/run/owod.sock` only — zero side sockets, zero TCP, zero `std::net::`):

1. **`owo-osrsd` (`service_id: "osrs"`)** runs as an on-demand `LSUIElement` bundle (`OwO OSRS.app`, `dev.owo.osrsd`), connecting outbound-only to `owod.sock` via `owo-ctl` verified peer-auth (`0700`/`0600` modes, symlink refusal, `LOCAL_PEERTOKEN`, Team-ID enforcement, and post-`hello` cold-`launchd` re-verification).
2. **`owo-osrsd --bridge-stdio --socket <path>`** acts as an OwO-signed stdio relay child spawned by the Java 11 RuneLite plugin (`OWO_OSRSD_BIN`). Because signed `owod` requires OwO's Apple Team ID while RuneLite's bundled JRE is signed by Eclipse Adoptium, `--bridge-stdio` dials `owod.sock` with full `owo-ctl` peer-auth and relays `u32 BE` length-prefixed JSON frames 1:1 over anonymous `stdin`/`stdout` pipes (`MAX_FRAME_BYTES` enforced).

## Optional Shell Aliases

Add these opt-in aliases to your `~/.zshrc` or `~/.bashrc` to launch RuneLite through OwO Control from any shell:

```sh
alias osrs='owo osrs launch'
alias runescape='owo osrs launch'
```

## Verification

```sh
bash scripts/ci.sh
OWO_REQUIRE_OWOD_CONFORMANCE=1 cargo test --locked --test owod_conformance
```
