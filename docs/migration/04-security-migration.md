# 04 · 安全迁移（async-opcua 0.20.1 + Tokio）

- 日期：2026-12-23
- 范围：`crates/comm-opcua/src/security.rs`、`security/**`、`server/auth.rs`、`server/lifecycle.rs`、`client/handle.rs`
- 验证证据：`cargo test -p comm-opcua --offline --lib`（87 passed，其中 `security::*` 全部通过）与 `crates/comm-opcua/tests/security_username.rs`（3 passed：Basic256Sha256 + SignAndEncrypt 用户名认证、多角色节点级读写/订阅权限、安全端点匿名会话显式开关）。

## 1. 迁移结论

- 安全策略、模式、证书解析、密钥匹配、X.509 摘要/SAN/有效期检查均改为 **async-opcua 0.20.1 纯 Rust 加密栈 + x509-parser**，不再调用 open62541 C API，也不需要 mbedTLS/CMake。
- T13 对齐：服务端信任提升（`--trust` / TUI 安全页）始终写叶子证书，找到签发 CA 时额外写 CA；`PkiLayout` 在临时目录中跳过已信任的 rejected 项；安全页/脚本明确需重启 Server；`apps/opcua-server/tests/security_rotation.rs` 覆盖信任提升 → `--check-security` → 安全连接 → 轮换 → 重启连接 → 恢复证书/私钥/信任目录 → 预检与连接恢复。
- 保留原有配置字段和运维工具（证书生成、CA 签发、CSR、导入、审批、轮换、预检、信任/拒绝目录）。
- 端到端已验证：`Basic256Sha256` + `SignAndEncrypt` 双端证书、双向信任目录、用户名密码登录成功、错误密码被拒；多角色 `viewer`/`writer` 节点级读写与监控项权限限制已验证（viewer 可读 `temp`、不可写 `temp`、读/订阅 `secret` 被拒且 store 不变；writer 可读写）；安全端点匿名会话默认被拒，`allow_none_sessions=true` 可建立会话但角色权限为空（匿名读写均 `BadUserAccessDenied`）。

## 2. 支持矩阵

