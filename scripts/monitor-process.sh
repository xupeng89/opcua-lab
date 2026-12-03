#!/usr/bin/env bash
# 采样指定进程的 CPU 与 RSS，输出 CSV（时间戳、CPU%、RSS KB）。
# 用法：./scripts/monitor-process.sh <pid> [间隔秒=1] [总时长秒=0，0 表示直到进程退出]
# 例：./scripts/monitor-process.sh "$(pgrep -n opcua-server)" 1 3600 > soak.csv
set -euo pipefail

pid=${1:?usage: $0 <pid> [interval_secs] [duration_secs]}
interval=${2:-1}
duration=${3:-0}

printf 'timestamp,cpu_percent,rss_kb\n'
start=$(date +%s)
while kill -0 "$pid" 2>/dev/null; do
  stats=$(ps -o %cpu= -o rss= -p "$pid" 2>/dev/null) || break
  cpu=$(awk '{print $1}' <<<"$stats")
  rss=$(awk '{print $2}' <<<"$stats")
  [ -n "$cpu" ] && [ -n "$rss" ] || break
  printf '%s,%s,%s\n' "$(date +%s)" "$cpu" "$rss"
  if [ "$duration" -gt 0 ] && [ $(( $(date +%s) - start )) -ge "$duration" ]; then
    break
  fi
  sleep "$interval"
done
