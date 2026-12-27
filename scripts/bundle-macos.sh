#!/usr/bin/env bash
set -euo pipefail
# 组装 RustTunnel.app（ad-hoc 或稳定身份签名，不含公证）。
# 用法: VERSION=v0.8.0 GUI_BIN=target/.../rust-tunnel-client-gui scripts/bundle-macos.sh
# 本地开发可加 SKIP_DMG=1 跳过 dmg；稳定签名用 MACOS_SIGN_IDENTITY=<身份名>。
# 只出 arm64（macOS x86_64 已放弃：shiguredo_libvpx 无该 target 的预编译）。
VERSION="${VERSION:-${GITHUB_REF_NAME:-v0.0.0}}"
GUI_BIN="${GUI_BIN:-target/aarch64-apple-darwin/release/rust-tunnel-client-gui}"
APP="dist/RustTunnel.app"
ICON_SRC="crates/client-gui/icons/icon.png"

rm -rf dist/RustTunnel.app dist/*.dmg
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"

cp "$GUI_BIN" "$APP/Contents/MacOS/rust-tunnel-client-gui"
chmod +x "$APP/Contents/MacOS/rust-tunnel-client-gui"

# icon.icns：优先用已有 icns，否则用 png 充当（ad-hoc 阶段可接受）
if [ -f "crates/client-gui/icons/icon.icns" ]; then
  cp "crates/client-gui/icons/icon.icns" "$APP/Contents/Resources/icon.icns"
elif [ -f "$ICON_SRC" ]; then
  cp "$ICON_SRC" "$APP/Contents/Resources/icon.png"
fi

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>com.rust-tunnel.client</string>
  <key>CFBundleName</key><string>Rust Tunnel</string>
  <key>CFBundleDisplayName</key><string>Rust Tunnel</string>
  <key>CFBundleVersion</key><string>${VERSION#v}</string>
  <key>CFBundleShortVersionString</key><string>${VERSION#v}</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleExecutable</key><string>rust-tunnel-client-gui</string>
  <key>CFBundleIconFile</key><string>icon</string>
  <key>LSUIElement</key><true/>
  <key>LSMinimumSystemVersion</key><string>14.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST

echo "APPL????" > "$APP/Contents/PkgInfo"

if command -v codesign >/dev/null 2>&1; then
  if [ -n "${MACOS_SIGN_IDENTITY:-}" ]; then
    echo "使用签名身份：$MACOS_SIGN_IDENTITY"
    codesign --force --deep --sign "$MACOS_SIGN_IDENTITY" "$APP"
  else
    cat >&2 <<'WARN'
============================================================
⚠️  使用 ad-hoc 签名（codesign -s -）
    ad-hoc 的 cdhash 每次重建都会变化，TCC 里已授予的权限
    可能失效或需要重新授权。
    要跨重建保留授权，请提供稳定签名身份：
      security find-identity -v -p codesigning   # 选一个身份
      MACOS_SIGN_IDENTITY="<身份名>" scripts/bundle-macos.sh
    或在 Keychain Access 创建 Code Signing 自签证书后设置它。
============================================================
WARN
    codesign -s - --deep --force "$APP"
  fi
  codesign --verify --deep --strict "$APP"
  echo "--- codesign -dv ---"
  # `head` 提前关闭管道会让 codesign 收到 SIGPIPE；`set -o pipefail` 下必须兜住。
  codesign -dv --verbose=4 "$APP" 2>&1 | head -15 || true
fi

if [ -n "${SKIP_DMG:-}" ]; then
  echo "SKIP_DMG 已设置，跳过 dmg 生成"
  echo "bundle done: $APP"
  exit 0
fi

# 产出 dmg（若 create-dmg/hdiutil 可用）
DMG="dist/RustTunnel-${VERSION}-macos-aarch64.dmg"
if command -v create-dmg >/dev/null 2>&1; then
  create-dmg --volname "RustTunnel ${VERSION}" --window-size 540 380 --icon-size 96 \
    --app-drop-link 380 150 --icon RustTunnel.app 120 150 \
    "$DMG" "$APP" || true
elif command -v hdiutil >/dev/null 2>&1; then
  mkdir -p dist/dmg-staging && cp -R "$APP" dist/dmg-staging/ && ln -s /Applications dist/dmg-staging/Applications
  hdiutil create -volname "RustTunnel ${VERSION}" -srcfolder dist/dmg-staging -ov -format UDZO "$DMG" || true
  rm -rf dist/dmg-staging
fi

echo "bundle done: $APP${DMG:+ + $DMG}"
