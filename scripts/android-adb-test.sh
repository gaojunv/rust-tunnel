#!/usr/bin/env bash
#
# Android 平板控制器真机测试辅助脚本（Git Bash / Linux / macOS 均可执行）。
#
# 目标设备：小米平板 9 Pro Max（M367FC），Android 17 / SDK 37，arm64，无线 ADB。
# 应用：com.rusttunnel.controller / .MainActivity
# 默认 APK：android/app/build/outputs/apk/debug/app-debug.apk
# 性能 CSV：/sdcard/Android/data/com.rusttunnel.controller/files/stats/session-*.csv
#
# 用法：
#   bash scripts/android-adb-test.sh <子命令> [参数]
#   bash scripts/android-adb-test.sh help
#
# 环境变量：
#   ADB        adb 可执行文件路径（优先级最高）
#   SERIAL     目标设备序列号（多设备时必填；单设备时自动取第一个 device）
#
# 注意：脚本不做任何交互式输入，适合直接在终端或自动化里跑。

set -euo pipefail

# Git Bash / MSYS2 会把 `/sdcard/...`、`/data/local/tmp/...` 这类参数误当成本地
# POSIX 路径转换成 `D:/...`。adb 的设备端路径必须原样传递，故关闭参数路径转换；
# 本地 Windows 路径仍由 to_win_path 显式转换（adb install 用）。
export MSYS_NO_PATHCONV=1
export MSYS2_ARG_CONV_EXCL='*'

PACKAGE="com.rusttunnel.controller"
ACTIVITY=".MainActivity"
DEFAULT_APK="android/app/build/outputs/apk/debug/app-debug.apk"
REMOTE_STATS_DIR="/sdcard/Android/data/${PACKAGE}/files/stats"
STATS_OUT_DIR="./android-stats"

ADB_BIN=""
SERIAL_BIN=""

die() {
  echo "错误：$*" >&2
  exit 1
}

log() {
  echo "==> $*"
}

usage() {
  cat <<'EOF'
Android 平板控制器真机测试脚本

用法：
  bash scripts/android-adb-test.sh <子命令> [参数]

子命令：
  connect [IP:PORT]       adb connect 无线设备（省略地址则只列出设备）
  install [APK]           安装 APK（默认 android/app/build/outputs/apk/debug/app-debug.apk，-r 覆盖）
  launch                  启动 MainActivity
  stop                    force-stop 应用
  screenshot [OUT]        截图到 OUT（默认 screenshot-<时间戳>.png）
  logcat [LINES]          拉取并过滤日志（默认 400 行）
  stats                   拉取性能 CSV 到 ./android-stats/
  meminfo                 dumpsys meminfo
  gfxinfo                 dumpsys gfxinfo
  top                     top -b -n 1 前 40 行
  key <KEYCODE>           input keyevent（如 HOME / BACK / ENTER / KEYCODE_VOLUME_UP）
  text <STRING>           input text（空格自动转 %s，仅支持单行 ASCII）
  all                     install + launch + screenshot + logcat + stats
  help                    打印本帮助

环境变量：
  ADB      adb 可执行文件路径（默认依次查找 PATH、C:/Android/Sdk/platform-tools/adb.exe）
  SERIAL   目标设备序列号（多设备时必填）

示例：
  export ADB="C:/Android/Sdk/platform-tools/adb.exe"
  bash scripts/android-adb-test.sh connect 192.168.1.50:5555
  bash scripts/android-adb-test.sh install
  bash scripts/android-adb-test.sh all
  SERIAL=192.168.1.50:5555 bash scripts/android-adb-test.sh logcat 800
EOF
}

# ── adb / 设备发现 ─────────────────────────────────────────────────────────

resolve_adb() {
  if [ -n "${ADB:-}" ]; then
    if [ -x "$ADB" ] || command -v "$ADB" >/dev/null 2>&1; then
      ADB_BIN="$ADB"
      return 0
    fi
    die "ADB=$ADB 不存在或不可执行"
  fi

  if command -v adb >/dev/null 2>&1; then
    ADB_BIN="$(command -v adb)"
    return 0
  fi

  local cand
  for cand in "C:/Android/Sdk/platform-tools/adb.exe" "/c/Android/Sdk/platform-tools/adb.exe"; do
    if [ -x "$cand" ]; then
      ADB_BIN="$cand"
      return 0
    fi
  done

  die "找不到 adb。请把 platform-tools 加入 PATH，或 export ADB=<adb 路径>（默认查找 C:/Android/Sdk/platform-tools/adb.exe）"
}

adb_devices() {
  "$ADB_BIN" devices | tr -d '\r'
}

resolve_serial() {
  if [ -n "${SERIAL:-}" ]; then
    SERIAL_BIN="$SERIAL"
    return 0
  fi

  local first
  first="$(adb_devices | awk 'NR > 1 && $2 == "device" { print $1; exit }')"
  if [ -z "$first" ]; then
    adb_devices >&2 || true
    die "没有处于 device 状态的设备。先执行：bash scripts/android-adb-test.sh connect <IP:PORT>"
  fi
  SERIAL_BIN="$first"
}

# 所有针对设备的调用都必须带 -s "$SERIAL_BIN"。
adb_dev() {
  "$ADB_BIN" -s "$SERIAL_BIN" "$@"
}

# Git Bash 下 Windows 版 adb.exe 只认 Windows 路径。
to_win_path() {
  if command -v cygpath >/dev/null 2>&1; then
    cygpath -w "$1"
  else
    printf '%s\n' "$1"
  fi
}

