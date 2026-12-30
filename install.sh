#!/usr/bin/env bash
# Installs or updates Sky Crash for the current user. No root needed.
#   install.sh                 use the prebuilt binary, or build if it is behind main
#   install.sh --from-source   always build
#   install.sh --uninstall     remove it (your config stays)
set -euo pipefail

REPO="23wert234-cell/sky-crash"
RELEASE="https://github.com/$REPO/releases/download/latest"
RAW="https://raw.githubusercontent.com/$REPO/main"
BIN_DIR="$HOME/.local/bin"
BIN="$BIN_DIR/sky-crash"
CONFIG="${XDG_CONFIG_HOME:-$HOME/.config}/sky-crash/config.toml"
DATA="${XDG_DATA_HOME:-$HOME/.local/share}"
APPS="$DATA/applications"
ICONS="$DATA/icons/hicolor/scalable/apps"
HYPR="${XDG_CONFIG_HOME:-$HOME/.config}/hypr"
AUTOSTART="${XDG_CONFIG_HOME:-$HOME/.config}/autostart"

say() { printf '%s\n' "$*"; }

if [ "${1:-}" = "--uninstall" ]; then
  "$BIN" quit 2>/dev/null || true
  rm -f "$BIN" "$APPS/sky-crash.desktop" "$ICONS/sky-crash.svg" "$AUTOSTART/sky-crash.desktop"
  for f in "$HYPR/hyprland.lua" "$HYPR/hyprland.conf"; do
    if [ -f "$f" ] && grep -q '>>> sky-crash' "$f"; then
      sed -i --follow-symlinks '/>>> sky-crash/,/<<< sky-crash/d' "$f"
    fi
  done
  say "Removed. Your config is still at $CONFIG"
  exit 0
fi

mkdir -p "$BIN_DIR" "$(dirname "$CONFIG")" "$APPS" "$ICONS"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# --- the program ---
here=""
if [ -f ./Cargo.toml ] && grep -q '^name = "sky-crash"' ./Cargo.toml; then here="$PWD"; fi

prebuilt() {
  [ "$(uname -m)" = x86_64 ] || return 1
  curl -fsSL --max-time 120 -o "$WORK/sky-crash-x86_64-linux" "$RELEASE/sky-crash-x86_64-linux" || return 1
  curl -fsSL --max-time 20 -o "$WORK/SHA256SUMS.txt" "$RELEASE/SHA256SUMS.txt" || return 1
  (cd "$WORK" && grep ' sky-crash-x86_64-linux$' SHA256SUMS.txt | sha256sum -c --status) || return 1
  mv "$WORK/sky-crash-x86_64-linux" "$WORK/sky-crash"
}

build() {
  if ! command -v cargo >/dev/null; then
    say "The prebuilt binary is not ready for the newest version yet."
    say "Try again in a few minutes, or install Rust (https://rustup.rs) to build it now."
    exit 1
  fi
  src="$here"
  if [ -z "$src" ]; then
    git clone --depth 1 "https://github.com/$REPO.git" "$WORK/src"
    src="$WORK/src"
  fi
  (cd "$src" && cargo build --release --locked)
  cp "${CARGO_TARGET_DIR:-$src/target}/release/sky-crash" "$WORK/sky-crash"
}

main_sha="$(git ls-remote "https://github.com/$REPO.git" refs/heads/main 2>/dev/null | cut -c1-40 || true)"
built_sha="$(curl -fsSL --max-time 10 "$RELEASE/RELEASE_SHA.txt" 2>/dev/null | cut -c1-40 || true)"
if [ "${1:-}" = "--from-source" ]; then
  build
elif [ -n "$built_sha" ] && { [ -z "$main_sha" ] || [ "$built_sha" = "$main_sha" ]; } && prebuilt; then
  say "Downloaded the prebuilt binary (${built_sha:0:7})."
else
  say "Building from source..."
  build
fi
chmod 755 "$WORK/sky-crash"
"$WORK/sky-crash" --version

