# 证书管理改造计划

> 状态：自动化实施完成，待 UaExpert 手工验收。P0、P1 CLI、P2（服务端安全预检/rejected/写回/轮换）、客户端证书页、本地 CA/CSR 签发与 SAN/Application URI 校验已完成；P4 自动化回归（含 C7 CA 轮换重连）已通过；外部 CA 回填、客户端多证书组切换与服务端 TUI 回填、本地 CA 代签 CSR（`--sign-csr`）、无 TUI 的 rejected 列表与信任提升（`--list-rejected` / `--trust`）、目录式 CSR 审批队列（`--approve-csrs [--watch] [--interval]`）均已实现。
> 目标：把当前“手工跑脚本生成证书 + 配置文件填路径”的方式，改成应用内可初始化、查看、导入、信任和轮换证书；服务端优先，客户端紧随。
> 原则：不改变现有 OPC UA 安全协议与默认单 ns 行为；证书生成必须是显式动作，不在启动时自动生成。

## 0. 当前实现进度

已完成：

- `comm_opcua::security::certificate`：`CertificateSpec`、自签名证书生成、证书摘要解析、有效期校验、原子写盘与私钥 `0600`；
- `comm_opcua::security::initialize`：服务端安全连接批量初始化、已有证书跳过硬覆盖、证书/私钥单边缺失拒绝；
- `opcua-server --init-security` / `--force`：按 `server.toml` 中已配置的 `certificate` / `private_key` 路径生成服务端证书并创建 `trust_list` 目录；初始化成功后用 `toml_edit` 写回安全路径（含 `rejected_dir`）并保留 `.bak`；
- Server TUI 启动前安全预检页：证书/私钥/信任目录/用户检查，按 `i` 调用同一初始化服务；运行中按 `S` 打开安全页查看证书与 rejected 列表，按 `i` 回填外部 CA 签发的证书/私钥；
- `comm-config::security_edit`：只改指定连接的 `[connections.opcua.security]`，写前备份、写前后 `validate_config`、失败回滚；
- `comm_opcua::security::trust`：读取 rejected DER、找签发 CA、把 CA 或叶子证书提升进 `trust_list`，原文件保留；
- `comm_opcua::security::rotate`：规划并执行服务端叶子轮换（有 `pki/ca` 时用现有 CA 签发，无 CA 时自签名），旧证书/私钥备份、失败恢复；
- Server TUI 安全页 `R` 轮换入口：二次确认、断线提示、显示新指纹与备份路径；
- Client TUI 证书页（`K`）：查看当前证书、生成客户端证书（优先本地 CA）、导出 CSR、用本地 CA 代签 CSR、导入证书/私钥（校验密钥匹配与 Application URI）、`GetEndpoints` 只读读取并展示服务端证书（校验 endpoint SAN）、信任服务端/CA，动作后写回 `client.toml`；
- `security::validate_key_pair`：复用 open62541 `UA_CertificateUtils_checkKeyPair`，导入与轮换共用；
- `security::validate_application_uri` / `validate_endpoint_host`：解析 URI/DNS/IP SAN，导入客户端证书时校验 Application URI，信任服务端证书前校验 endpoint 主机；服务端启动预检也会校验自身证书 URI/SAN（通配监听地址跳过主机 SAN）；
- `security::ca`：创建/加载本地根 CA（`pki/ca`，CA:TRUE）、用 CA 签发叶子、导出 CSR+私钥；
- `opcua-server --init-ca`：显式创建本地 CA 并分发到 `trust-server` / `trust-client`；`--csr <name>` 导出外部 CA 用的 CSR；`--sign-csr <csr>` 用本地 CA 代签并输出 DER（可配 `--sign-out` / `--force`）；`--import-cert <cert>`（可配 `--import-key <key>`）校验并回填外部 CA 签发的叶子证书；`--list-rejected` 查看被拒证书，`--trust <cert>`（可配 `--trust-mode auto|issuer|leaf`）把证书提升进 `trust_list`，无 TUI 环境也能完成 rejected → 信任流程；
- `--init-security` 与 Server TUI 初始化优先使用现有 `pki/ca` 签发叶子；无 CA 时仍自签名；
- Client TUI 生成客户端证书同样优先使用本地 CA；`e` 导出客户端 CSR；`certificate_groups` + `active_certificate_group` 支持多证书组，证书页 `[` / `]` 切换并写回配置；
- 普通启动前用 `ServerSecurityPrecheck` 一次性给出可执行错误提示（含 `--init-security`）；
- `comm_opcua::security::approval`：目录式 CSR 审批队列。`opcua-server --approve-csrs`（一次性）或 `--approve-csrs --watch --interval <秒>`（常驻轮询，默认 2s，每轮重读 `pki/ca`）处理 `pki/csr-inbox/` 下的 PEM/DER CSR：解析 + 自签验签；身份绑定按 `server.toml` 已登记的安全 Server 连接（stem 等于连接 id 优先，否则按 ApplicationURI 唯一匹配）；校验 SAN URI/endpoint 主机/`CA:TRUE`/公钥强度（RSA ≥ 2048、EC ≥ P-256）；目标 `pki/csr-issued/<stem>.der` 已存在且未过期时拒绝（`--force` 覆盖，文件无法解析或已过期可直接覆盖）；通过用本地 CA 按配置推导的 `CertificateSpec` 签发并归档到 `pki/csr-processed/`，拒绝则移到 `pki/csr-rejected/` 并写 `<stem>.reason`；每次动作追加 `pki/csr-audit.log`；本机存在 `pki/<stem>.key` 时自动回填该连接的 `certificate`/`private_key` 并写回配置（含备份）。单条被拒不影响其余，退出码 0；签发前会按需把 DER CSR 转为临时 PEM，兼容 macOS 自带 LibreSSL 3.3.6 与 OpenSSL 4.x；
- 测试：证书生成/解析/写盘、SAN/Application URI 校验、服务端预检 URI/SAN 不匹配、服务端初始化、CLI 参数、配置写回、rejected 列表与信任提升、预检、自签名/CA 签发轮换、客户端证书页生成/备份/写回、CSR 审批队列（签发/各拒绝原因/`--force`/审计/进程级 `--approve-csrs` 与 `--watch` 端到端）；
- P4 自动化回归：`cargo test --workspace` 全部通过；`cargo fmt --all --check` 通过；`cargo clippy --workspace --all-targets -- -D warnings` 无告警（已折叠 `collapsible_if` 并为 `RotationMode::CaSigned` 装箱）。

