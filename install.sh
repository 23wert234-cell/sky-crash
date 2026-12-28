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

# 5. Hyprland floating top-center hover rules (auto-detects Hyprland v0.53+ vs legacy windowrulev2)
echo "[5/5] Writing Hyprland overlay rules -> $HYPR_CONF_DIR/sky-crash.conf..."
HYPR_NEW_SYNTAX=1
if command -v hyprctl >/dev/null 2>&1; then
  HVER="$(hyprctl version 2>/dev/null | grep -oE 'v0\.[0-9]+' | head -n1 || true)"
  HMINOR="${HVER#v0.}"
  if [ -n "$HMINOR" ] && [ "$HMINOR" -lt 53 ] 2>/dev/null; then
    HYPR_NEW_SYNTAX=0
  fi
fi

if [ "$HYPR_NEW_SYNTAX" -eq 1 ]; then
  cat > "$HYPR_CONF_DIR/sky-crash.conf" <<'EOF'
# Sky Crash Floating Top-Center HUD Overlay Rules (Hyprland v0.53+ / HyDE)

windowrule {
    name = sky-crash-hud-class
    match:class = ^(sky-crash-hud|.*127\.0\.0\.1__hud.*)$
    float = true
    pin = true
    border_size = 0
    no_shadow = true
    no_blur = true
    rounding = 14
    no_anim = true
    size = 580 64
    move = (monitor_w*0.5-290) 12
}

windowrule {
    name = sky-crash-hud-title
    match:title = ^(.*Sky Crash HUD.*)$
    float = true
    pin = true
    border_size = 0
    no_shadow = true
    no_blur = true
    rounding = 14
    no_anim = true
    size = 580 64
    move = (monitor_w*0.5-290) 12
}

device {
    name = ydotoold-virtual-device
    accel_profile = flat
    sensitivity = 0.0
}

# Optional global hotkeys:
# bind = SUPER, SPACE, exec, ~/.local/bin/sky-crash hud
# bind = SUPER, ESCAPE, exec, ~/.local/bin/sky-crash stop
EOF
else
  cat > "$HYPR_CONF_DIR/sky-crash.conf" <<'EOF'
# Sky Crash Floating Top-Center HUD Overlay Rules (Hyprland <0.53)

windowrulev2 = float, class:^(sky-crash-hud|.*127\.0\.0\.1__hud.*)$
windowrulev2 = pin, class:^(sky-crash-hud|.*127\.0\.0\.1__hud.*)$
windowrulev2 = noborder, class:^(sky-crash-hud|.*127\.0\.0\.1__hud.*)$
windowrulev2 = noshadow, class:^(sky-crash-hud|.*127\.0\.0\.1__hud.*)$
windowrulev2 = rounding 14, class:^(sky-crash-hud|.*127\.0\.0\.1__hud.*)$
windowrulev2 = size 580 64, class:^(sky-crash-hud|.*127\.0\.0\.1__hud.*)$
windowrulev2 = move 50%-290 12, class:^(sky-crash-hud|.*127\.0\.0\.1__hud.*)$

windowrulev2 = float, title:^(.*Sky Crash HUD.*)$
windowrulev2 = pin, title:^(.*Sky Crash HUD.*)$
windowrulev2 = noborder, title:^(.*Sky Crash HUD.*)$
windowrulev2 = noshadow, title:^(.*Sky Crash HUD.*)$

device {
    name = ydotoold-virtual-device
    accel_profile = flat
    sensitivity = 0.0
}
EOF
fi

# Auto-wire into HyDE (~/.config/hypr/userprefs.conf) or standard ~/.config/hypr/hyprland.conf
SOURCE_LINE="source = ~/.config/hypr/sky-crash.conf"
if [ -f "$HYPR_CONF_DIR/userprefs.conf" ]; then
  if ! grep -Fq "sky-crash.conf" "$HYPR_CONF_DIR/userprefs.conf"; then
    printf "\n# Sky Crash floating HUD overlay\n%s\n" "$SOURCE_LINE" >> "$HYPR_CONF_DIR/userprefs.conf"
    echo "      Added '$SOURCE_LINE' -> $HYPR_CONF_DIR/userprefs.conf (HyDE)"
  fi
elif [ -f "$HYPR_CONF_DIR/hyprland.conf" ]; then
  if ! grep -Fq "sky-crash.conf" "$HYPR_CONF_DIR/hyprland.conf"; then
    printf "\n# Sky Crash floating HUD overlay\n%s\n" "$SOURCE_LINE" >> "$HYPR_CONF_DIR/hyprland.conf"
    echo "      Added '$SOURCE_LINE' -> $HYPR_CONF_DIR/hyprland.conf"
  fi
fi

# Reload Hyprland rules immediately and stop any stale old sky-crash background server
command -v hyprctl >/dev/null 2>&1 && hyprctl reload >/dev/null 2>&1 || true
pkill -x sky-crash >/dev/null 2>&1 || true

echo ""
echo "=== Install Complete ==="
echo "HyDE / Hyprland overlay rules loaded and active."
echo "Open your app launcher and search 'Sky Crash' (no terminal needed!)."
echo "Future updates: click 'Update App' inside Sky Crash — downloads the prebuilt release in seconds!"
