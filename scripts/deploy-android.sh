#!/usr/bin/env bash
#
# 一键构建并部署 Android 控制器 APK 到已连接的平板（默认只编真机 arm64-v8a）。
#
# 用法：
#   bash scripts/deploy-android.sh              # 构建 arm64-v8a debug APK 并 adb install -r
#   bash scripts/deploy-android.sh --launch     # 安装后启动 MainActivity
#   bash scripts/deploy-android.sh --all-abi    # 同时编 x86_64（模拟器需要时）
#   bash scripts/deploy-android.sh --release    # release 构建（assembleRelease）
#   bash scripts/deploy-android.sh --no-build   # 跳过构建，直接安装已有 APK
#
# 环境变量：
#   SERIAL        指定目标设备序列号（多设备时必填，见 adb devices）
#   ANDROID_ABIS  覆盖默认 ABI 列表（默认 "arm64-v8a"）
#
# 做了两件事让构建「开箱即用」：
#   1. 若 PATH 里缺 make / perl / nasm，从 MSYS2（默认 C:/msys64）复制这三件套
#      及其 DLL 和 perl 模块到 target/msysroot/usr，只把该目录前置到 PATH。
#      注意不能直接把 /c/msys64/usr/bin 整体塞进 PATH——其中 coreutils 的
#      link.exe 等会干扰 NDK clang/cargo-ndk 链接阶段（报 unable to make
#      temporary file）。
#   2. 复用 scripts/build-android-apk.sh 与 scripts/android-adb-test.sh 的
#      构建/安装逻辑，不重复实现。
#
# 首次冷构建较慢（libvpx 需为每个 ABI 从源码编译一次，约 2-4 分钟/ABI）；
# 之后增量构建一般 30-60 秒。

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MSYS2_USR="${MSYS2_USR:-/c/msys64/usr}"

LAUNCH=0
RELEASE=0
NO_BUILD=0
ALL_ABI=0

while [ $# -gt 0 ]; do
  case "$1" in
    --launch)  LAUNCH=1 ;;
    --release) RELEASE=1 ;;
    --no-build) NO_BUILD=1 ;;
    --all-abi) ALL_ABI=1 ;;
    -h|--help)
      sed -n '2,29p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "错误：未知参数 $1（用 --help 查看用法）" >&2
      exit 1
      ;;
  esac
  shift
done

log() { echo "==> $*"; }
die() { echo "错误：$*" >&2; exit 1; }

# ── 0. 尽早确认有可用设备，避免白等构建 ─────────────────────────────────
find_adb() {
  if [ -n "${ADB:-}" ] && [ -x "$ADB" ]; then
    printf '%s\n' "$ADB"
  elif command -v adb >/dev/null 2>&1; then
    command -v adb
  elif [ -x "/c/Android/Sdk/platform-tools/adb.exe" ]; then
    printf '%s\n' "/c/Android/Sdk/platform-tools/adb.exe"
  else
    return 1
  fi
}

if ADB_BIN="$(find_adb)"; then
  device_count="$(MSYS_NO_PATHCONV=1 "$ADB_BIN" devices 2>/dev/null | awk 'NR>1 && $2=="device"' | wc -l | tr -d ' ')"
  if [ "$device_count" = "0" ]; then
    die "没有已连接的 ADB 设备。请先确认平板已开启无线/USB 调试，必要时 adb connect <IP:PORT>"
  fi
else
  die "未找到 adb（请设置 ADB 或确认 C:/Android/Sdk/platform-tools 存在）"
fi

# ── 1. 准备 make / perl / nasm（隔离的 msys 工具根）──────────────────────
SHIM_USR="$ROOT_DIR/target/msysroot/usr"
SHIM_BIN="$SHIM_USR/bin"

shim_ready() {
  for tool in perl make nasm; do
    [ -x "$SHIM_BIN/$tool.exe" ] || return 1
  done
  [ -d "$SHIM_USR/lib/perl5/core_perl" ] || return 1
  [ -d "$SHIM_USR/share/perl5/core_perl" ] || return 1
  "$SHIM_BIN/perl.exe" -e 'use strict; use Config;' >/dev/null 2>&1 || return 1
  return 0
}