尚未完成：

- 外部 CA 侧的 CSR 审批自动化：本地 CA 的审批/签发/回填已由目录式审批队列（`--approve-csrs`）自动完成；外部 CA 的真实审批/签发仍由外部系统完成（未对接 EST/ACME/CMP）；
- UaExpert 手工验收：服务端证书、客户端证书、证书组切换、信任链与轮换后的重连（自动化联调已覆盖：`--init-ca → --csr → --approve-csrs → 启动 Server → 安全客户端读写` 见 `apps/opcua-server/tests/csr_approval.rs`）。

> 说明：`--init-security` 优先使用现有 `pki/ca` 签发服务端叶子证书，无 CA 时回退自签名；`--init-ca` 才显式创建根 CA。`trust_list` 为空时服务端仍不能启动，需要放入客户端叶子证书（可同时放 CA）或临时 `accept_all`。完整开发 PKI 仍可用 `scripts/gen-dev-certs.sh`。

## 1. 结论与范围

### 1.1 服务端需要，但形态不是完整 UaExpert

服务端在安全模式下启动前必须有：

- `certificate` / `private_key`
- `trust_list`，或显式 `accept_all = true`

当前缺的是“首次安全初始化”和“信任链管理”，不是安全通道本身。服务端应提供：

1. 首次初始化向导或 CLI，生成服务端证书/私钥和信任目录；
2. 证书只读信息与启动前校验；
3. 显式轮换叶子证书，保留根 CA；
4. 查看 `rejected_dir` 中不受信客户端证书，并把签发 CA 加入 `trust_list`。

不建议服务端每次启动自动生成证书，也不建议把证书生成放在普通连接面板里；证书是服务身份，重建会导致已有客户端信任失效。

### 1.2 客户端需要自己的证书管理

客户端需要：

1. 生成客户端自签名证书或 CSR；
2. 导入已有证书/私钥，选择当前连接使用哪一组；
3. 查看服务端证书并导入信任目录；
4. 展示证书主题、SAN、Application URI、有效期、指纹和密钥匹配结果。

### 1.3 本期不做

