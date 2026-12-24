#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

# Hermetic local CI isolation: prevent host env leaks, LaunchAgents/app launches,
# and /Applications/OwO *.app bundle contamination on developer Macs.
unset OWO_HOME OWO_CTL_SOCK OWO_PREFIX OWO_DEV_CERT OWO_CODESIGN_IDENTITY OWO_TEAM_ID HOMEBREW_PREFIX OWO_TEST_BIN_DIR OWOD_BIN OWO_BIN OWO_REQUIRE_OWOD_CONFORMANCE
export OWO_LAUNCHCTL=forbid
export OWO_APP_LAUNCH=forbid
export OWO_APP_BUNDLE_DIRS=""

echo "==> [1/6] cargo test --locked"
cargo test --locked

echo "==> [2/6] cargo clippy --locked --all-targets -- -D warnings"
cargo clippy --locked --all-targets -- -D warnings

echo "==> [3/6] RuneLite plugin Java 11 tests, build & JAR hygiene"
(
  cd "$ROOT_DIR/runelite-plugin"
  ./gradlew --no-daemon test jar
)
BRIDGE_JAR="$ROOT_DIR/runelite-plugin/build/libs/owo-osrs-bridge.jar"
python3 - "$BRIDGE_JAR" <<'PY'
import struct
import sys
import zipfile
from pathlib import Path

jar_path = Path(sys.argv[1])
if not jar_path.is_file() or jar_path.is_symlink():
    raise SystemExit(f"missing or symlink bridge jar: {jar_path}")
size = jar_path.stat().st_size
if size == 0 or size >= 51200:
    raise SystemExit(f"owo-osrs-bridge.jar size {size} bytes must be < 50 KB (51200 B)")

with zipfile.ZipFile(jar_path, "r") as zf:
    names = zf.namelist()
    if "dev/owo/osrs/OwoOsrsBridgePlugin.class" not in names:
        raise SystemExit("owo-osrs-bridge.jar missing OwoOsrsBridgePlugin.class")
    class_count = 0
    for name in names:
        if name.startswith(("net/runelite/", "com/google/gson/", "org/slf4j/")):
            raise SystemExit(f"forbidden shaded dependency in owo-osrs-bridge.jar: {name}")
        if name.endswith(".class"):
            class_count += 1
            data = zf.read(name)
            if len(data) < 8 or data[:4] != b"\xca\xfe\xba\xbe":
                raise SystemExit(f"invalid class file magic in {name}")
            _minor, major = struct.unpack(">HH", data[4:8])
            if major != 55:
                raise SystemExit(f"{name} compiled with major version {major}, expected 55 (Java 11)")
    if class_count == 0:
        raise SystemExit("owo-osrs-bridge.jar contains no compiled classes")
    print(f"ok: owo-osrs-bridge.jar verified ({size} bytes, {class_count} Java 11 classes)")
PY

echo "==> [4/6] OwO OSRS.app packaging & manifest check (with owo-osrs-bridge.jar)"
bash scripts/package-app.sh --check --no-sign --plugin-jar "$BRIDGE_JAR"

echo "==> [5/6] Zone B1 zero-network & zero-shell boundary check"
PKG_TREE="$(cargo tree --locked --prefix none)"
if printf '%s\n' "$PKG_TREE" | grep -Eq '^(reqwest|hyper|ureq|surf|isahc|awc)\b'; then
  echo "ERROR: owo-osrsd MUST NOT depend on HTTP/network crates (reqwest/hyper/ureq/surf/isahc/awc)" >&2
  exit 1
fi
if grep -rnE '\bstd::net::' src/; then
  echo "ERROR: owo-osrsd MUST NOT use std::net:: in src/" >&2
  exit 1
fi
if grep -rnE '\bCommand::new\("(/bin/)?(sh|bash|zsh)"\)' src/; then
  echo "ERROR: owo-osrsd MUST NOT invoke shells via Command::new in src/" >&2
  exit 1
fi
if grep -rnE '\b(java\.net\.(Socket|ServerSocket|DatagramSocket|HttpURLConnection|URLConnection)|java\.net\.http\.HttpClient|Runtime\.getRuntime\(\)\.exec)\b' runelite-plugin/src/main/; then
  echo "ERROR: runelite-plugin MUST NOT open network sockets/HTTP or invoke Runtime.exec" >&2
  exit 1
fi

echo "==> [6/6] ADR-0002 check: zero personal/machine paths in tracked files"
FORBIDDEN_REGEX="(/""Users/|/""Volumes/|/""opt/homebrew)"
TRACKED_FILES="$(git ls-files -- ':!*.ttf' ':!*.png' ':!*.icns' ':!*.jar')"
if [ -n "$TRACKED_FILES" ]; then
  if printf '%s\n' "$TRACKED_FILES" | xargs grep -nE "$FORBIDDEN_REGEX"; then
    echo "ERROR: ADR-0002 violation — personal or machine-specific path found in tracked files" >&2
    exit 1
  fi
fi

echo "==> All CI checks passed!"
