#!/usr/bin/env bash
set -euo pipefail

REPO_URL="${SKY_CRASH_REPO_URL:-https://github.com/23wert234-cell/sky-crash.git}"
INSTALL_DIR="${SKY_CRASH_REPO:-$HOME/.local/share/sky-crash}"
BIN_DIR="$HOME/.local/bin"
CONFIG_DIR="$HOME/.config/sky-crash"
APP_DIR="$HOME/.local/share/applications"
HYPR_CONF_DIR="$HOME/.config/hypr"

echo "=== Sky Crash Installer ==="

# 1. Check required build tools
for tool in git cargo; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "[ERROR] '$tool' is required. Please install $tool first."
    exit 1
  fi
done

# 2. Clone or update repository
if [ -d "$INSTALL_DIR/.git" ]; then
  echo "[1/5] Updating existing repo at $INSTALL_DIR..."
  git -C "$INSTALL_DIR" fetch origin main
  git -C "$INSTALL_DIR" pull --ff-only origin main
else
  echo "[1/5] Cloning Sky Crash into $INSTALL_DIR..."
  mkdir -p "$(dirname "$INSTALL_DIR")"
  git clone "$REPO_URL" "$INSTALL_DIR"
fi

# 3. Build release binary and install atomically to ~/.local/bin/sky-crash
echo "[2/5] Building release binary (cargo build --release)..."
(cd "$INSTALL_DIR" && cargo build --release)

mkdir -p "$BIN_DIR"
cp "$INSTALL_DIR/target/release/sky-crash" "$BIN_DIR/sky-crash.new"
chmod 755 "$BIN_DIR/sky-crash.new"
mv -f "$BIN_DIR/sky-crash.new" "$BIN_DIR/sky-crash"
echo "      Installed binary -> $BIN_DIR/sky-crash"

# 4. Initialize config.toml (preserves existing config if already customized)
echo "[3/5] Setting up config at $CONFIG_DIR/config.toml..."
mkdir -p "$CONFIG_DIR"
if [ ! -f "$CONFIG_DIR/config.toml" ]; then
  cp "$INSTALL_DIR/config.example.toml" "$CONFIG_DIR/config.toml"
  echo "      Created default config -> $CONFIG_DIR/config.toml"
else
  echo "      Keeping existing config -> $CONFIG_DIR/config.toml"
fi

# 5. Desktop launcher entries + icon (for Rofi / Fuzzel / Wofi / Walker / KDE / GNOME)
echo "[4/5] Installing desktop apps & carbon icon..."
ICON_DIR="$HOME/.local/share/icons/hicolor/scalable/apps"
mkdir -p "$APP_DIR" "$ICON_DIR"
cp "$INSTALL_DIR/assets/sky-crash.svg" "$ICON_DIR/sky-crash.svg"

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

# 6. Hyprland floating top-center hover rules
echo "[5/5] Writing Hyprland overlay rules -> $HYPR_CONF_DIR/sky-crash.conf..."
mkdir -p "$HYPR_CONF_DIR"
cat > "$HYPR_CONF_DIR/sky-crash.conf" <<'EOF'
# Sky Crash Floating Top-Center HUD Overlay Rules (Hyprland)
# Add `source = ~/.config/hypr/sky-crash.conf` to ~/.config/hypr/hyprland.conf

windowrulev2 = float, class:^(sky-crash-hud)$
windowrulev2 = pin, class:^(sky-crash-hud)$
windowrulev2 = noborder, class:^(sky-crash-hud)$
windowrulev2 = size 580 76, class:^(sky-crash-hud)$
windowrulev2 = move 50%-290 14, class:^(sky-crash-hud)$

# Flat pointer acceleration for ydotoold virtual mouse (prevents click drift)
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
echo "Make sure $BIN_DIR is in your PATH, then run:"
echo "  sky-crash doctor"
echo "  sky-crash hud"
echo ""
echo "Hyprland tip: add this one line to ~/.config/hypr/hyprland.conf:"
echo "  source = ~/.config/hypr/sky-crash.conf"
echo ""
echo "Future updates: just click 'Update' inside the HUD/Console or run 'sky-crash update'!"