- 完整 GDS / CA 服务端；
- 完整 GDS / 外部 CA 审批服务端（本仓库只提供 CSR 导出、本地 CA 代签和回填）；
- ECC 证书；
- PKCS#12 / 加密私钥仓库；
- CRL 生成器（继续使用外部 `openssl ca -gencrl`）；
- 自动接受服务端证书、自动覆盖已有私钥；
- UaExpert 全量功能复刻。

## 2. 当前基线

| 能力 | 现状 | 缺口 |
| --- | --- | --- |
| 服务端证书加载 | `SecuritySettings::load_certificate_bytes` 从配置路径读取 | 证书不存在时只能报错，没有生成入口 |
| 客户端证书加载 | `connection.rs` 建连时读取证书/私钥 | 同上 |
| 开发证书 | `scripts/gen-dev-certs.sh` 用 OpenSSL 生成 CA、Server/Client 证书 | 依赖 bash/openssl，不是应用能力 |
| 服务端信任 | `trust_list` + `rejected_dir`，`GetRejectedList` 不读取 rejected 目录 | 无 UI/命令查看和提升信任 |
| 服务端轮换 | `scripts/rotate-server-cert.sh` 与 Server TUI 安全页 `R` 写盘并备份；**需重启 Server 生效**（async-opcua 0.20.1 无运行时热轮换接口） | 无受控自动重启流程，重启期间会话/订阅中断后由客户端重连 |
| 客户端文件监听 | `SecurityFileWatcher` 检测证书/私钥/信任目录变化并重连 | 只监听，不管理 |
| 证书解析 | `open62541` 可选 `x509` feature 可把证书转 `X509Certificate` | 未启用，也没有统一信息模型 |

## 3. 设计

### 3.1 共享证书核心

新增 `crates/comm-opcua/src/security/certificate.rs`，由 `security.rs` 声明子模块并统一 re-export。调用方只使用 `comm_opcua::security::...`，不直接依赖子模块路径。

建议 API：

```rust
pub struct CertificateSpec {
    pub common_name: String,
    pub organization: String,
    pub country: String,
    pub application_uri: String,
    pub dns_names: Vec<String>,
    pub ip_addresses: Vec<IpAddr>,
    pub validity_days: u16,
    pub key_bits: u16,
}

pub struct GeneratedCertificate {
    pub certificate_der: Vec<u8>,
    pub private_key: Vec<u8>,
}

pub struct CertificateInfo {
    pub subject_common_name: Option<String>,
    pub issuer_common_name: Option<String>,
    pub not_before_unix: i64,
    pub not_after_unix: i64,
    pub sha256_fingerprint: String,
    pub self_signed: bool,
    pub application_uris: Vec<String>,
    pub dns_names: Vec<String>,
    pub ip_addresses: Vec<IpAddr>,
    pub is_ca: bool,
}

pub fn generate_self_signed(spec: &CertificateSpec) -> Result<GeneratedCertificate>;
pub fn inspect(certificate: &[u8]) -> Result<CertificateInfo>;
pub fn validate_application_uri(info: &CertificateInfo, application_uri: &str) -> Result<()>;
pub fn validate_endpoint_host(info: &CertificateInfo, endpoint: &str) -> Result<()>;
```

实现要点：

- 生成复用 `open62541::create_certificate`，RSA 2048、默认 3650 天、DER 证书；私钥按现有 `Certificate`/`PrivateKey` 可读格式保存；
- SAN 必须包含 `DNS:localhost`、`IP:127.0.0.1`、`URI:<application_uri>`；服务端跨机时追加用户选择的网卡 IP；
- SAN 不允许通配符；`0.0.0.0` 不能直接作为证书 SAN，要求选择实际地址；
- `validate_application_uri` 校验 Application URI；`validate_endpoint_host` 校验 endpoint host；有效期与密钥匹配分别由 `validate_time` / `validate_key_pair` 负责；
- `inspect` 用 `open62541` 的 `x509` feature（或等价的纯 Rust X.509 解析）输出主题、签发者、有效期、SAN、SHA-256 指纹；
- 私钥文件 Unix 权限 `0600`，Windows 使用当前用户 ACL；日志只打印路径、主题和指纹，不打印私钥内容；
- 写文件采用临时文件 + rename，先校验再覆盖；默认拒绝覆盖已有文件，需显式 `overwrite = true` 或交互确认。

### 3.2 服务端流程

#### 首次初始化

入口优先级：