# 设备端 `input text` 的转义：空格 -> %s，单引号 -> '\''（包进设备 shell 单引号里）。
escape_input_text() {
  local s="${1// /%s}"
  s="${s//\'/\'\\\'\'}"
  printf '%s' "$s"
}

# ── 子命令 ─────────────────────────────────────────────────────────────────

cmd_connect() {
  local target="${1:-}"
  if [ -n "$target" ]; then
    log "adb connect $target"
    "$ADB_BIN" connect "$target" || true
  else
    echo "提示：未提供地址，仅列出当前设备。用法：bash scripts/android-adb-test.sh connect <IP:PORT>"
  fi
  echo "已连接设备："
  adb_devices
}

cmd_install() {
  resolve_serial
  local apk="${1:-$DEFAULT_APK}"
  [ -f "$apk" ] || die "APK 不存在：$apk（先运行 scripts/build-android-apk.sh）"
  log "安装 $apk（-r 覆盖） → $SERIAL_BIN"
  adb_dev install -r "$(to_win_path "$apk")"
  log "安装完成"
}

cmd_launch() {
  resolve_serial
  log "启动 $PACKAGE/$ACTIVITY → $SERIAL_BIN"
  adb_dev shell am start -n "$PACKAGE/$ACTIVITY"
}

cmd_stop() {
  resolve_serial
  log "force-stop $PACKAGE → $SERIAL_BIN"
  adb_dev shell am force-stop "$PACKAGE"
}

cmd_screenshot() {
  resolve_serial
  local out="${1:-screenshot-$(date +%Y%m%d-%H%M%S).png}"
  log "截图 → $out"
  adb_dev exec-out screencap -p > "$out"
  [ -s "$out" ] || die "截图失败（文件为空）：$out"
  log "已保存 $out"
}

cmd_logcat() {
  resolve_serial
  local lines="${1:-400}"
  case "$lines" in
    '' | *[!0-9]*) die "行数必须是整数：$lines" ;;
  esac
  adb_dev logcat -d -v time \
    | tr -d '\r' \
    | grep -E 'rust_tunnel|android_jni|RustTunnel|MediaCodec|AndroidRuntime' \
    | tail -n "$lines" || true
}

cmd_stats() {
  resolve_serial
  local list
  list="$(adb_dev shell "ls -1 '$REMOTE_STATS_DIR' 2>/dev/null" | tr -d '\r' || true)"
  if [ -z "$list" ]; then
    echo "远端没有 CSV：$REMOTE_STATS_DIR"
    echo "请先在会话页打开「性能记录」，写几秒后再拉取。"
  fi
  mkdir -p "$STATS_OUT_DIR"
  local pulled=0
  local name
  while IFS= read -r name; do
    [ -n "$name" ] || continue
    log "pull $name"
    adb_dev pull "$REMOTE_STATS_DIR/$name" "$STATS_OUT_DIR/" >/dev/null
    pulled=$((pulled + 1))
  done <<< "$list"
  log "已拉取 $pulled 个文件到 $STATS_OUT_DIR/"
  ls -l "$STATS_OUT_DIR" 2>/dev/null || true
}

cmd_meminfo() {
  resolve_serial
  adb_dev shell dumpsys meminfo "$PACKAGE" | tr -d '\r'
}

cmd_gfxinfo() {
  resolve_serial
  adb_dev shell dumpsys gfxinfo "$PACKAGE" | tr -d '\r'
}

cmd_top() {
  resolve_serial
  adb_dev shell top -b -n 1 | tr -d '\r' | head -n 40 || true
}

cmd_key() {
  resolve_serial
  local key="${1:-}"
  [ -n "$key" ] || die "用法：bash scripts/android-adb-test.sh key <KEYCODE，如 HOME/BACK/ENTER/KEYCODE_VOLUME_UP>"
  adb_dev shell input keyevent "$key"
}

cmd_text() {
  resolve_serial
  local raw="${1:-}"
  [ -n "$raw" ] || die "用法：bash scripts/android-adb-test.sh text <字符串>（仅单行 ASCII）"
  case "$raw" in
    *$'\n'*) die "text 只支持单行，不支持换行" ;;
  esac
  adb_dev shell "input text '$(escape_input_text "$raw")'"
}

cmd_all() {
  local apk="${1:-$DEFAULT_APK}"
  cmd_install "$apk"
  cmd_launch
  log "等待 4 秒让首帧/日志就绪…"
  sleep 4
  cmd_screenshot
  cmd_logcat
  cmd_stats
  log "all 完成"
}

# ── 入口 ───────────────────────────────────────────────────────────────────

case "${1:-}" in
  '' | help | -h | --help)
    usage
    exit 0
    ;;
esac

resolve_adb

case "${1:-}" in
  connect)    shift; cmd_connect "${1:-}" ;;
  install)    shift; cmd_install "${1:-}" ;;
  launch)     cmd_launch ;;
  stop)       cmd_stop ;;
  screenshot) shift; cmd_screenshot "${1:-}" ;;
  logcat)     shift; cmd_logcat "${1:-}" ;;
  stats)      cmd_stats ;;
  meminfo)    cmd_meminfo ;;
  gfxinfo)    cmd_gfxinfo ;;
  top)        cmd_top ;;
  key)        shift; cmd_key "${1:-}" ;;
  text)       shift; cmd_text "${1:-}" ;;
  all)        shift; cmd_all "${1:-}" ;;
  *)
    usage >&2
    die "未知子命令：$1"
    ;;
esac
