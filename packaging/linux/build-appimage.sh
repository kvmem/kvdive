#!/usr/bin/env bash
# Stage an AppDir and build a portable Linux AppImage for KV-Dive (x86_64 / aarch64).
#
# Usage:
#   bash packaging/linux/build-appimage.sh [--no-build] [--binary PATH] [--out-dir dist] [--appdir-only]
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$REPO"

NO_BUILD=0
APPDIR_ONLY=0
OUT_DIR="dist"
BIN_OVERRIDE=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --no-build) NO_BUILD=1; shift ;;
    --appdir-only) APPDIR_ONLY=1; shift ;;
    --binary) BIN_OVERRIDE="$2"; shift 2 ;;
    --out-dir) OUT_DIR="$2"; shift 2 ;;
    -h|--help)
      sed -n '2,6p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *) echo "ERROR: unknown argument: $1" >&2; exit 2 ;;
  esac
done

VERSION="$(awk '
  /^\[workspace\.package\]/ { in_ws=1; next }
  /^\[/ { in_ws=0 }
  in_ws && /^version[[:space:]]*=/ {
    sub(/^[^"]*"/, "", $0); sub(/".*/, "", $0); print $0; exit
  }
' "$REPO/Cargo.toml")"

if [[ -z "$VERSION" ]]; then
  echo "ERROR: could not parse [workspace.package].version from Cargo.toml" >&2
  exit 1
fi

ARCH="$(uname -m)"

if [[ -n "$BIN_OVERRIDE" ]]; then
  BIN="$BIN_OVERRIDE"
else
  if [[ "$NO_BUILD" -eq 0 ]]; then
    echo "[build-appimage] Building kv-dive v${VERSION} (release, locked)..."
    cargo build --release --locked --bin kv-dive
  fi
  TARGET_ROOT="${CARGO_TARGET_DIR:-$REPO/target}"
  BIN="$TARGET_ROOT/release/kv-dive"
fi

if [[ ! -x "$BIN" ]]; then
  echo "ERROR: executable binary not found at: $BIN" >&2
  exit 1
fi

mkdir -p "$OUT_DIR"
APPDIR="${OUT_DIR}/KV-Dive.AppDir"
rm -rf "$APPDIR"

mkdir -p \
  "${APPDIR}/usr/bin" \
  "${APPDIR}/usr/share/applications" \
  "${APPDIR}/usr/share/icons/hicolor/scalable/apps" \
  "${APPDIR}/usr/share/doc/kv-dive"

install -m 0755 "$BIN" "${APPDIR}/usr/bin/kv-dive"

cat > "${APPDIR}/AppRun" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
HERE="$(dirname "$(readlink -f "$0")")"
export DIVE_APPDIR="$HERE"
exec "${HERE}/usr/bin/kv-dive" "$@"
EOF
chmod 0755 "${APPDIR}/AppRun"

cat > "${APPDIR}/kv-dive.desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=KV-Dive
GenericName=Desktop AI Agent
Comment=Native Rust local voice and MCP desktop agent
Exec=kv-dive
Icon=kv-dive
Terminal=false
Categories=Utility;Development;Accessibility;
Keywords=agent;mcp;voice;desktop;automation;
StartupNotify=false
EOF
chmod 0644 "${APPDIR}/kv-dive.desktop"
cp "${APPDIR}/kv-dive.desktop" "${APPDIR}/usr/share/applications/kv-dive.desktop"

cat > "${APPDIR}/kv-dive.svg" <<'EOF'
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 128" width="128" height="128">
  <defs>
    <linearGradient id="bg" x1="0%" y1="0%" x2="100%" y2="100%">
      <stop offset="0%" stop-color="#0f172a"/>
      <stop offset="100%" stop-color="#1d4ed8"/>
    </linearGradient>
  </defs>
  <rect width="128" height="128" rx="28" fill="url(#bg)"/>
  <path d="M34 34h16v24l24-24h20L66 62l30 32H75L50 67v27H34z" fill="#f8fafc"/>
</svg>
EOF
chmod 0644 "${APPDIR}/kv-dive.svg"
cp "${APPDIR}/kv-dive.svg" "${APPDIR}/usr/share/icons/hicolor/scalable/apps/kv-dive.svg"

for doc in LICENSE THIRD_PARTY_NOTICES.md README.md CHANGELOG.md SECURITY.md KV-Dive.settings.example.json; do
  if [[ -f "$REPO/$doc" ]]; then
    install -m 0644 "$REPO/$doc" "${APPDIR}/usr/share/doc/kv-dive/$doc"
  fi
done

echo "[build-appimage] Staged AppDir: ${APPDIR}"

if [[ "$APPDIR_ONLY" -eq 1 ]]; then
  echo "[build-appimage] --appdir-only specified; skipping appimagetool invocation."
  exit 0
fi

TOOL="${APPIMAGETOOL:-}"
if [[ -z "$TOOL" ]]; then
  if command -v appimagetool >/dev/null 2>&1; then
    TOOL="$(command -v appimagetool)"
  elif command -v appimagetool-x86_64.AppImage >/dev/null 2>&1; then
    TOOL="$(command -v appimagetool-x86_64.AppImage)"
  fi
fi

if [[ -z "$TOOL" ]]; then
  echo "ERROR: appimagetool not found in PATH (set APPIMAGETOOL=/path/to/appimagetool or pass --appdir-only)." >&2
  exit 1
fi

OUT_IMAGE="${OUT_DIR}/KV-Dive-${VERSION}-${ARCH}.AppImage"
ARCH="$ARCH" "$TOOL" "$APPDIR" "$OUT_IMAGE"
chmod 0755 "$OUT_IMAGE"

if command -v sha256sum >/dev/null 2>&1; then
  (cd "$OUT_DIR" && sha256sum "$(basename "$OUT_IMAGE")" > "$(basename "$OUT_IMAGE").sha256")
else
  (cd "$OUT_DIR" && shasum -a 256 "$(basename "$OUT_IMAGE")" > "$(basename "$OUT_IMAGE").sha256")
fi

echo "[build-appimage] Created: ${OUT_IMAGE} ($(wc -c < "$OUT_IMAGE" | tr -d ' ') bytes)"
cat "${OUT_IMAGE}.sha256"
