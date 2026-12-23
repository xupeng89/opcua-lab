# CI 与性能基准

## CI 流水线（`.github/workflows/ci.yml`）

| Job | Runner | 内容 |
|---|---|---|
| `lint` | ubuntu-latest | `cargo fmt --all --check` + `cargo clippy --workspace --all-targets -- -D warnings` |
| `test` | ubuntu-latest、macos-latest | `cargo build --workspace --all-targets` + `cargo test --workspace` |

要点：

- **依赖**：`open62541-sys` 用 CMake 从源码构建 bundled open62541 + mbedtls，构建脚本还要跑 bindgen，所以 Linux 上必须装 `cmake`、`build-essential`、`libclang-dev`、`clang`；macOS runner 自带工具链，无需额外安装。
- **缓存**：`Swatinem/rust-cache@v2` 按 job/平台分别缓存，命中后主要省的是依赖编译；C 库的 CMake 产物也在 `target` 里，一并命中。
- **触发**：`push`（main）、`pull_request`、手动 `workflow_dispatch`；同一分支并发提交取消旧流水线。
- **不纳入 Windows**：Windows 构建验证是独立待办（`scripts/gen-dev-certs.sh` 目前是 bash、open62541 需要 MSVC 工具链适配），先加进来只会长期红灯、掩盖真实回归，等 Windows 路走通后再扩矩阵。
- **vendored fork 不在成员里**：`crates/open62541`（`[patch.crates-io]` 的补丁 fork）被根清单 `exclude`，因此 `fmt --all` / `clippy --workspace` / `test --workspace` 都不覆盖它；它的编译仍随依赖图被 `build --workspace` 覆盖。要单独类型检查：`cargo check --manifest-path crates/open62541/Cargo.toml`（会生成独立 `Cargo.lock`，勿提交）。
- **ignored 用例**：`interop`（需要 Python 侧 `asyncua`）、soak（`STRESS_SOAK_SECS`）与客户端 10k 点位克隆基线（`app_clone_cost_at_ten_thousand_points`）默认 `#[ignore]`，CI 只跑常规用例；stress 的 16 个用例约 1 分钟，正常跑。

## 性能基准（`.github/workflows/bench.yml`）

基准不挂在 PR 上（构建 open62541 + criterion 采样成本高），改为**每周一 03:00 UTC 定时** + 手动触发；结果以 `target/criterion` 报告（HTML）、stress 日志和 T6.4 端到端 `performance.json` / `performance.csv` 上传 artifact，保留 30 天。

手动带基线对比：

```
Actions → Benchmarks → Run workflow → baseline 填 main
```

对应命令是 `cargo bench -p comm-core -p comm-config -p comm-points -- --baseline main`，用于「这次改动比上次慢了多少」的回归判断。

### 本机怎么跑

```sh
# 全量基准（criterion 默认采样，约 3–5 分钟）
cargo bench -p comm-core -p comm-config -p comm-points

# 只看某一组
cargo bench -p comm-core -- store_update
cargo bench -p comm-points -- config_points

# 快速粗测（不写进报告，只用于看数量级）
cargo bench -p comm-core --bench store -- --sample-size 10 --measurement-time 2 --warm-up-time 1
```

只跑 `-p comm-core` 时不会编译 open62541，迭代很快；`-p comm-config` 与 `-p comm-points` 同样不依赖 C 库。端到端指标需单独运行下方 `performance_baseline` 或 `stress`。

### T6.4 端到端指标（JSON/CSV）

`apps/opcua-server/tests/performance.rs` 启动真实 `opcua-server` 进程，统一输出 JSON/CSV：启动到可连接、Namespace 解析与 Browse 发现、单点/批量 Read/Write 延迟、订阅首次/变更通知延迟、多客户端吞吐与错误率。与 Criterion 的进程内纯计算基准分开统计，口径不能混用。

```sh
# 1k/10k 点位 + 5 客户端，本机约 17s；产物路径由 PERF_ARTIFACT_DIR 指定
PERF_ARTIFACT_DIR=docs/T6.4-性能指标与基线 \
  cargo test -p opcua-server --test performance performance_baseline -- --ignored --nocapture --test-threads=1

# 跨 commit 对比（匹配 points/clients 场景，输出差值%）
python3 scripts/compare_perf.py <baseline.json> <candidate.json>
```

可调环境变量：`PERF_POINTS`（默认 `1000,10000`）、`PERF_CLIENTS`（默认 `5`，可写 `1,5,20`）、`PERF_SINGLE_SAMPLES`、`PERF_BATCH_ROUNDS`、`PERF_NOTIFY_ROUNDS`、`PERF_LOAD_MS`、`PERF_READ_CHUNK`、`PERF_LOAD_BATCH_POINTS`、`PERF_ARTIFACT_DIR`。默认非 ignored 的 `performance_smoke_outputs_json_and_csv` 只做小规模 schema 校验；bench workflow 每周/手动运行 `performance_baseline` 并上传 `performance-<os>` artifact。基线数字、指标定义与限制见 `docs/T6.4-性能指标与基线.md`。