1. `opcua-server --init-security`：不启动 UA Server，只生成/导入证书并更新配置；
2. Server TUI 首次安全配置预检：检测到证书缺失时显示初始化页，确认后调用同一服务；
3. 普通启动仍然只加载，不自动生成；失败信息带上可执行的初始化提示。

流程：

1. 读取 profile 对应 `server.toml`；
2. 选择或生成服务端证书：
   - 生成：CN、组织、Application URI、监听地址/SAN、有效期；
   - 导入：选择已有 DER/PEM 证书与私钥；
3. 校验证书和私钥匹配、SAN 覆盖 endpoint、Application URI 一致；
4. 写入 `config/pki/server.der`、`config/pki/server.key`；
5. 创建 `config/pki/trust-server`；可选把生成时的根 CA 放入；
6. 用 `toml_edit` 更新 `server.toml` 的 `[connections.opcua.security]` 路径，保留注释和其余配置；
7. 不自动重启；提示用户重新启动 Server 生效（无运行期文件监听重载）。

#### 运行时安全页

服务端 TUI 增加只读安全页：

- 当前证书主题、签发者、有效期、SAN、Application URI、指纹；
- 私钥是否存在、是否匹配；
- trust/rejected 目录路径和文件数量；
- 证书即将过期时在 overview 显示 warning；
- `R` 显式轮换叶子证书（二次确认，提示客户端会短暂断线）。

#### 被拒证书

- 读取 `rejected_dir` 的 DER 文件，展示 CN、指纹、签发者、有效期；
- 服务端始终把叶子证书写入 `trust_list`；找到签发 CA 时同时复制 CA（async-opcua 服务端仅按叶子指纹匹配，仅放 CA 不放行）；
- 写盘后提示需重启 Server 生效，无运行时热重载；重启后已信任项不再被 rejected 目录优先拒绝；
- 不自动信任、不删除原文件，保留审计线索。

### 3.3 客户端流程

Client TUI 增加“安全/证书”面板：

- 当前连接的策略、模式、证书路径、信任目录；
- 生成客户端自签名证书：CN、Application URI、DNS/IP SAN、有效期；
- 导入已有证书/私钥：DER/PEM，校验密钥匹配；
- 选择当前连接使用哪组证书，写回 `client.toml`；
- 查看服务端证书：连接前/连接后读取并展示主题、SAN、有效期、指纹；
- 导入服务端证书或签发 CA 到 `trust_list`；
- 证书变化后沿用 `SecurityFileWatcher`，提示重连。

客户端默认生成路径仍为 `config/pki/client.der` / `client.key`，不改变现有配置结构。

### 3.4 配置写回

不使用整份 TOML 重新序列化，避免丢注释和手写格式。新增 `toml_edit` 依赖，提供：

```rust
pub fn set_security_paths(
    config_path: &Path,
    connection_id: &str,
    certificate: Option<&Path>,
    private_key: Option<&Path>,
    trust_list: Option<&Path>,
) -> Result<()>;
```

约束：

- 只改指定 connection 的 `[connections.opcua.security]`；
- 保留未知字段、注释和数组顺序；
- 写前备份 `.bak`，写后重新加载并 `validate_config`；
- 失败不覆盖原文件；
- 生成文件路径相对仓库根目录，和现有配置保持一致。

### 3.5 安全边界

- 生成动作必须由用户显式触发，不能在 `load_config` 或 `from_config` 里隐式执行；
- 私钥不进入日志、项目文件、TUI 快照或错误信息；
- 覆盖已有私钥/证书必须二次确认；
- 轮换服务端叶子证书必须提示“客户端会短暂断线，需重新验证信任”；
- 证书生成失败时保留原配置和原文件；
- 不改变现有 `accept_all` 的“仅实验环境”语义，不在 UI 中默认勾选。

## 4. 文件级改动

