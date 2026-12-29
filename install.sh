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

# 1. Install Sky Crash: use prebuilt binary if it matches latest `main`, otherwise build latest `main` from source immediately!
FORCE_SOURCE=0
for arg in "$@"; do
  [ "$arg" = "--from-source" ] && FORCE_SOURCE=1
done

LATEST_MAIN_SHA="$(git ls-remote "https://github.com/$REPO_SLUG.git" refs/heads/main 2>/dev/null | head -c 7 || true)"
RELEASE_SHA="$(curl -fsSL --max-time 8 "$RELEASE_BASE/RELEASE_SHA.txt" 2>/dev/null | head -c 7 || true)"

echo "[1/5] Checking Sky Crash release (main=${LATEST_MAIN_SHA:-unknown}, prebuilt=${RELEASE_SHA:-none})..."
INSTALLED_PREBUILT=0

if [ "$FORCE_SOURCE" -eq 0 ] && [ -n "$RELEASE_SHA" ] && { [ -z "$LATEST_MAIN_SHA" ] || [ "$RELEASE_SHA" = "$LATEST_MAIN_SHA" ]; }; then
  echo "      Prebuilt release is up-to-date ($RELEASE_SHA)! Downloading..."
  if curl -fsSL --max-time 120 -o "$BIN_DIR/sky-crash.new" "$RELEASE_BASE/sky-crash-x86_64-linux"; then
    chmod 755 "$BIN_DIR/sky-crash.new"
    if "$BIN_DIR/sky-crash.new" --help >/dev/null 2>&1; then
      mv -f "$BIN_DIR/sky-crash.new" "$BIN_DIR/sky-crash"
      printf "%s\n" "$RELEASE_SHA" > "$INSTALL_DIR/installed_sha.txt"
      INSTALLED_PREBUILT=1
      echo "      Installed prebuilt Linux binary ($RELEASE_SHA) -> $BIN_DIR/sky-crash"
    fi
  fi

  if [ "$INSTALLED_PREBUILT" -eq 0 ] && curl -fsSL --max-time 120 -o "$BIN_DIR/sky-crash.new" "$RELEASE_BASE/SkyCrash-x86_64.AppImage"; then
    chmod 755 "$BIN_DIR/sky-crash.new"
    if "$BIN_DIR/sky-crash.new" --help >/dev/null 2>&1; then
      mv -f "$BIN_DIR/sky-crash.new" "$BIN_DIR/sky-crash"
      printf "%s\n" "$RELEASE_SHA" > "$INSTALL_DIR/installed_sha.txt"
      INSTALLED_PREBUILT=1
      echo "      Installed prebuilt AppImage ($RELEASE_SHA) -> $BIN_DIR/sky-crash"
    fi
  fi
fi