### 基准覆盖

| 组 | 用例 | 说明 |
|---|---|---|
| `store_update` | 1k / 10k / 100k 点位下更新热点 | 采集侧高频写入路径：写锁 + 状态克隆 + 事件广播 |
| `store_update_random` | 1k / 10k 点位轮转写入 | 缓存局部性变差时的退化情况 |
| `store_snapshot` | 1k / 10k / 100k 点位全表快照 | 批量读、TUI 刷新、诊断上报的开销 |
| `store_update_with_subscriber` | 有存活订阅者但不消费 | 事件广播的固定成本（环形缓冲堆积） |
| `config_points` | 500 / 5k / 20k 点位 TOML 解析（含校验） | 启动耗时的主要来源 |
| `config_cidr` | `/24`、`/20` 网段展开 | 局域网探测前的地址计算 |

### 参考基线（本机 macOS arm64，bench profile）

采样参数：`--sample-size 10 --measurement-time 2 --warm-up-time 1`，只用于数量级对比，正式数字以 CI artifact 为准。

| 用例 | 中位耗时 | 吞吐 |
|---|---|---|
| `store_update/hot_point/1000` | 68 ns | 14.7 M 次/s |
| `store_update/hot_point/10000` | 66 ns | 15.1 M 次/s |
| `store_update/hot_point/100000` | 65 ns | 15.5 M 次/s |
| `store_update_random/rotating/1000` | 75 ns | 13.3 M 次/s |
| `store_update_random/rotating/10000` | 79 ns | 12.7 M 次/s |
| `store_update_with_subscriber/hot_point/10000` | 70 ns | 14.3 M 次/s |
| `store_snapshot/all_points/1000` | 63 µs | 15.9 M 点/s |
| `store_snapshot/all_points/10000` | 1.01 ms | 9.9 M 点/s |
| `store_snapshot/all_points/100000` | 14.5 ms | 6.9 M 点/s |
| `config_points/parse/5000` | 6.75 ms | 740 K 点/s |
| `config_points/parse/20000` | 28.0 ms | 715 K 点/s |
| `config_points/parse_and_validate/20000` | 37.8 ms | 529 K 点/s |
| `config_cidr/expand/192.168.1.0/24` | 393 ns | — |
| `config_cidr/expand/10.0.0.0/20` | 2.23 µs | — |

### 长时资源曲线

- **TUI 自身**：顶部 `Process` 行每秒采样当前进程的 CPU 与 RSS，CPU 历史保留 60 个点画成迷你曲线；采样在会话内进行，断线等待时不刷新。
- **外部 Server**：`./scripts/monitor-process.sh <pid> [间隔秒] [总时长秒]` 输出 `timestamp,cpu_percent,rss_kb` CSV，适合配合 `soak`/`stress` 长时间跑：

```sh
# 采 1 小时，1s 一个点；结束后可用 awk 看峰值/均值
./scripts/monitor-process.sh "$(pgrep -n opcua-server)" 1 3600 > soak.csv
awk -F, 'NR>1 {cpu+=$2; rss+=$3; if($2>maxcpu)maxcpu=$2; if($3>maxrss)maxrss=$3; n++} END {printf "avg cpu %.1f%%, peak %.1f%%, avg rss %.0f MB, peak %.0f MB\n", cpu/n, maxcpu, rss/n/1024, maxrss/1024}' soak.csv
```

### 怎么读这些数字

- **写入热点与点位数基本无关**（65–68 ns）：`update` 走 `RwLock` 写锁 + 单点克隆，`HashMap` 查找在 1k 与 100k 下差异被锁开销盖住。轮转写入慢约 15%，是缓存不命中导致的，符合预期。
- **事件广播很便宜**：有订阅者时只多约 4 ns（60 万次/秒的订阅者才会成为瓶颈）。真正的风险是订阅者**不消费**导致环形缓冲堆积，那属于消费侧限流问题，不是写入成本。
- **快照是线性克隆**：10k 点位 1 ms、100k 14.5 ms。任何「每次刷新都 snapshot」的设计在 10k 以上就会吃掉几十 Hz 的预算——TUI 与批量读都应基于增量事件，而不是全表快照。
- **配置解析约 700 K 点/秒**：20k 点位 28 ms、加校验 38 ms，相比 UA 节点创建（10k 点位约 1.2 s）可以忽略；点位规模继续涨时先优化节点创建，不必动解析。
- **端到端性能基线**统一以 `performance_baseline` 写出的 JSON/CSV 为准（1k/10k 点位 + 多客户端负载，覆盖网络与 UA 栈，见 `docs/T6.4-性能指标与基线.md`）；`stress` 保留为快速压力检查，criterion 只测进程内纯计算。