| 路径 | 改动 |
| --- | --- |
| `crates/comm-opcua/Cargo.toml` | 启用 `open62541` 的 `x509` feature；按需增加 `toml_edit`（若配置写回放在 comm-config） |
| `crates/comm-opcua/src/security.rs` | 声明 `certificate` 子模块并 re-export 公共 API |
| `crates/comm-opcua/src/security/certificate.rs` | 新增证书生成、解析、校验、文件写入 |
| `crates/comm-opcua/src/security/import.rs` | 外部 CA 签发后的证书回填、备份与失败恢复（已实现） |
| `crates/comm-config/Cargo.toml` | 增加 `toml_edit`，用于安全路径写回 |
| `crates/comm-config/src/security_edit.rs` | 新增按 connection 修改 security 路径、校验、备份（已实现） |
| `crates/comm-opcua/src/security/precheck.rs` | 服务端启动预检结果模型与提示（已实现） |
| `crates/comm-opcua/src/security/trust.rs` | rejected 列表、签发 CA 查找与信任提升（已实现） |
| `crates/comm-opcua/src/security/rotate.rs` | 叶子证书轮换规划、CA 签发/自签名、备份与失败恢复（已实现） |
| `apps/opcua-server/src/main.rs` | `--init-security` 入口、配置写回与启动预检提示（已实现） |
| `apps/opcua-server-tui/src/precheck_ui.rs` / `security_panel.rs` | 启动预检页与运行时安全页（已实现，叠加在现有 TUI 帧上） |
| `apps/opcua-client-tui/src/security_panel.rs` | 客户端证书页：生成/导入/信任/写回 `client.toml`（已实现） |
| `apps/opcua-client-tui/src/` | 新增证书面板、生成/导入/信任动作，接线 `ClientSpec.security` |
| `crates/comm-tui/src/` | 如两端复用，提供证书信息 view model/面板渲染；否则先在各 TUI 内做薄封装 |
| `scripts/gen-dev-certs.sh` | 保留作为无 GUI/CI 的备用路径，文档标注与 UI 生成等价 |
| `docs/安全配置与多实例.md` | 增加应用内初始化、轮换、信任流程 |
| `README.md` | 首次运行说明改为“UI 初始化或脚本二选一” |

新增文件统一使用下划线 snake_case；公共调用只从目录模块 `security` 暴露，不直接引用 `security/certificate.rs`。

## 5. 分阶段实施

### P0 · 共享证书核心（1–2 天）

- `CertificateSpec` / `GeneratedCertificate` / `CertificateInfo`；
- `generate_self_signed`、`inspect`、`validate_for_endpoint`；
- 私钥权限、原子写、拒绝覆盖；
- 单测：SAN、URI、密钥匹配、过期校验、非法 CN/空 SAN。

### P1 · 服务端初始化（2–3 天）

- `opcua-server --init-security`；
- Server TUI 安全预检页；
- 生成/导入服务端证书，写回 `server.toml`；
- 启动失败提示带初始化命令；
- 集成测试：无证书启动失败，初始化后安全启动成功。

### P2 · 服务端信任与轮换（已完成大部分）

- 读取 `rejected_dir`，展示 CN/指纹/签发者/有效期（TUI 安全页 `S`）；
- 安全页按 `a` 用本地 CA 代签 CSR（输出 `<csr>.der`，请求方保留私钥），按 `i` 回填外部 CA 已签发的证书/私钥：校验有效期、Application URI、endpoint SAN、`CA:FALSE` 与密钥匹配，备份旧文件并写回 `certificate` / `private_key`；
- 提升信任时写入叶子证书并附带签发 CA（找不到 CA 时只写叶子），写盘后按“需重启 Server 生效”处理（无配置热重载）；
- 配置写回：CLI 初始化与 TUI 初始化/安全页 `c` 都通过 `toml_edit` 更新路径并留 `.bak`；
- 叶子证书轮换 UI：安全页按 `R`，二次确认后调用 `rotation::rotate_server_leaf`；有 `pki/ca/ca.der` + `ca.key` 时用现有 CA 签发（客户端信任链不变），否则自签名并提示需重新信任；旧证书/私钥备份，写盘失败自动恢复；
- 测试：配置写回保留注释/备份、rejected 列表与提升、预检通过/失败、自签名与 CA 签发轮换；C7 的 CA 轮换重连已由 `ca_signed_leaf_rotation_keeps_client_trust` 集成测试覆盖，真实 UaExpert 拒绝→信任→重连仍待手工验收。

### P3 · 客户端证书面板（已完成主体）