| 能力 | 状态 | 实现/说明 |
| --- | --- | --- |
| SecurityPolicy::None | 已验证 | 仅 `security_mode = None` 允许；`allow_none_sessions=false`（默认）时仅用于发现，不能建立读写会话 |
| Basic256Sha256（Sign / SignAndEncrypt） | 已验证 | 服务端 `ServerEndpoint` + 证书/私钥；客户端 `ClientBuilder` + `FileTrustValidator`；端到端测试通过 |
| Aes128_Sha256_RsaOaep / Aes256_Sha256_RsaPss | 已接入枚举/映射 | `SecurityPolicy::{to_ua, uri, parse}` 支持；本轮未单独跑端到端测试（上游 0.20.1 实现存在） |
| 已废弃 Basic128Rsa15 / Basic256 | 明确拒绝 | `SecurityPolicy::parse` 返回错误并提示改用 Basic256Sha256 |
| 服务端证书/私钥 | 已验证 | `PkiLayout::prepare` 读取配置证书（DER/PEM 规范化为 DER）与私钥写入临时 PKI 目录 `own/cert.der`、`private/private.pem` |
| 客户端证书/私钥 | 已验证 | `ClientHandle::connect` 在配置了 cert+key 时传入 `ClientBuilder`；安全端点测试通过 |
| 信任目录（trust_list） | 已验证 | 按 async-opcua `CertificateStore::cert_file_name` 规范文件名复制到 PKI `trusted/`；服务端按叶子指纹匹配，仅信任 CA 不能放行客户端，因此 `--trust` / TUI 提升时同时写入叶子证书与签发 CA；客户端 `FileTrustValidator` 校验信任、rejected 优先、有效期、hostname、Application URI |
| rejected 目录 | 已验证 | `FileTrustValidator` 校验失败写规范名 DER；配置校验要求与 trust_list 同时配置且不能嵌套；`PkiLayout` 将 rejected 导入临时目录时跳过已进入信任集合的同一张证书，避免已提升证书仍被 rejected 优先拒绝（原 rejected 文件保留作审计） |
| 用户名/密码 + 多用户角色 | 已验证 | `LabAuthManager` 实现 `AuthManager`；`authenticate_username_identity_token` 校验 endpoint 启用用户与密码；`effective_user_access_level` 按 `role`、`read_roles`/`write_roles` 返回节点级 AccessLevel；`admin` 全权限 |
| 匿名访问 | 已验证 | None 端点默认允许匿名；安全端点默认不声明 `ANONYMOUS`，`allow_none_sessions=true` 时安全端点显式声明 `ANONYMOUS`（仅调试用），匿名会话连接成功但因 `effective_user_access_level` 对匿名令牌返回空权限，点位读/写/监控项均被拒 |
| 证书生成/自签名/CA/CSR/审批/轮换/预检 | 已验证 | 保留原 API；密钥匹配 `validate_key_pair` 改用 `opcua::crypto::PrivateKey::sign_sha256` + 公钥验签，签名缓冲区按证书 RSA 公钥位数计算（修复了 2048 位密钥配 512 字节缓冲区导致的 panic） |
| CRL（crl_list） | 未启用/不生效 | 配置字段与 `trust_crls()` 读取保留，但 async-opcua 0.20.1 未提供 CRL 校验注入点；服务端/客户端不会因 CRL 拒绝证书 |
| CA 链完整校验 | 部分支持（运营流程已适配） | 客户端 `FileTrustValidator` 通过 `certificate_trusted_in_dir` 做签名/签发链校验；服务端 async-opcua 0.20.1 没有 `certificate_validator` 注入点，仅按 PKI `trusted/` 目录规范文件名匹配叶子证书。服务端信任提升工具已改为同时写入客户端叶子与签发 CA，解决“仅放 CA 不放行”问题；`gen-dev-certs.sh` 也把 `client.der` 复制进 `trust-server/` |
| OCSP / 自动续期 / 自动轮换 | 不支持 | 需外部运维脚本/手工流程；`rotate-server-cert.sh` 与 TUI 安全页写盘后均明确提示需重启 Server，不会自动热加载服务端已有监听 |
| 热重载证书 | 已明确边界 | `SecurityFileWatcher` 保留客户端文件变化检测（供上层断开重连用）；服务端不提供运行时热替换，重启期间客户端会话/订阅中断并由客户端重连恢复 |

## 3. 配置与 PKI 布局

配置模型保持兼容：`security = { certificate, private_key, certificate_groups, active_certificate_group, trust_list, crl_list, rejected_dir, accept_all, username, password, users, allow_none_sessions }`。

- `SecuritySettings::from_config` 校验：
  - policy=None ⇒ mode=None，否则报错；
  - policy≠None ⇒ mode≠None；
  - 安全策略必须配置证书/私钥或至少一组 `certificate_groups`；
  - `username/password` 必须成对，且不能与 `users` 同时配置；
  - `users` 仅允许在非 None 策略下使用（不支持明文令牌）；
  - 兼容单用户配置：`username/password` 转为 `admin` 角色的 `users` 条目；
  - `validate_server_security` 要求安全策略下至少一个用户，并校验 rejected 与 trust_list 关系。
- 运行期 `PkiLayout::prepare` 为每次 Server/Client 构建生成独立临时目录（含 `own/`、`private/`、`trusted/`、`rejected/`），退出时 `Drop` 清理；`trust_list`/`rejected_dir` 内容按规范文件名导入。这是为了适配 async-opcua `FileTrustValidator`/`CertificateStore` 的文件命名约定，不修改用户原目录。

## 4. 服务端认证与授权链路

