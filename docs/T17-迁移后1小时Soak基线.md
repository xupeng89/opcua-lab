# T17 迁移后 1 小时 Soak 与资源曲线基线

- 执行日期：2026-12-25
- 分支：`feat/reliability-hardening`
- 代码版本：`6661556`（`test: restore async-opcua stress and soak harness`）+ 工作区 T17 24h Soak 测试恢复/`tests/common` 抽取改动（未修改生产代码）
- 结论：**通过**。`soak_read_write` 在 Apple M3 / macOS 27.3 arm64 上连续运行 **3603.36s**，完成 **3540 轮**“1000 点批量读 + 单点写入 + 回读”，**0 错误、0 失败、正常退出**；CPU 平均 **6.58%**、峰值 **13.93%**；RSS 平均 **31,935 KB（约 31.2 MiB）**、峰值 **68,800 KB（约 67.2 MiB，启动瞬态）**，20 分钟后稳定在 **22,768–32,112 KB**（均值 29,572 KB，结束 28,912 KB），**无持续 RSS 增长**。

> 本基线验证的是 async-opcua 迁移后单客户端、1000 点位、长时间批量读写链路的稳定性与进程 CPU/RSS 曲线，不等同于工业级稳定性验收；订阅、多客户端、故障组合与 24 小时运行分别由其他 T17/T6 项覆盖，正式 24h 只在 Windows 执行。

## 1. 运行环境

| 项目 | 值 |
|---|---|
| 主机 | Apple M3，8 核 |
| 内存 | 16 GiB（`17179869184` bytes） |
| 系统 | Darwin 27.3.0 arm64（macOS 27.3，Build `26C62`） |
| Rust | `rustc 1.100.1 (20ddd0171 2026-11-25)` |
| 构建 | `profile=debug`（测试构建） |
| Server 配置 | `security_policy = "None"`、`security_mode = "None"`、`127.0.0.1:51645` |
| 点位 | 1000 个 `double` 类型 `P0..P999`，`access = "read_write"`，挂载于 `Process` 对象下 |
| 陈旧阈值 | `stale_after_ms = 604800000`（7 天，配置上限；仅用于 Soak 避免静态点按设计进入 Uncertain） |
| 采样 | 1 Hz，`timestamp,cpu_percent,rss_kb`，共 3572 个样本（15:36:09–16:35:54，跨度 3585s，最大间隔 2s） |

## 2. 被测场景

`apps/opcua-server/tests/stress.rs::soak_read_write`：

1. 每秒批量读取全部 1000 个点位（分块 500）并校验全部为 Good；
2. 写入 `P0`（`Double(42.0 + iterations % 100)`）；
3. 回读 `P0` 并校验 Good 且与写入值一致；
4. 等待 1 秒后继续，直到达到 `STRESS_SOAK_SECS=3600`。

临时配置由 `apps/opcua-server/tests/common/mod.rs` 生成，不触碰本地 `config/`；`server.toml` 将 `stale_after_ms` 放宽到 7 天。本用例不创建 Subscription，不注入断线或故障；连接贯穿全程（同一 `opcua-server` PID 2608，3540 轮均成功，无错误）。

## 3. 执行命令

```bash
/usr/bin/caffeinate -dimsu -t 3720 bash -c '
  cd /Users/xupeng/Documents/rustWorkspace/opcua-lab &&
  export PATH=/opt/homebrew/bin:$PATH OPCUA_TEST_KEEP_CONFIG=1 STRESS_SOAK_SECS=3600 STRESS_POINTS=1000 &&
  exec cargo test -p opcua-server --test stress soak_read_write -- --ignored --nocapture --test-threads=1
'
```

- 使用 `caffeinate -dimsu -t 3720` 防止宿主空闲休眠（`pmset -g assertions` 确认 `PreventUserIdleSystemSleep` 与 `PreventUserIdleDisplaySleep` 生效）。
- Server 启动后以 1 Hz 采样被测 `opcua-server` 进程：CPU 用 `libproc` `proc_pid_rusage(pid, 2, ...)` 的 `ri_user_time + ri_system_time` 差值 / 墙钟时间（单核 100% 口径），RSS 取 `ri_resident_size / 1024` KB。
- 运行结束后测试子进程、Server、采样脚本与 `caffeinate` 均自行退出，无残留进程。

## 4. 运行结果

### 4.1 功能与错误

| 指标 | 结果 |
|---|---|
| 测试总时长 | 3603.36s（1h 0m 3.36s） |
| 循环时长 | 3600.55s |
| 读写轮次 | 3540 轮（每轮 1000 点批量读 + 1 点写 + 回读） |
| 批量读点位总数 | 3,540,000 点次 |
| 写入 / 回读 | 3540 / 3540，全部 Good 且回读值一致 |
| 测试错误数 | 0 |
| 重连次数 | 0（未注入断线；Server PID 2608 全程未变化，循环无错误；未单独统计客户端内部重连计数） |
| Server 日志 | 2 行（`[Source]` 静态数据源 + `[Server:opcua-main]` 监听），无 warning / error |
| 退出状态 | `1 passed; 0 failed; 2 filtered out`，测试进程 exit 0 |
| 残留进程 | 0（结束后无 `opcua-server`、`stress-*`、监控脚本、`caffeinate`） |
| 订阅残留 | 本用例不创建 Subscription，不适用 |

### 4.2 CPU 与 RSS

完整采样：`docs/T17-迁移后1小时Soak基线/soak-1h.csv`（3572 个样本，最大采样间隔 2s，无 >2s 缺口）。

