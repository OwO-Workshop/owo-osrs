# OwO OSRS (`owo-osrs`)

Old School RuneScape (RuneLite) integration for **The OwO Line v2**:

- Launches and closes RuneLite locally through OwO Control (`owo osrs launch`, `owo osrs close`, `⌘N×2` search in OwO Mux, or `runescape` / `osrs` shell alias).
- Docks RuneLite's window directly into OwO Mux's center pane with **zero Accessibility TCC** (Mux publishes its own center-pane bounds to `owod` `StateTable`; the RuneLite bridge moves its own `JFrame`).
- Surfaces RuneLite notifications and optional `ConstsExpPlugin` alerts as `"attn"` on the `"Old School RuneScape"` left-rail tab in OwO Mux, and exposes `osrs.status` + zero-TCC `osrs.screenshot` (`DrawManager`) over OwO Control (`owo` CLI and `owo mcp`).