if [ "$INSTALLED_PREBUILT" -eq 0 ]; then
  rm -f "$BIN_DIR/sky-crash.new"
  if [ "$FORCE_SOURCE" -eq 1 ]; then
    echo "      --from-source requested -> building latest main from source..."
  elif [ -n "$LATEST_MAIN_SHA" ] && [ -n "$RELEASE_SHA" ] && [ "$RELEASE_SHA" != "$LATEST_MAIN_SHA" ]; then
    echo "      GitHub Actions is still building $LATEST_MAIN_SHA (prebuilt is $RELEASE_SHA) -> building latest from source right now!"
  else
    echo "      Prebuilt release not ready yet -> building latest from source right now!"
  fi

  for tool in git cargo; do
    if ! command -v "$tool" >/dev/null 2>&1; then
      echo "[ERROR] '$tool' is required to build from source."
      exit 1
    fi
  done

  # Reuse current directory if already inside a sky-crash git checkout (keeps Cargo build cache fast!)
  BUILD_DIR="$INSTALL_DIR"
  if [ -f "./Cargo.toml" ] && grep -q 'name = "sky-crash"' "./Cargo.toml" 2>/dev/null && [ -d "./.git" ]; then
    BUILD_DIR="$PWD"
    echo "      Reusing local checkout at $BUILD_DIR (fast incremental build)"
    git -C "$BUILD_DIR" fetch origin main && git -C "$BUILD_DIR" pull --ff-only origin main || true
  elif [ -d "$INSTALL_DIR/.git" ]; then
    git -C "$INSTALL_DIR" fetch origin main && git -C "$INSTALL_DIR" pull --ff-only origin main
  else
    git clone "https://github.com/$REPO_SLUG.git" "$INSTALL_DIR"
  fi

  (cd "$BUILD_DIR" && cargo build --release)
  cp "$BUILD_DIR/target/release/sky-crash" "$BIN_DIR/sky-crash.new"
  chmod 755 "$BIN_DIR/sky-crash.new"
  mv -f "$BIN_DIR/sky-crash.new" "$BIN_DIR/sky-crash"
  git -C "$BUILD_DIR" rev-parse --short HEAD > "$INSTALL_DIR/installed_sha.txt" || true
  echo "      Built and installed ($(cat "$INSTALL_DIR/installed_sha.txt")) -> $BIN_DIR/sky-crash"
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
  # Gently upgrade untouched legacy placeholder values (never touches custom endpoints)
  sed -i 's|base_url = "http://127.0.0.1:8002/v1"|base_url = "http://192.168.4.148:8080/v1"|g' "$CONFIG_DIR/config.toml" 2>/dev/null || true
  sed -i 's|model = "sky-s2"|model = "qwen4-35b-a3b-strata"|g' "$CONFIG_DIR/config.toml" 2>/dev/null || true
  sed -i 's|vad_rms_threshold = 450|vad_rms_threshold = 220|g' "$CONFIG_DIR/config.toml" 2>/dev/null || true
  sed -i 's|fast_reasoning_effort = "low"|fast_reasoning_effort = "none"|g' "$CONFIG_DIR/config.toml" 2>/dev/null || true
  sed -i 's|smart_reasoning_effort = "high"|smart_reasoning_effort = "none"|g' "$CONFIG_DIR/config.toml" 2>/dev/null || true
  sed -i 's|smart_reasoning_effort = "low"|smart_reasoning_effort = "none"|g' "$CONFIG_DIR/config.toml" 2>/dev/null || true
  sed -i 's|hard_recovery_effort = "xhigh"|hard_recovery_effort = "low"|g' "$CONFIG_DIR/config.toml" 2>/dev/null || true
  sed -i 's|hard_recovery_effort = "medium"|hard_recovery_effort = "low"|g' "$CONFIG_DIR/config.toml" 2>/dev/null || true
  sed -i 's|smart_max_tokens = 3072|smart_max_tokens = 512|g' "$CONFIG_DIR/config.toml" 2>/dev/null || true
  sed -i 's|hard_recovery_max_tokens = 4096|hard_recovery_max_tokens = 1024|g' "$CONFIG_DIR/config.toml" 2>/dev/null || true
  sed -i 's|max_dim_s2 = 1024|max_dim_s2 = 768|g' "$CONFIG_DIR/config.toml" 2>/dev/null || true
  sed -i 's|jpeg_quality = 80|jpeg_quality = 65|g' "$CONFIG_DIR/config.toml" 2>/dev/null || true
  sed -i 's|timeout_s = 90.0|timeout_s = 25.0|g' "$CONFIG_DIR/config.toml" 2>/dev/null || true
  sed -i 's|http://192.168.4.137:8040|http://192.168.4.157:8767|g' "$CONFIG_DIR/config.toml" 2>/dev/null || true
  sed -i 's|model = "dexter-1-0.8b"|model = "dexter-1"|g' "$CONFIG_DIR/config.toml" 2>/dev/null || true
  sed -i 's|model = "lfm-1.7b"|model = "lfm3-omni-2b"|g' "$CONFIG_DIR/config.toml" 2>/dev/null || true
  sed -i 's|\["127.0.0.1", "localhost", "192.168.4.137", "192.168.4.148"\]|["127.0.0.1", "localhost", "192.168.4.137", "192.168.4.148", "192.168.4.157", "172.17.0.3"]|g' "$CONFIG_DIR/config.toml" 2>/dev/null || true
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

# 5. Hyprland / HyDE config (HUD now uses native Wayland zwlr_layer_shell_v1 OVERLAY — zero window rules needed!)
echo "[5/5] Writing clean Hyprland input config -> $HYPR_CONF_DIR/sky-crash.conf..."
cat > "$HYPR_CONF_DIR/sky-crash.conf" <<'EOF'
# Sky Crash Hyprland / HyDE Configuration
# Note: The Sky Crash Floating HUD now uses native Wayland zwlr_layer_shell_v1 (LAYER_OVERLAY),
# so it hovers borderless & transparent above all workspaces with ZERO window rules needed!

device {
    name = ydotoold-virtual-device
    accel_profile = flat
    sensitivity = 0.0
}

# Optional global hotkeys:
# bind = SUPER, SPACE, exec, ~/.local/bin/sky-crash hud
# bind = SUPER, ESCAPE, exec, ~/.local/bin/sky-crash stop
EOF

