# CSR 审批队列自动化（目录式）设计

日期：2026-12-15

## 意图与原因

`docs/certificate_management_plan.md` 里"尚未完成"第 1 条：外部 CA 侧的 CSR 审批自动化。
外部 CA 的审批本身在仓库外，改不了；但本地 CA 场景下"导出 CSR → 等人审批 → 手工 `--sign-csr` → 手工 `--import-cert`"中间的等待与审批环节仍是人手敲命令。本次把这一段做成目录驱动的自动审批：CSR 丢进收件目录，由审批命令自动校验身份、签发、落盘、审计，本机连接能识别时顺带回填。

只做本地 CA 的审批队列；外部 CA 协议（EST/ACME/CMP）不碰，也不引新依赖。

## 目标

- 收件目录 `pki/csr-inbox/` 投递 `.csr`（PEM 或 DER），`opcua-server --approve-csrs` 一次性处理全部，`--approve-csrs --watch` 常驻轮询新文件（默认 2s，`--interval <秒>` 可调）。
- 审批规则（全部通过才签发）：
  1. CSR 可解析且自签名验证通过；
  2. **身份绑定**：CSR 的 SAN 必须包含配置里已登记连接的 `application_uri`。匹配顺序：文件 stem 等于连接 `id` 时用该连接；否则按 `application_uri` 在配置中唯一匹配；都匹配不到或匹配到多条 → 拒绝；
  3. 期望连接不是通配 endpoint 时，CSR 的 DNS/IP SAN 必须能覆盖该 endpoint 主机；
  4. CSR 不得请求 `basicConstraints CA:TRUE`；
  5. 公钥强度下限：RSA ≥ 2048 位，EC ≥ P-256；
  6. 目标证书 `pki/csr-issued/<stem>.der` 已存在且未过期时拒绝，除非带 `--force`。
- 通过：用本地 CA（`pki/ca`）按配置推导的 `CertificateSpec` 签发（扩展由 CA 侧决定，忽略 CSR 里的扩展请求），输出 `pki/csr-issued/<stem>.der`，CSR 原件移到 `pki/csr-processed/<stem>.csr`。
- 拒绝：CSR 移到 `pki/csr-rejected/<stem>.csr`，同目录写 `<stem>.reason`（一行原因）。
- 审计日志 `pki/csr-audit.log` 追加一行/次：Unix 时间戳、动作（`ISSUED` / `REJECTED`）、stem、CN、ApplicationURI、SHA256 指纹（签发后）、原因。
- 回填：匹配到的连接是本机 Server 连接且 `pki/<stem>.key` 存在时，签发后直接走现有 `import_signed_certificate` 回填到配置的 `certificate`/`private_key` 路径并写回配置（含备份）；否则只输出签发结果，由请求方取走证书或自行 `--import-cert`。
- 目录/日志/回填码均在 `pki` 下，路径与现有 `--init-ca` / `--import-cert` 一致。

## 非目标

- 不实现 EST / ACME / CMP 等外部 CA 协议，不引 HTTP 依赖。
- 不加 TUI 入口（Server TUI 安全页后续可展示收件数量）。
- 不替代现有 `--csr` / `--sign-csr` / `--import-cert` 单次命令。
- 不自动续期/轮换已有证书（轮换仍走 `R` / CA 轮换流程）。

## 约束

- 只在校验所需范围内用现有依赖：CSR 解析与验签用 `x509-parser` 0.18 的 `X509CertificationRequest`（已有 `verify` feature，无新依赖）；签发复用 `security::ca::sign_csr` 与 openssl 调用层。
- 默认拒绝一切没有登记身份的 CSR；CA 私钥只在本地 CA 签发路径里使用，不进日志。
- 写盘保持现有风格：原子写、既有文件不覆盖（除显式 `--force`）、`0600` 私钥。

## 曾考虑的方案

1. **目录式审批队列（本地 CA 自动审批）** —— 选定。零新依赖，能真正自动完成"审批 → 签发 → 回填"，校验规则可以落到测试里。
2. EST（RFC 7030）客户端对接外部 CA —— 需要新增 HTTP/TLS 依赖，且外部 CA 必须支持 EST；本仓库骨架不支撑，先不做。
3. 只做回程 watcher（自动拾取外部 CA 输出目录的证书） —— 改动最小，但审批动作仍在外部，不解决本条问题，可作为以后的小补充。

## 实现取舍（我的决定，供检查）

- 身份登记表由 `apps/opcua-server` 从 `server.toml` 的 OPC UA 连接（Server 角色）提取后传给 `comm-opcua`，`approval` 模块只接收 `Identity { id, application_uri, endpoint }` 列表，不直接读配置。Client 角色连接的 CSR 由客户端自己的 CA 或手工签发，不在本命令内。
- `--approve-csrs` 一次处理收件目录里全部 `.csr`（按文件名排序），单条失败不影响其余；只要配置/CA 可用就退出码 0，拒绝信息打在 stdout 与审计日志，便于脚本或 systemd 常驻。
- `--watch` 只是循环调用同一次处理（每轮重新读 `pki/ca`，便于 CA 轮换后生效），不引入 notify 之类的依赖。
- 新增 `crates/comm-opcua/src/security/approval.rs`，从 `security` 模块 re-export；CLI 参数解析与目录打印在 `apps/opcua-server/src/main.rs`；`--approve-csrs` 与 `--csr`/`--sign-csr`/`--import-cert`/`--list-rejected`/`--trust`/`--check-security` 互斥。
- 测试：`approval.rs` 单测覆盖签发成功、各拒绝原因（身份未登记、URI 不匹配、CA 请求、弱密钥、未过期证书重复、损坏 CSR）、审计日志与目录移动、`--force` 覆盖；CLI 参数解析测试；端到端用 `create_local_ca` + `generate_csr` + 收件目录跑通签发并检查 issuer。
