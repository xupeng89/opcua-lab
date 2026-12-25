#!/bin/bash
DB=/tmp/opcua_event_history_1h/events.sqlite3
PID=63470
OUT=/tmp/opcua_event_history_1h/db_size.csv
echo "timestamp,db_bytes,wal_bytes,shm_bytes,total_bytes" > "$OUT"
while kill -0 "$PID" 2>/dev/null; do
  ts=$(date +%s)
  db=$(stat -f%z "$DB" 2>/dev/null || echo 0)
  wal=$(stat -f%z "${DB}-wal" 2>/dev/null || echo 0)
  shm=$(stat -f%z "${DB}-shm" 2>/dev/null || echo 0)
  echo "$ts,$db,$wal,$shm,$((db+wal+shm))" >> "$OUT"
  sleep 30
done