- 生成客户端证书：优先用本地 CA 签发，无 CA 时自签名；已有文件先备份；
- 导出客户端 CSR + 私钥，供外部 CA 签发（`e`）；
- 导入证书/私钥并校验有效期与密钥匹配；
- 当前连接使用哪组证书由 `client.toml` 路径决定，生成/导入后写回；
- `s` 通过 `GetEndpoints` 只读读取服务端证书并显示 CN/签发者/自签名/指纹，无需先建立安全通道；
- 信任服务端证书或签发 CA 到 `trust-client`，可直接信任刚读取的证书（`u`）或输入路径（`t`）；
- 测试：面板按键/生成/备份/配置写回、读取并信任服务端证书；真实 Server 连接与 CA 轮换重连由 `reconnect.rs` 集成测试覆盖。
- 多组证书：`certificate_groups` + `active_certificate_group`，证书页 `[` / `]` 切换并写回配置。

### P4 · 文档与回归（1 天）

- 更新 `README.md`、`docs/安全配置与多实例.md`、`docs/TUI-使用与测试.md`；
- 保留脚本路径并注明与 UI 生成的关系；
- `cargo test --workspace`、clippy、fmt（自动化回归已通过）；
- C7 自动化：`ca_signed_leaf_rotation_keeps_client_trust` 用本地 CA 签发客户端/服务端叶子，轮换服务端叶子后客户端仅信任根 CA 仍能自动重连读取；
- 安全链路联调自动化：`apps/opcua-server/tests/csr_approval.rs::approved_csr_lets_server_start_and_secure_client_connect` 走真实二进制：`--init-ca` → `--csr server` → 投递 `csr-inbox` → `--approve-csrs` 自动回填 → 启动安全 Server → 独立客户端用 Basic256Sha256/SignAndEncrypt + 用户会话完成浏览/读取/写入；
- UaExpert 手工验证：服务端证书、客户端证书、证书组切换、信任链与轮换后重连（待用户侧执行）。

## 6. 验收标准

| 编号 | 场景 | 期望 |
| --- | --- | --- |
| C1 | 服务端无证书启动安全模式 | 启动失败，提示可执行 `--init-security`，不自动生成 |
| C2 | 生成服务端自签名证书 | SAN 含 endpoint host、127.0.0.1、Application URI；安全模式启动成功 |
| C3 | 生成客户端证书并被服务端信任 | 客户端连接成功，读写/订阅正常 |
| C4 | 证书与私钥不匹配 | 初始化/启动前明确报错，不写配置 |
| C5 | 证书信息展示 | 主题、签发者、有效期、SAN、URI、SHA-256 指纹正确 |
| C6 | 服务端拒绝客户端证书 | rejected 目录出现证书；提升签发 CA 后重连成功 |
| C7 | 服务端轮换叶子证书 | 根 CA 信任不变，客户端短暂断线后自动重连 |
| C8 | 已有证书被覆盖 | 默认拒绝，必须显式确认；原文件可恢复 |
| C9 | 旧配置/旧脚本路径 | 不配置新字段时行为不变，`gen-dev-certs.sh` 仍可用 |
| C10 | 私钥泄露检查 | 日志、错误、项目文件、TUI 快照中不出现私钥内容 |

## 7. 风险与待确认

1. **自签名 vs CSR/CA**：本地 CA、CSR 导出、代签与目录式自动审批（`--approve-csrs`，仅本地 CA）已实现；外部 CA 的审批/签发仍由外部系统完成，不对接外部协议。
2. **SAN 覆盖范围**：`0.0.0.0` 监听时不能自动猜网卡地址，初始化 UI 必须让用户选择实际 IP；否则 UaExpert 会报主机名不匹配。
3. **信任对象**：现有文档要求信任目录放根 CA；自签名证书场景需要明确“信任叶子”还是“先建本地 CA 再签叶子”，实施前先定一个默认策略。
4. **服务端热重载**：重建 UA_Server 会短暂断开会话；轮换操作必须二次确认，不能在保存配置时静默触发。
5. **私钥保护**：本期只做文件权限，不做密码加密/系统钥匙串；如果交付环境有更高要求，需要单独设计。
6. **UI 入口**：服务端先做 CLI + TUI 预检，客户端再做完整面板；不建议一开始同时铺开两端 UI。

## 8. 建议的首个可交付切片

先做 P0 + P1：

- 共享证书生成/校验核心；
- `opcua-server --init-security`；
- 服务端启动前预检与错误提示；
- 生成的证书能启动现有安全 Server，UaExpert 能正常连接。

这一刀不碰客户端 UI，也不改变现有脚本和配置兼容性，风险最低；验证通过后再做客户端证书面板和服务端 rejected/轮换。