1. `start_server_instance` 从 `SecuritySettings` 构造 `Arc<LabAuthManager>`，传入 `ServerBuilder::with_authenticator`。
2. 用户名列表决定 endpoint 的 `user_token_ids`；None 策略或 `allow_none_sessions=true` 时追加 `"ANONYMOUS"`。
3. `populate_address_space` 对每个点位调用 `auth.register_point(node_id, point)`，把点位 `read_roles` / `write_roles` 注册进策略表。
4. 会话建立时由 `authenticate_username_identity_token` 校验密码；读/写时由 async-opcua 结合 `effective_user_access_level` 计算用户对该节点的有效权限（只读点、角色不允许读写会被拒绝，返回 Bad 状态）。
5. 读取校验在 `LabNodeManagerImpl::read_values` 执行：对点位绑定与诊断节点的 Value 属性先调用 `AuthManager::effective_user_access_level`，无 `CURRENT_READ` 返回 `BadUserAccessDenied`（不返回原值）；非 Value 属性回落到 `AddressSpace::read` 做标准属性可见性校验；订阅监控项初始读复用同一路径，未授权点位创建立即失败。此前的实现直接返回 PointStore/诊断值、绕过了读权限校验，本轮已修复并加测试。
6. 写入校验仍在 `LabNodeManagerImpl::write` 执行：`AddressSpace::validate_node_write`（AccessLevel/UserAccessLevel/DataType）→ Value 属性检查 → `validate_variant_for_data_type` → `PointStore::write_external` → 写入成功才推送订阅通知并递增 `server_external_writes`；失败递增 `server_write_rejects`。

## 5. 验证记录

| 命令 | 结果 |
| --- | --- |
| `cargo test -p comm-opcua --offline --lib` | 87 passed / 0 failed（包含 safety/certificate/ca/trust/approval/rotate/precheck/initialize/import/rejected 等测试） |
| `cargo test -p comm-opcua --offline --test security_username -- --nocapture` | 3 passed：① 自签名双端证书 + 双向 trust_list + Basic256Sha256/SignAndEncrypt 连接、读 20.5、写 63.5、共享 PointStore 更新、错误密码连接返回 Err；② 多用户 `viewer`/`writer` 角色 + 点位 `read_roles`/`write_roles`，viewer 可读 `temp` 但读/订阅 `secret` 被拒、写 `temp` 被拒且 store 不变，writer 可读写 `temp` 并读 `secret` 99.5；③ 安全端点默认拒绝匿名，`allow_none_sessions=true` 匿名可连接但读/写均 `BadUserAccessDenied` 且 store 不变 |
| `cargo test -p comm-opcua --offline --test async_server_client` | 1 passed：None 端点读写、只读拒绝、元数据属性、订阅推送、诊断计数、关闭 |
| `cargo test -p opcua-server --offline --test security_rotation -- --nocapture` | 1 passed（T13）：`--trust` 写入叶子 + CA 且保留 rejected 原文件 → `--check-security` 通过 → 安全客户端读点位 → CA 签发轮换服务端叶子 → 重启后凭 CA 信任重连 → 恢复旧证书/私钥与信任目录 → `--check-security` 通过并再次重连 |
| `cargo test --workspace --offline` | 全部通过（详见 07-test-report.md） |

## 6. 明确限制与后续

- CRL/OCSP 未生效：`crl_list` 目前仅为兼容读取路径，生产若需要吊销必须由外部网关/代理或未来上游能力补齐。
- 服务端 CA 链校验限制如上；客户端侧 `FileTrustValidator` 已覆盖证书链、有效期、hostname、Application URI。
- 服务端证书热加载/热轮换未实现，需要重启 Server 实例；轮换工具与审批工作流继续保留，且提示文案已统一为需重启 Server（T13）。
- 服务端 CA 链限制通过运营工具适配：`--trust` / TUI 安全页同时写入叶子证书与 CA；若外部客户端手工只放 CA 进 `trust-server/` 仍会被拒。
- 安全测试除自签名证书 + 双向 trust_list、单管理员/多角色/匿名端点用例外，T13 已增加 CA 签发叶子端到端安全会话、轮换与备份恢复用例；匿名安全端点仍有独立端到端用例覆盖（`security_username.rs`）。