# Auto-wire into HyDE (~/.config/hypr/userprefs.conf) or standard ~/.config/hypr/hyprland.conf
SOURCE_LINE="source = ~/.config/hypr/sky-crash.conf"
if [ -f "$HYPR_CONF_DIR/userprefs.conf" ]; then
  if ! grep -Fq "sky-crash.conf" "$HYPR_CONF_DIR/userprefs.conf"; then
    printf "\n# Sky Crash input config\n%s\n" "$SOURCE_LINE" >> "$HYPR_CONF_DIR/userprefs.conf"
    echo "      Added '$SOURCE_LINE' -> $HYPR_CONF_DIR/userprefs.conf (HyDE)"
  fi
elif [ -f "$HYPR_CONF_DIR/hyprland.conf" ]; then
  if ! grep -Fq "sky-crash.conf" "$HYPR_CONF_DIR/hyprland.conf"; then
    printf "\n# Sky Crash input config\n%s\n" "$SOURCE_LINE" >> "$HYPR_CONF_DIR/hyprland.conf"
    echo "      Added '$SOURCE_LINE' -> $HYPR_CONF_DIR/hyprland.conf"
  fi
fi

# Auto-install and enable ydotool/ydotoold for mouse clicks, scroll, and drag
if ! command -v ydotoold >/dev/null 2>&1; then
  echo "      Installing ydotool (ydotoold)..."
  if command -v pacman >/dev/null 2>&1; then
    sudo pacman -S --needed --noconfirm ydotool || echo "      (Warning: could not auto-install ydotool via pacman)"
  elif command -v apt-get >/dev/null 2>&1; then
    sudo apt-get install -y ydotool ydotoold || echo "      (Warning: could not auto-install ydotool via apt-get)"
  elif command -v dnf >/dev/null 2>&1; then
    sudo dnf install -y ydotool || echo "      (Warning: could not auto-install ydotool via dnf)"
  fi
fi
if command -v ydotoold >/dev/null 2>&1; then
  if ! id -nG "$USER" 2>/dev/null | grep -qw input; then
    sudo usermod -aG input "$USER" || true
    echo "      Added $USER to 'input' group (re-login or reboot once to apply)"
  fi

  # Ensure uinput loads on boot and is writable by the 'input' group (no sudo needed for ydotoold!)
  if [ ! -f /etc/modules-load.d/uinput.conf ]; then
    echo "uinput" | sudo tee /etc/modules-load.d/uinput.conf >/dev/null || true
  fi
  sudo modprobe uinput >/dev/null 2>&1 || true
  if [ ! -f /etc/udev/rules.d/80-uinput.rules ]; then
    echo 'KERNEL=="uinput", GROUP="input", MODE="0660", OPTIONS+="static_node=uinput"' | sudo tee /etc/udev/rules.d/80-uinput.rules >/dev/null || true
    sudo udevadm control --reload-rules >/dev/null 2>&1 || true
    sudo udevadm trigger --name-match=uinput >/dev/null 2>&1 || true
  fi

  # Always ensure a working systemd --user ydotool.service exists (Arch/CachyOS often lack one!)
  if command -v systemctl >/dev/null 2>&1; then
    YDOTOOLD_BIN="$(command -v ydotoold)"
    if systemctl list-unit-files ydotool.service >/dev/null 2>&1 && systemctl list-unit-files ydotool.service | grep -q '^ydotool\.service'; then
      sudo systemctl enable --now ydotool.service >/dev/null 2>&1 || true
    else
      USER_UNIT_DIR="$HOME/.config/systemd/user"
      mkdir -p "$USER_UNIT_DIR"
      if ! systemctl --user list-unit-files ydotool.service >/dev/null 2>&1 || ! systemctl --user list-unit-files ydotool.service | grep -q '^ydotool\.service'; then
        cat > "$USER_UNIT_DIR/ydotool.service" <<UNITEOF
[Unit]
Description=ydotool daemon for Sky Crash
After=graphical-session.target

[Service]
ExecStart=${YDOTOOLD_BIN} --socket-path=%t/.ydotool_socket --socket-perm=0600
Restart=on-failure
RestartSec=2

[Install]
WantedBy=default.target
UNITEOF
        echo "      Created $USER_UNIT_DIR/ydotool.service"
      fi
      systemctl --user daemon-reload >/dev/null 2>&1 || true
      systemctl --user enable --now ydotool.service >/dev/null 2>&1 || true
    fi
  fi
fi

# Reload Hyprland config cleanly (removes any old windowrule warnings) and stop stale server
command -v hyprctl >/dev/null 2>&1 && hyprctl reload >/dev/null 2>&1 || true
pkill -x sky-crash >/dev/null 2>&1 || true

echo ""
echo "=== Install Complete ==="
echo "Native Wayland Layer-Shell Floating HUD ready (no browser window, no Hyprland window rules needed!)."
echo "Open your app launcher and search 'Sky Crash' (no terminal needed!)."
echo "Future updates: click 'Update App' inside Sky Crash Console!"
