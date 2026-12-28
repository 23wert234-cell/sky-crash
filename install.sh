#!/usr/bin/env bash
set -euo pipefail

REPO_SLUG="23wert234-cell/sky-crash"
RELEASE_BASE="https://github.com/$REPO_SLUG/releases/download/latest"
RAW_BASE="https://raw.githubusercontent.com/$REPO_SLUG/main"
INSTALL_DIR="${SKY_CRASH_REPO:-$HOME/.local/share/sky-crash}"
BIN_DIR="$HOME/.local/bin"
CONFIG_DIR="$HOME/.config/sky-crash"
APP_DIR="$HOME/.local/share/applications"
ICON_DIR="$HOME/.local/share/icons/hicolor/scalable/apps"
HYPR_CONF_DIR="$HOME/.config/hypr"

echo "=== Sky Crash Installer ==="
mkdir -p "$INSTALL_DIR" "$BIN_DIR" "$CONFIG_DIR" "$APP_DIR" "$ICON_DIR" "$HYPR_CONF_DIR"

# 1. Try downloading the prebuilt AppImage from GitHub Releases (fast, zero Rust compiling!)
echo "[1/5] Downloading prebuilt SkyCrash-x86_64.AppImage from GitHub Releases..."
if curl -fsSL --max-time 120 -o "$BIN_DIR/sky-crash.new" "$RELEASE_BASE/SkyCrash-x86_64.AppImage"; then
  chmod 755 "$BIN_DIR/sky-crash.new"
  mv -f "$BIN_DIR/sky-crash.new" "$BIN_DIR/sky-crash"
  curl -fsSL --max-time 10 "$RELEASE_BASE/RELEASE_SHA.txt" | head -c 7 > "$INSTALL_DIR/installed_sha.txt" || true
  echo "      Installed prebuilt AppImage -> $BIN_DIR/sky-crash (no compiling needed!)"
else
  rm -f "$BIN_DIR/sky-crash.new"
  echo "      Prebuilt AppImage not ready yet; falling back to source build..."
  for tool in git cargo; do
    if ! command -v "$tool" >/dev/null 2>&1; then
      echo "[ERROR] '$tool' is required for source fallback."
      exit 1
    fi
  done
  if [ -d "$INSTALL_DIR/.git" ]; then
    git -C "$INSTALL_DIR" fetch origin main && git -C "$INSTALL_DIR" pull --ff-only origin main
  else
    git clone "https://github.com/$REPO_SLUG.git" "$INSTALL_DIR"
  fi
  (cd "$INSTALL_DIR" && cargo build --release)
  cp "$INSTALL_DIR/target/release/sky-crash" "$BIN_DIR/sky-crash.new"
  chmod 755 "$BIN_DIR/sky-crash.new"
  mv -f "$BIN_DIR/sky-crash.new" "$BIN_DIR/sky-crash"
  git -C "$INSTALL_DIR" rev-parse --short HEAD > "$INSTALL_DIR/installed_sha.txt" || true
  echo "      Built and installed -> $BIN_DIR/sky-crash"
fi

# 2. Initialize config.toml (never overwrites existing user config)
echo "[2/5] Setting up config at $CONFIG_DIR/config.toml..."
if [ ! -f "$CONFIG_DIR/config.toml" ]; then
  if [ -f "$INSTALL_DIR/config.example.toml" ]; then
    cp "$INSTALL_DIR/config.example.toml" "$CONFIG_DIR/config.toml"
  else
    curl -fsSL "$RAW_BASE/config.example.toml" -o "$CONFIG_DIR/config.toml"
  fi
  echo "      Created default config -> $CONFIG_DIR/config.toml"
else
  echo "      Keeping existing config -> $CONFIG_DIR/config.toml"
fi

# 3. Install carbon-fiber SVG app icon
echo "[3/5] Installing Sky Crash icon..."
if [ -f "$INSTALL_DIR/assets/sky-crash.svg" ]; then
  cp "$INSTALL_DIR/assets/sky-crash.svg" "$ICON_DIR/sky-crash.svg"
else
  curl -fsSL "$RAW_BASE/assets/sky-crash.svg" -o "$ICON_DIR/sky-crash.svg"
fi

# 4. Install desktop launcher apps (Rofi / Fuzzel / Wofi / Walker / KDE / GNOME)
echo "[4/5] Installing launcher apps (Sky Crash + Sky Crash Console)..."
cat > "$APP_DIR/sky-crash.desktop" <<EOF
[Desktop Entry]
Name=Sky Crash
GenericName=Desktop Automation HUD
Comment=Floating top-center Wayland automation HUD (d1-omni + Qwen4)
Exec=$BIN_DIR/sky-crash hud
Icon=sky-crash
Terminal=false
Type=Application
Categories=Utility;System;
Keywords=ai;automation;voice;hud;wayland;
StartupWMClass=sky-crash-hud
EOF

cat > "$APP_DIR/sky-crash-console.desktop" <<EOF
[Desktop Entry]
Name=Sky Crash Console
GenericName=Desktop Automation Settings & Console
Comment=Full Sky Crash Carbon Console, Endpoints Editor & Voice Studio
Exec=$BIN_DIR/sky-crash ui
Icon=sky-crash
Terminal=false
Type=Application
Categories=Utility;System;Settings;
Keywords=ai;automation;settings;endpoints;voice;
StartupWMClass=sky-crash-ui
EOF

chmod 644 "$APP_DIR/sky-crash.desktop" "$APP_DIR/sky-crash-console.desktop"
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$APP_DIR" >/dev/null 2>&1 || true
command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -q -t -f "$HOME/.local/share/icons/hicolor" >/dev/null 2>&1 || true

# 5. Hyprland floating top-center hover rules
echo "[5/5] Writing Hyprland overlay rules -> $HYPR_CONF_DIR/sky-crash.conf..."
cat > "$HYPR_CONF_DIR/sky-crash.conf" <<'EOF'
# Sky Crash Floating Top-Center HUD Overlay Rules (Hyprland)
# Add `source = ~/.config/hypr/sky-crash.conf` to ~/.config/hypr/hyprland.conf

windowrulev2 = float, class:^(sky-crash-hud)$
windowrulev2 = pin, class:^(sky-crash-hud)$
windowrulev2 = noborder, class:^(sky-crash-hud)$
windowrulev2 = size 580 76, class:^(sky-crash-hud)$
windowrulev2 = move 50%-290 14, class:^(sky-crash-hud)$

device {
    name = ydotoold-virtual-device
    accel_profile = flat
    sensitivity = 0.0
}

# Optional global hotkeys:
# bind = SUPER, SPACE, exec, ~/.local/bin/sky-crash hud
# bind = SUPER, ESCAPE, exec, ~/.local/bin/sky-crash stop
EOF

echo ""
echo "=== Install Complete ==="
echo "Open your app launcher and search 'Sky Crash' (no terminal needed!)."
echo "Hyprland tip: add this one line to ~/.config/hypr/hyprland.conf:"
echo "  source = ~/.config/hypr/sky-crash.conf"
echo ""
echo "Future updates: click 'Update App' inside Sky Crash — downloads the prebuilt AppImage in seconds!"