| 指标 | 结果 |
|---|---|
| CPU 平均 | **6.58%**（按单核 100% 计） |
| CPU P95 | 9.73% |
| CPU 峰值 | **13.93%** |
| RSS 平均 | **31,935 KB（约 31.2 MiB）** |
| RSS P95 | 44,576 KB（约 43.5 MiB） |
| RSS 峰值 | **68,800 KB（约 67.2 MiB）**，出现在启动初始采样，属于启动瞬态 |
| RSS 最小 / 结束值 | 22,512 KB / 28,912 KB |
| 20 分钟后 RSS | 均值 29,572 KB，最小 22,768 KB，最大 32,112 KB，结束 28,912 KB |
| 采样连续性 | 最大相邻间隔 2s（3572 样本覆盖 3585s） |

10 分钟分桶：

| 时间段 | CPU 平均 | RSS 平均 | RSS 最大 | RSS 最小 |
|---|---:|---:|---:|---:|
| 0–10 min | 6.84% | 43,610 KB | 68,800 KB（启动瞬态） | 24,528 KB |
| 10–20 min | 6.59% | 29,649 KB | 30,320 KB | 22,512 KB |
| 20–30 min | 7.24% | 29,615 KB | 32,112 KB | 24,576 KB |
| 30–40 min | 5.82% | 29,218 KB | 30,624 KB | 25,296 KB |
| 40–50 min | 6.60% | 29,423 KB | 30,480 KB | 26,496 KB |
| 50–60 min | 6.34% | 30,042 KB | 32,000 KB | 22,768 KB |

RSS 解释：启动阶段分配后从 68,800 KB 回落；10 分钟后的分桶均值在 29,218–30,042 KB 之间波动（20 分钟后范围 22,768–32,112 KB），最后一轮结束值 28,912 KB，低于 20 分钟后均值。曲线存在分配器波动但**未观察到单调上升或持续 RSS 增长/泄漏趋势**。该结论只覆盖本机本轮 1 小时、1000 点位、单客户端、无订阅无故障场景。

### 4.3 与迁移前 T6.1 基线对比

| 指标 | 迁移前 T6.1（2026-12-22，`7f97a7a`） | 本次 T17 async-opcua（2026-12-25，`6661556`+工作区） |
|---|---|---|
| 运行时长 | 3602.28s | 3603.36s |
| 读写轮次 | 3555 | 3540 |
| 错误 / 退出 | 0 错误，exit 0 | 0 错误，exit 0 |
| CPU 平均 / 峰值 | 1.89% / 3.03% | 6.58% / 13.93% |
| RSS 稳定期均值 | 约 14.5 MB（20 分钟后） | 约 29.5 MB（20 分钟后） |
| RSS 峰值 | 66,896 KB（启动瞬态） | 68,800 KB（启动瞬态） |
| 采样缺口 | 最大 2s | 最大 2s |

说明：两次均为 macOS 本机 debug 测试构建口径，但底层协议栈已从迁移前实现切换为 async-opcua + Tokio。本次作为**迁移后新基线**记录，CPU 与稳定期 RSS 高于旧基线；未发现随运行时间持续增长。后续性能优化以本文件为对照，不将旧基线差异直接判为回归。

## 5. 验证记录

| 检查 | 结果 |
|---|---|
| `STRESS_SOAK_SECS=3600 ... soak_read_write -- --ignored --nocapture --test-threads=1` | **1 passed / 0 failed**，3603.36s，3540 轮，exit 0（日志 `soak-1h.log`） |
| `cargo fmt --all -- --check` / `cargo clippy --workspace --all-targets --offline -- -D warnings` | 通过（工作区 24h Soak 恢复增量上一轮已验证，本次未改 Rust 代码） |
| 资源采样 | 3572 样本，跨度 3585s，最大间隔 2s，无 >2s 缺口 |
| 残留进程 | 无 `opcua-server` / `stress-*` / 监控脚本 / `caffeinate` |

## 6. 证据清单与复现

目录：`docs/T17-迁移后1小时Soak基线/`

| 文件 | 内容 |
|---|---|
| `soak-1h.csv` | 1 Hz 监控曲线（3572 样本） |
| `soak-1h.log` | 有效运行测试输出（含每 60 轮进度与结果） |
| `server.log` | 被测 Server 完整日志（2 行） |
| `metadata.txt` | commit SHA、分支、机器规格、时间、PID、命令、结果与统计 |
| `config/{server.toml,points.toml}` | 运行配置副本（1000 点） |
| `monitor-process-libproc.py` | 本机 libproc 采样脚本（`timestamp,cpu_percent,rss_kb`） |
| `caffeinate.pid`、`test.pid`、`server.pid`、`monitor.pid` | 运行进程 PID 记录 |

复现：按第 3 节命令启动，待 `opcua-server` 子进程出现后执行 `python3 docs/T17-迁移后1小时Soak基线/monitor-process-libproc.py <server_pid> 1 > soak-1h.csv`。

## 7. 限制

- 本场景无 Subscription、无客户端/Server 故障注入、无多客户端与安全通道；订阅长时运行、故障恢复、慢消费者与多客户端组合由 T6.3/T17 其它用例覆盖。
- 本场景未单独统计客户端内部重连次数；结论基于同一 Server PID、0 错误与 3540 轮全部成功。
- Windows 24h 正式运行与 `scripts/run_soak_24h.ps1` 实跑仍需在 Windows 环境完成（24h 不在本机执行）。
