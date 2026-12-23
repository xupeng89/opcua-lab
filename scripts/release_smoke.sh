#!/usr/bin/env bash
# Release 发布包启动冒烟：验证三个可执行文件存在，真实启动 opcua-server 并检查端口可连接、
# SIGTERM 可正常退出，同时确认两个 TUI 二进制的参数解析入口可运行。
#
# 用法：
#   ./scripts/release_smoke.sh [bin_dir]
# bin_dir 缺省为 target/release（相对路径按仓库根目录解析）。脚本只使用临时配置目录与
# 动态挑选的 127.0.0.1 高端口，不改动仓库 config/ 或占用 8840/8841/8850。

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN_DIR="${1:-$ROOT/target/release}"
case "$BIN_DIR" in
  /*) ;;
  *) BIN_DIR="$ROOT/$BIN_DIR" ;;
esac
if [ ! -d "$BIN_DIR" ]; then
  echo "ERROR: 发布包目录不存在: $BIN_DIR" >&2
  exit 1
fi
BIN_DIR="$(cd "$BIN_DIR" && pwd)"

for bin in opcua-server opcua-server-tui opcua-client-tui; do
  if [ ! -x "$BIN_DIR/$bin" ]; then
    echo "ERROR: 缺少可执行文件: $BIN_DIR/$bin" >&2
    exit 1
  fi
done

echo "[release-smoke] bin_dir=$BIN_DIR"
echo "[release-smoke] host=$(uname -srm)"
if [ -r /etc/os-release ]; then
  # shellcheck disable=SC1091
  . /etc/os-release
  echo "[release-smoke] distro=${PRETTY_NAME:-unknown}"
fi
if command -v ldd >/dev/null 2>&1; then
  echo "[release-smoke] ldd=$(ldd --version 2>&1 | head -n 1)"
fi

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/opcua-release-smoke.XXXXXX")"
SERVER_PID=""
SERVER_LOG="$TMP_DIR/server.log"

cleanup() {
  if [ -n "$SERVER_PID" ] && kill -0 "$SERVER_PID" 2>/dev/null; then
    kill -TERM "$SERVER_PID" 2>/dev/null || true
    sleep 0.2
    kill -KILL "$SERVER_PID" 2>/dev/null || true
  fi
  if [ "${RELEASE_SMOKE_KEEP:-0}" = "1" ]; then
    echo "[release-smoke] 保留临时目录: $TMP_DIR"
  else
    rm -rf "$TMP_DIR"
  fi
}
trap cleanup EXIT

fail() {
  echo "ERROR: $*" >&2
  if [ -f "$SERVER_LOG" ]; then
    echo "--- server.log ---" >&2
    cat "$SERVER_LOG" >&2
  fi
  exit 1
}

find_free_port() {
  local start="${RELEASE_SMOKE_PORT:-18550}"
  local end=$((start + 50))
  local port
  for ((port = start; port < end; port++)); do
    if ! (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
      echo "$port"
      return 0
    fi
  done
  return 1
}

PORT="$(find_free_port)" || fail "找不到可用测试端口（${RELEASE_SMOKE_PORT:-18550}..+50）"
echo "[release-smoke] 临时端口: 127.0.0.1:$PORT"

mkdir -p "$TMP_DIR/config"

cat > "$TMP_DIR/config/server.toml" <<EOF
[application]
name = "OPC UA release smoke server"
config_version = 1

[[connections]]
id = "opcua-smoke"
protocol = "opcua"
role = "server"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:${PORT}"
application_uri = "urn:dtsp:opcua:server"
namespace_uri = "urn:dtsp:opcua:lab"
security_policy = "None"
security_mode = "None"
EOF

cat > "$TMP_DIR/config/points.toml" <<'EOF'
[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Release Smoke Process"

[[points]]
id = "SmokePoint"
parent = "Process"
browse_name = "SmokePoint"
display_name = "SmokePoint"
data_type = "double"
initial_value = 1.0
access = "read_write"
EOF

cat > "$TMP_DIR/config/active.toml" <<'EOF'
profile = "default"

[profiles.default]
server = "server.toml"
points = "points.toml"
EOF

cat > "$TMP_DIR/config/client.toml" <<EOF
[application]
name = "OPC UA release smoke client"
config_version = 1

[[connections]]
id = "opcua-client-smoke"
protocol = "opcua"
role = "client"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:${PORT}"
application_uri = "urn:dtsp:opcua:client"
namespace_uri = "urn:dtsp:opcua:lab"
security_policy = "None"
security_mode = "None"
EOF

# 某些自动化环境会带着被阻塞的 SIGTERM/SIGINT 信号掩码启动子进程，exec 不会自动清除，
# 服务端会因此收不到 SIGTERM（现有集成测试同样在 spawn 前清掩码）。优先用 python3 的
# os.execv 在启动瞬间清空掩码，保持 PID 不变；没有 python3 时回退到直接启动并提示。
if command -v python3 >/dev/null 2>&1; then
  (
    cd "$TMP_DIR"
    exec python3 -c 'import os, signal, sys; signal.pthread_sigmask(signal.SIG_SETMASK, set()); os.execv(sys.argv[1], sys.argv[1:])' \
      "$BIN_DIR/opcua-server" --source static
  ) >"$SERVER_LOG" 2>&1 &
else
  echo "[release-smoke] 警告: 未找到 python3，使用继承的信号掩码直接启动 opcua-server" >&2
  (
    cd "$TMP_DIR"
    exec "$BIN_DIR/opcua-server" --source static
  ) >"$SERVER_LOG" 2>&1 &
fi
SERVER_PID=$!

ready=0
for ((i = 0; i < 150; i++)); do
  if ! kill -0 "$SERVER_PID" 2>/dev/null; then
    fail "opcua-server 启动后提前退出"
  fi
  if (exec 3<>"/dev/tcp/127.0.0.1/$PORT") 2>/dev/null; then
    ready=1
    break
  fi
  sleep 0.1
done
if [ "$ready" != "1" ]; then
  fail "opcua-server 在 15 秒内未监听 127.0.0.1:$PORT"
fi
sleep 0.5
kill -0 "$SERVER_PID" 2>/dev/null || fail "opcua-server 接受连接后退出"
if grep -q "panicked at" "$SERVER_LOG"; then
  fail "opcua-server 日志出现 panic"
fi
echo "[release-smoke] opcua-server 已监听且 TCP 可连接"

TIMEOUT_MARK="$TMP_DIR/terminate_timeout"
(
  # 轮询等待主进程被 wait 回收后退出，不依赖 kill 子 shell（某些自动化环境会阻塞 SIGTERM）。
  for ((tick = 0; tick < 100; tick++)); do
    if ! kill -0 "$SERVER_PID" 2>/dev/null; then
      exit 0
    fi
    sleep 0.1
  done
  : > "$TIMEOUT_MARK"
  kill -KILL "$SERVER_PID" 2>/dev/null || true
) &
WATCHER_PID=$!

kill -TERM "$SERVER_PID"
set +e
wait "$SERVER_PID"
status=$?
set -e
wait "$WATCHER_PID" 2>/dev/null || true
SERVER_PID=""

if [ -f "$TIMEOUT_MARK" ]; then
  fail "opcua-server 收到 SIGTERM 后 10 秒内未退出"
fi
if [ "$status" -ne 0 ]; then
  fail "opcua-server SIGTERM 退出码为 $status（期望 0）"
fi
echo "[release-smoke] opcua-server SIGTERM 正常退出（exit 0）"

for bin in opcua-server-tui opcua-client-tui; do
  out="$TMP_DIR/$bin.out"
  set +e
  (cd "$TMP_DIR" && "$BIN_DIR/$bin" --release-smoke-invalid) >"$out" 2>&1
  status=$?
  set -e
  if [ "$status" -eq 0 ]; then
    fail "$bin 接受了非法参数（退出码 0）"
  fi
  if ! grep -q "未知参数" "$out"; then
    echo "--- $bin output ---" >&2
    cat "$out" >&2
    fail "$bin 未进入参数解析入口"
  fi
  echo "[release-smoke] $bin 可执行且参数解析入口正常（headless 下不验证交互渲染）"
done

echo "[release-smoke] PASS"