setup_shim() {
  if [ ! -d "$MSYS2_USR/bin" ]; then
    die "找不到 MSYS2（$MSYS2_USR）。可用 MSYS2_USR=... 覆盖，或安装 make/perl/nasm 到 PATH。"
  fi
  for tool in perl make nasm; do
    if [ ! -f "$MSYS2_USR/bin/$tool.exe" ]; then
      die "MSYS2 缺少 $tool。请先执行：C:/msys64/usr/bin/pacman.exe -Sy --noconfirm make perl nasm"
    fi
  done

  log "首次准备 Android 构建工具（make/perl/nasm → target/msysroot）"
  mkdir -p "$SHIM_BIN" "$SHIM_USR/lib" "$SHIM_USR/share/perl5"
  cp -f "$MSYS2_USR/bin/perl.exe" "$MSYS2_USR/bin/make.exe" "$MSYS2_USR/bin/nasm.exe" "$SHIM_BIN/"

  # 这三个 MSYS 可执行需要的运行时 DLL（版本号随 MSYS2 包滚动，用通配匹配）
  local dll copied_any=0
  for pattern in \
    "msys-2.0.dll" \
    "msys-perl*.dll" \
    "msys-crypt-*.dll" \
    "msys-gcc_s-seh-*.dll" \
    "msys-intl-*.dll" \
    "msys-iconv-*.dll"; do
    for f in "$MSYS2_USR/bin"/$pattern; do
      [ -f "$f" ] || continue
      cp -f "$f" "$SHIM_BIN/"
      copied_any=1
    done
  done
  [ "$copied_any" = "1" ] || die "复制 MSYS2 DLL 失败"

  # perl 的 @INC 以 exe 所在根下的 /usr/lib/perl5、/usr/share/perl5 解析
  rm -rf "$SHIM_USR/lib/perl5" "$SHIM_USR/share/perl5"
  mkdir -p "$SHIM_USR/share/perl5"
  cp -r "$MSYS2_USR/lib/perl5" "$SHIM_USR/lib/perl5"
  cp -r "$MSYS2_USR/share/perl5/." "$SHIM_USR/share/perl5/"

  "$SHIM_BIN/perl.exe" -e 'use strict; use warnings; use Config;' >/dev/null 2>&1 \
    || die "工具根准备完成但 perl 无法加载核心模块（检查 $MSYS2_USR/lib|share/perl5）"
  log "工具就绪：$SHIM_BIN（perl / make / nasm）"
}

if ! command -v perl >/dev/null 2>&1 || ! command -v make >/dev/null 2>&1 || ! command -v nasm >/dev/null 2>&1; then
  if ! shim_ready; then
    setup_shim
  fi
  export PATH="$SHIM_BIN:$PATH"
fi

# ── 2. 构建 ──────────────────────────────────────────────────────────────
if [ "$RELEASE" = "1" ]; then
  export PROFILE=release
  export GRADLE_TASK=assembleRelease
fi
if [ "$ALL_ABI" = "1" ]; then
  export ANDROID_ABIS="arm64-v8a x86_64"
else
  export ANDROID_ABIS="${ANDROID_ABIS:-arm64-v8a}"
fi

if [ "$NO_BUILD" = "1" ]; then
  log "跳过构建（--no-build）"
else
  log "构建 Android APK（ABI：$ANDROID_ABIS，profile：${PROFILE:-debug}）"
  t0=$SECONDS
  bash "$ROOT_DIR/scripts/build-android-apk.sh"
  log "构建耗时 $((SECONDS - t0)) 秒"
fi

if [ "${GRADLE_TASK:-assembleDebug}" = "assembleRelease" ]; then
  APK="$ROOT_DIR/android/app/build/outputs/apk/release/app-release.apk"
else
  APK="$ROOT_DIR/android/app/build/outputs/apk/debug/app-debug.apk"
fi
[ -f "$APK" ] || die "找不到 APK：$APK"

# ── 3. 安装（+ 可选启动）──────────────────────────────────────────────────
bash "$ROOT_DIR/scripts/android-adb-test.sh" install "$APK"
if [ "$LAUNCH" = "1" ]; then
  bash "$ROOT_DIR/scripts/android-adb-test.sh" launch
fi

log "部署完成：$APK"