"$BIN" quit >/dev/null 2>&1 || true
pkill -x sky-crash 2>/dev/null || true
mv -f "$WORK/sky-crash" "$BIN"

# --- config ---
if [ -f "$CONFIG" ] && grep -q '^\[models\.' "$CONFIG"; then
  mv "$CONFIG" "$CONFIG.0x-backup"
  say "Your old config does not fit version 1. It is saved as $CONFIG.0x-backup"
fi
if [ ! -f "$CONFIG" ]; then
  if [ -n "$here" ]; then cp "$here/config.example.toml" "$CONFIG"; else curl -fsSL "$RAW/config.example.toml" -o "$CONFIG"; fi
fi

# Super+Space is the app launcher in HyDE and many other Hyprland setups. Super+D is free there.
# Keys you chose yourself are left alone.
case "${XDG_CURRENT_DESKTOP:-}" in
  *Hyprland*)
    sed -i --follow-symlinks -E \
      -e 's/^(listen = )"SUPER\+SPACE"    /\1"SUPER+D"        /' \
      -e 's/^(hud = )"SUPER\+SHIFT\+SPACE"    /\1"SUPER+SHIFT+D"        /' "$CONFIG"
    ;;
esac

# --- app entry ---
if [ -n "$here" ]; then cp "$here/assets/sky-crash.svg" "$ICONS/"; else curl -fsSL "$RAW/assets/sky-crash.svg" -o "$ICONS/sky-crash.svg"; fi
# KWin grants input and screenshots by matching the running binary to this Exec line.
rm -f "$APPS/sky-crash-console.desktop"
cat > "$APPS/sky-crash.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Sky Crash
Comment=Say what you want done on your desktop
Exec=$BIN
Icon=sky-crash
Terminal=false
Categories=Utility;
X-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2
X-KDE-Wayland-Interfaces=org_kde_kwin_fake_input,org_kde_plasma_window_management
EOF
command -v update-desktop-database >/dev/null && update-desktop-database "$APPS" 2>/dev/null || true
for k in kbuildsycoca6 kbuildsycoca5; do
  if command -v $k >/dev/null; then $k >/dev/null 2>&1 || true; break; fi
done

for t in bwrap:bubblewrap python3:python wl-paste:wl-clipboard; do
  command -v "${t%%:*}" >/dev/null || say "To make presentations, 3D models and documents, also install: ${t##*:}"
done

# --- start at login ---
case "${XDG_CURRENT_DESKTOP:-}" in
  *KDE*)
    mkdir -p "$AUTOSTART"
    cp "$APPS/sky-crash.desktop" "$AUTOSTART/sky-crash.desktop"
    ;;
  *Hyprland*)
    # 0.55 and 0.56 can run either config language, so ask the session, not the disk.
    if [ "$(hyprctl eval 'return 1' 2>/dev/null)" != "unknown request" ] && [ -f "$HYPR/hyprland.lua" ]; then
      f="$HYPR/hyprland.lua"
      block="-- >>> sky-crash
hl.on(\"hyprland.start\", function() hl.exec_cmd(\"$BIN\") end)
-- <<< sky-crash"
    else
      f="$HYPR/hyprland.conf"
      block="# >>> sky-crash
exec-once = $BIN
# <<< sky-crash"
    fi
    if [ -f "$f" ] && ! grep -q '>>> sky-crash' "$f"; then
      cp "$f" "$f.before-sky-crash"
      printf '\n%s\n' "$block" >> "$f"
      say "Added a start line to $f (backup: $f.before-sky-crash)"
    fi
    ;;
esac

# --- go ---
if [ -n "${WAYLAND_DISPLAY:-}" ]; then
  "$BIN" || true
  say ""
  "$BIN" doctor || true
fi
case ":$PATH:" in *":$BIN_DIR:"*) ;; *) say "Add $BIN_DIR to your PATH to use the sky-crash command." ;; esac
say ""
key="$(sed -nE 's/^listen = "([^"]+)".*/\1/p' "$CONFIG" | head -1)"
say "Ready. Press ${key:-SUPER+SPACE} and talk."
