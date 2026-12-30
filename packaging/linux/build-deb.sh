#!/usr/bin/env bash
# Build a Debian/Ubuntu .deb package for KV-Dive (Linux x64 / arm64).
#
# Usage:
#   bash packaging/linux/build-deb.sh [--no-build] [--binary PATH] [--out-dir dist] [--arch amd64]
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$REPO"

NO_BUILD=0
OUT_DIR="dist"
BIN_OVERRIDE=""
DEB_ARCH=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --no-build) NO_BUILD=1; shift ;;
    --binary) BIN_OVERRIDE="$2"; shift 2 ;;
    --out-dir) OUT_DIR="$2"; shift 2 ;;
    --arch) DEB_ARCH="$2"; shift 2 ;;
    -h|--help)
      sed -n '2,6p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *) echo "ERROR: unknown argument: $1" >&2; exit 2 ;;
  esac
done

if ! command -v dpkg-deb >/dev/null 2>&1; then
  echo "ERROR: dpkg-deb not found. Install 'dpkg' on Debian/Ubuntu to build .deb packages." >&2
  exit 1
fi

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

if [[ -z "$DEB_ARCH" ]]; then
  UNAME_ARCH="$(uname -m)"
  case "$UNAME_ARCH" in
    x86_64) DEB_ARCH="amd64" ;;
    aarch64|arm64) DEB_ARCH="arm64" ;;
    *) DEB_ARCH="$UNAME_ARCH" ;;
  esac
fi

if [[ -n "$BIN_OVERRIDE" ]]; then
  BIN="$BIN_OVERRIDE"
else
  if [[ "$NO_BUILD" -eq 0 ]]; then
    echo "[build-deb] Building kv-dive v${VERSION} (release, locked)..."
    cargo build --release --locked --bin kv-dive
  fi
  TARGET_ROOT="${CARGO_TARGET_DIR:-$REPO/target}"
  BIN="$TARGET_ROOT/release/kv-dive"
fi

if [[ ! -x "$BIN" ]]; then
  echo "ERROR: executable binary not found at: $BIN" >&2
  exit 1
fi

PKG_NAME="kv-dive_${VERSION}_${DEB_ARCH}"
STAGE_PARENT="$(mktemp -d)"
trap 'rm -rf "$STAGE_PARENT"' EXIT
STAGE_DIR="${STAGE_PARENT}/${PKG_NAME}"

mkdir -p \
  "${STAGE_DIR}/DEBIAN" \
  "${STAGE_DIR}/usr/bin" \
  "${STAGE_DIR}/usr/share/applications" \
  "${STAGE_DIR}/usr/share/icons/hicolor/scalable/apps" \
  "${STAGE_DIR}/usr/share/doc/kv-dive"

install -m 0755 "$BIN" "${STAGE_DIR}/usr/bin/kv-dive"

cat > "${STAGE_DIR}/usr/share/applications/kv-dive.desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=KV-Dive
GenericName=Desktop AI Agent
Comment=Native Rust local voice and MCP desktop agent
Exec=/usr/bin/kv-dive
Icon=kv-dive
Terminal=false
Categories=Utility;Development;Accessibility;
Keywords=agent;mcp;voice;desktop;automation;
StartupNotify=false
EOF
chmod 0644 "${STAGE_DIR}/usr/share/applications/kv-dive.desktop"

cat > "${STAGE_DIR}/usr/share/icons/hicolor/scalable/apps/kv-dive.svg" <<'EOF'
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
chmod 0644 "${STAGE_DIR}/usr/share/icons/hicolor/scalable/apps/kv-dive.svg"

install -m 0644 "$REPO/LICENSE" "${STAGE_DIR}/usr/share/doc/kv-dive/copyright"
for doc in THIRD_PARTY_NOTICES.md README.md CHANGELOG.md SECURITY.md KV-Dive.settings.example.json; do
  if [[ -f "$REPO/$doc" ]]; then
    install -m 0644 "$REPO/$doc" "${STAGE_DIR}/usr/share/doc/kv-dive/$doc"
  fi
done

INSTALLED_KB="$(du -sk "${STAGE_DIR}/usr" | awk '{print $1}')"

cat > "${STAGE_DIR}/DEBIAN/control" <<EOF
Package: kv-dive
Version: ${VERSION}
Section: utils
Priority: optional
Architecture: ${DEB_ARCH}
Installed-Size: ${INSTALLED_KB}
Maintainer: KVMem Contributors <maintainers@kvmem.org>
Homepage: https://github.com/kvmem/kvdive
Depends: libc6 (>= 2.31), libx11-6
Recommends: libgtk-3-0, libwebkit2gtk-4.1-0 | libwebkit2gtk-4.0-37, libasound2 | libasound2t64
Description: Native Rust local voice and MCP desktop agent
 KV-Dive is a single-binary native Rust desktop agent for Linux (X11) and
 Windows. It provides AT-SPI2 accessibility grounding, visual servoing,
 declarative parameterized desktop routines, redacted audit trails with
 pre-edit file rollback snapshots, and a 16-tool stdio MCP server.
EOF
chmod 0644 "${STAGE_DIR}/DEBIAN/control"

mkdir -p "$OUT_DIR"
DEB_PATH="${OUT_DIR}/${PKG_NAME}.deb"

if dpkg-deb --help 2>&1 | grep -q -- '--root-owner-group'; then
  dpkg-deb --build --root-owner-group "$STAGE_DIR" "$DEB_PATH"
else
  dpkg-deb --build "$STAGE_DIR" "$DEB_PATH"
fi

if command -v sha256sum >/dev/null 2>&1; then
  (cd "$OUT_DIR" && sha256sum "${PKG_NAME}.deb" > "${PKG_NAME}.deb.sha256")
else
  (cd "$OUT_DIR" && shasum -a 256 "${PKG_NAME}.deb" > "${PKG_NAME}.deb.sha256")
fi

echo "[build-deb] Created: ${DEB_PATH} ($(wc -c < "$DEB_PATH" | tr -d ' ') bytes)"
cat "${OUT_DIR}/${PKG_NAME}.deb.sha256"
dpkg-deb --info "$DEB_PATH"
