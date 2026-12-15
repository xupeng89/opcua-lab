# Structure DataType 按字段读写（客户端 RMW）设计

日期：2026-12-15

## 意图与原因

`[[struct_types]]`（v1）支持自定义 Structure DataType 的标量字段与整值 JSON 读写，但
`docs/点位配置说明.md` §3.1.3 与 `docs/成熟度与演进路线.md` P1-6 把「不支持按字段单独读写（只能整值）」
列为缺口：TUI 里改一个字段必须重新输入整段 JSON，客户端也没有按字段读写的 API。

本轮只补「按字段读写」，不改字段类型范围。选定方案 B：服务端保持整值 ExtensionObject 不变，
在客户端做字段级读（读整值取字段）与写（读整值 → 改单字段 → 整值写回）。

## 目标

- 客户端 API（`comm_opcua::client`，`structure.rs` 实现，`client` re-export）：
  - `read_struct_field(client, node_id, field) -> Result<String>`：解析该节点自定义结构 schema，
    读整值并解码 JSON，取指定字段返回展示文本（boolean `true/false`、数值文本、字符串原文）；
    节点不是自定义结构、字段不存在时明确报错。
  - `prepare_struct_field_write(client, node_id, field, input) -> Result<PreparedWrite>`：
    校验用户写权限（UserAccessLevel 写位）、ValueRank = -1、DataType 为自定义结构；读当前整值解码为
    JSON 对象；按字段类型解析 `input`；只替换该字段、其余字段原样保留；重新编码为整值
    `ExtensionObject` 并返回 `PreparedWrite`（可照常走 `write_prepared` 与重连写入队列）。
  - 字段文本解析规则：boolean 接受 `true`/`false`（大小写不敏感）；int32/int64 十进制整数并做范围检查；
    double 接受有限数字；string 原文原样（不剥引号）。
- TUI（`comm_tui`）：
  - 选中结构点位（`metadata.struct_schema` 非空）按 `w`：先打开字段选择面板，首行 `* whole value (JSON)`
    保留原整值写入流程，之后每行一个字段 `字段名 = 当前值`（当前值取自 `app.values` 的 JSON 文本，
    缺失时显示 `-`）；
  - `↑/↓` 选择、`Enter` 进入输入：整值行走原 `InputMode::Write`；字段行进入新的
    `InputMode::StructField { field, text }`，输入框预填当前字段值，`Esc` 取消；
  - `Enter` 后进入现有二次确认（`y` 提交），提交产生 `Command::WriteStructField`，
    runtime 调 `prepare_struct_field_write` + `write_prepared`，失败分类、重连写入队列、
    日志格式 `Write <点位>.<字段> requested: <值>` 与整值写入一致；面板里按 `Esc` 关闭。
- 文档：更新 `docs/点位配置说明.md` §3.1.3 的「不支持按字段单独读写」与 `docs/成熟度与演进路线.md`
  P1-6 条目。

## 非目标

- 不扩字段类型：仍只有 boolean/int32/int64/double/string；不做嵌套结构、数组字段、Optional/Union。
- 服务端不改地址空间：不暴露字段子节点（方案 A），节点仍只有整值 ExtensionObject。
- 不做结构点位历史、`limits`、`simulation`、Methods 目标等（仍属后续条目）。
- 不做原子/CAS：OPC UA 写值是整值覆盖，按字段写是读-改-写，并发写入同一结构点时后写覆盖先写；
  文档与代码注释明确说明，不做隐藏重试（避免重复写）。

## 约束

- 零新依赖：字段解析与校验沿用 `structure.rs` 现有 JSON/二进制编解码与 `serde_json`；
  权限/元数据读取复用 `read_user_access_level` / `read_value_rank` / `read_data_type` / `read_struct_schema`。
- 写入结果必须与整值写入走同一 `PreparedWrite` 类型，保持重连队列可重放语义与失败分类不变。
- 错误信息面向可操作：字段不存在时列出可选字段；字段类型不符时说明期望类型。

## 曾考虑的方案

1. **服务端字段子节点（A）**：结构点下挂每个字段的 Variable 子节点，与父结构值双向同步。
   UaExpert 等标准客户端能直接按字段浏览读写，但服务端要维护两套状态，授权/历史/订阅/写入队列
   全部要适配，工作量和风险最大；且仓库已有 `data_type = "struct"` 语法糖做「展开为子点位」。
2. **客户端按字段 RMW（B，选定）**：服务端和协议不变，只加字段级读与读-改-写写；改动集中在
   `client/structure.rs`、`comm-tui` 写入入口与提示，风险最小，TUI 立刻可用。
3. **A + B（C）**：成本最高，留到确实需要标准客户端按字段浏览时再做。

## 实现取舍（我的决定，供检查）

- `structure.rs` 增加 `parse_field_input(kind, text) -> Result<Value>`、`field_text(kind, &Value) -> String`、
  `decode_struct_object(variant, schema) -> Result<Map>` 三个内部辅助，读/写/编解码共用一份字段逻辑。
- `prepare_struct_field_write` 内部重新读取 schema（与 `prepare_typed_write` 一致，不依赖调用方缓存）；
  TUI 用元数据里的 schema 只做面板展示，真正校验在客户端 API 里完成。
- `PendingWrite` 增加 `field: Option<String>`，同时覆盖整值与按字段两种写入；`Command` 新增
  `WriteStructField(String, ua::NodeId, String, String)`（点位名、NodeId、字段、值），不改已有 `Write` 变体。
- TUI 面板为模态：打开时键盘事件不落到节点树；`Esc` 关闭并清状态；非结构点位 `w` 行为不变。
- 测试分层：
  - `comm-opcua` 单测：字段文本解析/格式化（大小写布尔、int32/int64 范围、非有限 double、字符串原样）、
    未知字段错误信息、JSON 解码取字段；
  - 集成测试（真实 Server）：结构点位按字段写后整值读回只有该字段变化，其余字段保留；
    只读点位拒绝；非结构节点拒绝；错误类型字段拒绝且不产生写入；
  - `comm-tui` 输入层测试：结构点位 `w` 开面板、首行整值走旧流程、字段行进入 `StructField`
    输入并预填、`y` 产出 `Command::WriteStructField`、`Esc` 取消；
  - 回归：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、
    `cargo test --workspace`。
