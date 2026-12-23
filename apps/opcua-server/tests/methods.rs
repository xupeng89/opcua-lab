//! Methods 端到端：真实 opcua-server + None 通道多用户登录。
//!
//! 覆盖参数校验、写点位、输出参数、角色拒绝与审计行；不依赖证书，
//! 通过 `allow_none_sessions = true` 打开本地调试用的 None 会话。

mod common;

use anyhow::{Context, Result, bail};
use comm_opcua::{
    client::{
        ClientHandle, MethodCallError, MethodCallFailure, NodeClass, browse_tree, call_method,
        read_method_arguments,
    },
    client::{connect_checked, resolve_namespace},
    security::SecuritySettings,
};
use common::{TempConfig, free_port, prepare_secure_config};
use open62541::ua;
use std::{
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, time::timeout};

const NAMESPACE_URI: &str = "urn:dtsp:opcua:lab";
const WAIT_TIMEOUT: Duration = Duration::from_secs(15);
const CALL_TIMEOUT: Duration = Duration::from_secs(3);

const POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Counter"
parent = "Process"
browse_name = "Counter"
display_name = "Counter"
data_type = "int64"
initial_value = 0
access = "read_write"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"

[points.limits]
min = 0.0
max = 100.0

[[methods]]
id = "ResetCounter"
display_name = "Reset Counter"
parent = "Process"
role = "operator"
target = "Counter"
value = 0
output_args = [{ name = "Current", type = "int64" }]
idempotent = true

[[methods]]
id = "SetCounter"
display_name = "Set Counter"
parent = "Process"
role = "operator"
target = "Counter"
input_args = [{ name = "Value", type = "uint32" }]
output_args = [{ name = "Current", type = "uint32" }]

[[methods]]
id = "SetTemperature"
display_name = "Set Temperature"
parent = "Process"
role = "operator"
target = "Temperature"
input_args = [{ name = "Value", type = "double" }]
output_args = [{ name = "Current", type = "double" }]
"#;

struct TestServer {
    child: Child,
    _config: TempConfig,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_capture(cwd: &std::path::Path) -> Result<(Child, mpsc::UnboundedReceiver<String>)> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_opcua-server"))
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("启动 opcua-server 失败")?;
    let stdout = child.stdout.take().context("读取 Server stdout 失败")?;
    let stderr = child.stderr.take().context("读取 Server stderr 失败")?;
    let (tx, rx) = mpsc::unbounded_channel();

    for reader in [
        Box::new(stdout) as Box<dyn std::io::Read + Send>,
        Box::new(stderr),
    ] {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(reader).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
    }

    Ok((child, rx))
}

async fn wait_connectable(endpoint: &str, security: &SecuritySettings) -> Result<ClientHandle> {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        match connect_checked(endpoint, Duration::from_secs(2), security).await {
            Ok(client) => return Ok(client),
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("server 在 {WAIT_TIMEOUT:?} 内未可连接"));
            }
        }
    }
}

async fn wait_audit(logs: &mut mpsc::UnboundedReceiver<String>, expected: &str) -> Result<String> {
    let mut seen = Vec::new();
    let result = timeout(Duration::from_secs(5), async {
        while let Some(line) = logs.recv().await {
            seen.push(line.clone());
            if line.contains("[MethodAudit]") && line.contains(expected) {
                return Ok(line);
            }
        }
        bail!("服务端日志通道关闭")
    })
    .await;

    match result {
        Ok(result) => result,
        Err(_) => bail!("等待审计日志超时，已看到: {}", seen.join(" | ")),
    }
}

#[tokio::test]
async fn methods_call_write_point_and_return_output() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let (config, settings) = prepare_secure_config(
        port,
        &[
            ("operator", "secret", "operator"),
            ("viewer", "secret", "viewer"),
        ],
        POINTS,
    )?;
    let (child, mut logs) = spawn_capture(config.dir())?;
    let _server = TestServer {
        child,
        _config: config,
    };
    let client = wait_connectable(&endpoint, &settings[0]).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;

    // 方法节点作为 Process 的 METHOD 子节点可见。
    let tree = browse_tree(&client, ua::NodeId::numeric(0, 85), ns, 10).await?;
    let process = tree
        .iter()
        .find(|node| node.browse_name.ends_with("Process"))
        .context("未发现 Process 对象")?;
    assert!(
        process
            .children
            .iter()
            .any(|node| node.node_class == NodeClass::Method
                && node.browse_name.ends_with("ResetCounter")),
        "Process 下应发现 ResetCounter 方法节点"
    );

    let process_id = ua::NodeId::string(ns, "Process");
    let reset = ua::NodeId::string(ns, "ResetCounter");
    let set = ua::NodeId::string(ns, "SetCounter");

    let reset_arguments = read_method_arguments(&client, &reset).await?;
    assert!(reset_arguments.is_empty(), "ResetCounter 无输入参数");
    let set_arguments = read_method_arguments(&client, &set).await?;
    assert_eq!(set_arguments.len(), 1);
    assert_eq!(set_arguments[0].name, "Value");
    assert_eq!(set_arguments[0].data_type, ua::NodeId::ns0(7));
    assert_eq!(set_arguments[0].value_rank, -1);

    let outputs = match call_method(&client, &process_id, &reset, &[], CALL_TIMEOUT).await {
        Ok(outputs) => outputs,
        Err(error) => {
            while let Ok(line) = logs.try_recv() {
                eprintln!("SERVER: {line}");
            }
            return Err(error).context("ResetCounter 调用失败");
        }
    };
    assert_eq!(outputs.len(), 1);
    assert_eq!(
        outputs[0]
            .to_scalar::<ua::Int64>()
            .map(|value| value.value()),
        Some(0)
    );

    let outputs = call_method(
        &client,
        &process_id,
        &set,
        &[ua::Variant::scalar(ua::UInt32::new(42))],
        CALL_TIMEOUT,
    )
    .await
    .context("SetCounter 调用失败")?;
    assert_eq!(
        outputs[0]
            .to_scalar::<ua::UInt32>()
            .map(|value| value.value()),
        Some(42)
    );

    let counter = ua::NodeId::string(ns, "Counter");
    let value = client.read_value(&counter).await?;
    assert_eq!(
        value
            .value()
            .and_then(|value| value.to_scalar::<ua::Int64>())
            .map(|value| value.value()),
        Some(42),
        "方法写入应落到 PointStore"
    );

    let accepted = wait_audit(&mut logs, "method=SetCounter").await?;
    assert!(accepted.contains("user=operator"), "{accepted}");
    assert!(accepted.contains("role=operator"), "{accepted}");
    assert!(accepted.contains("result=accepted"), "{accepted}");
    assert!(accepted.contains("args=42"), "{accepted}");

    Ok(())
}

#[tokio::test]
async fn methods_reject_bad_arguments_and_viewer_role() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let (config, settings) = prepare_secure_config(
        port,
        &[
            ("operator", "secret", "operator"),
            ("viewer", "secret", "viewer"),
        ],
        POINTS,
    )?;
    let (child, mut logs) = spawn_capture(config.dir())?;
    let _server = TestServer {
        child,
        _config: config,
    };

    let operator = wait_connectable(&endpoint, &settings[0]).await?;
    let ns = resolve_namespace(&operator, NAMESPACE_URI).await?;
    let process_id = ua::NodeId::string(ns, "Process");
    let set = ua::NodeId::string(ns, "SetCounter");

    let missing = call_method(&operator, &process_id, &set, &[], CALL_TIMEOUT)
        .await
        .expect_err("缺参数应被拒绝");
    assert!(matches!(
        missing,
        MethodCallError::Rejected {
            failure: MethodCallFailure::ArgumentsMissing,
            ..
        }
    ));

    let wrong_type = call_method(
        &operator,
        &process_id,
        &set,
        &[ua::Variant::scalar(ua::Double::new(1.5))],
        CALL_TIMEOUT,
    )
    .await
    .expect_err("类型不符应被拒绝");
    assert!(matches!(
        wrong_type,
        MethodCallError::Rejected {
            failure: MethodCallFailure::TypeMismatch,
            ..
        }
    ));

    let viewer = wait_connectable(&endpoint, &settings[1]).await?;
    let reset = ua::NodeId::string(ns, "ResetCounter");
    let denied = call_method(&viewer, &process_id, &reset, &[], CALL_TIMEOUT)
        .await
        .expect_err("viewer 不应能调用 operator 方法");
    assert!(matches!(
        denied,
        MethodCallError::Rejected {
            failure: MethodCallFailure::AccessDenied,
            ..
        }
    ));

    let rejected = wait_audit(&mut logs, "method=ResetCounter").await?;
    assert!(rejected.contains("user=viewer"), "{rejected}");
    assert!(rejected.contains("role=viewer"), "{rejected}");
    assert!(rejected.contains("result=rejected"), "{rejected}");
    assert!(rejected.contains("BadUserAccessDenied"), "{rejected}");

    Ok(())
}

async fn wait_log(logs: &mut mpsc::UnboundedReceiver<String>, expected: &str) -> Result<String> {
    let mut seen = Vec::new();
    let result = timeout(Duration::from_secs(10), async {
        while let Some(line) = logs.recv().await {
            seen.push(line.clone());
            if line.contains(expected) {
                return Ok(line);
            }
        }
        bail!("服务端日志通道关闭")
    })
    .await;

    match result {
        Ok(result) => result,
        Err(_) => bail!("等待日志超时，已看到: {}", seen.join(" | ")),
    }
}

/// Methods 配置变更随点位热重载增量生效：新增/修改/删除方法无需重建 Server，
/// 已有客户端会话与订阅保持。
#[tokio::test]
async fn methods_change_hot_reloads_without_process_restart() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let (config, settings) =
        prepare_secure_config(port, &[("operator", "secret", "operator")], POINTS)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (child, mut logs) = spawn_capture(config.dir())?;
    let mut server = TestServer {
        child,
        _config: config,
    };

    let client = wait_connectable(&endpoint, &settings[0]).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let process = ua::NodeId::string(ns, "Process");
    let reset_all = ua::NodeId::string(ns, "ResetAll");
    let counter = ua::NodeId::string(ns, "Counter");

    // 1) 新增方法：增量应用，不重启 Server、不重建会话。
    let method_config = |value: i64| {
        format!(
            r#"
[[methods]]
id = "ResetAll"
display_name = "Reset All"
parent = "Process"
role = "operator"
target = "Counter"
value = {value}
output_args = [{{ name = "Current", type = "int64" }}]
idempotent = true
"#
        )
    };
    std::fs::write(&points_file, format!("{POINTS}\n{}", method_config(7)))?;

    let reloaded = wait_log(&mut logs, "点位配置已增量应用").await?;
    assert!(reloaded.contains("点位配置已增量应用"), "{reloaded}");
    assert!(
        server.child.try_wait()?.is_none(),
        "热重载不应退出 Server 进程"
    );

    let outputs = call_method(&client, &process, &reset_all, &[], CALL_TIMEOUT)
        .await
        .context("重载后新增的 ResetAll 应可调用")?;
    assert_eq!(
        outputs[0]
            .to_scalar::<ua::Int64>()
            .map(|value| value.value()),
        Some(7)
    );
    let value = client.read_value(&counter).await?;
    assert_eq!(
        value
            .value()
            .and_then(|value| value.to_scalar::<ua::Int64>())
            .map(|value| value.value()),
        Some(7),
        "新方法写入应落到 PointStore"
    );

    // 2) 修改已有方法：替换节点后同一个客户端会话仍可直接调用新实现。
    std::fs::write(&points_file, format!("{POINTS}\n{}", method_config(8)))?;
    wait_log(&mut logs, "点位配置已增量应用").await?;
    let outputs = call_method(&client, &process, &reset_all, &[], CALL_TIMEOUT)
        .await
        .context("方法修改后应沿用同一会话直接调用")?;
    assert_eq!(
        outputs[0]
            .to_scalar::<ua::Int64>()
            .map(|value| value.value()),
        Some(8)
    );

    // 3) 删除方法：节点从地址空间消失，调用失败。
    std::fs::write(&points_file, POINTS)?;
    wait_log(&mut logs, "点位配置已增量应用").await?;
    let removed = call_method(&client, &process, &reset_all, &[], CALL_TIMEOUT)
        .await
        .expect_err("已删除的方法不应还能调用");
    assert!(
        matches!(removed, MethodCallError::Rejected { .. }),
        "{removed:?}"
    );

    Ok(())
}

/// 方法写入与外部 Write 共用 limits 校验：越界拒绝且不落库，合法值才写入。
#[tokio::test]
async fn methods_enforce_target_limits() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let (config, settings) =
        prepare_secure_config(port, &[("operator", "secret", "operator")], POINTS)?;
    let (child, _logs) = spawn_capture(config.dir())?;
    let _server = TestServer {
        child,
        _config: config,
    };
    let client = wait_connectable(&endpoint, &settings[0]).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let process = ua::NodeId::string(ns, "Process");
    let set_temperature = ua::NodeId::string(ns, "SetTemperature");

    let rejected = call_method(
        &client,
        &process,
        &set_temperature,
        &[ua::Variant::scalar(ua::Double::new(120.0))],
        CALL_TIMEOUT,
    )
    .await
    .expect_err("超出 limits 的写入应被拒绝");
    assert!(
        matches!(
            rejected,
            MethodCallError::Rejected {
                failure: MethodCallFailure::OutOfRange,
                ..
            }
        ),
        "{rejected:?}"
    );

    let temperature = ua::NodeId::string(ns, "Temperature");
    let value = client.read_value(&temperature).await?;
    assert_eq!(
        value
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Double>())
            .map(|value| value.value()),
        Some(25.0),
        "被拒绝的方法写入不应改变点位值"
    );

    let outputs = call_method(
        &client,
        &process,
        &set_temperature,
        &[ua::Variant::scalar(ua::Double::new(50.0))],
        CALL_TIMEOUT,
    )
    .await
    .context("limits 内的写入应成功")?;
    assert_eq!(
        outputs[0]
            .to_scalar::<ua::Double>()
            .map(|value| value.value()),
        Some(50.0)
    );
    let value = client.read_value(&temperature).await?;
    assert_eq!(
        value
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Double>())
            .map(|value| value.value()),
        Some(50.0)
    );

    tokio::time::sleep(Duration::from_millis(1200)).await;
    let metrics = comm_opcua::client::read_server_metrics(&client, ns, CALL_TIMEOUT)
        .await
        .context("读取方法指标失败")?;
    assert!(
        metrics.method_calls >= 1,
        "成功方法调用计数应增加: {metrics:?}"
    );
    assert!(
        metrics.method_rejects >= 1,
        "被拒绝的方法调用计数应增加: {metrics:?}"
    );

    Ok(())
}

const ENUM_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[enums]]
id = "ProcessMode"
display_name = "过程模式"
variants = [
  { name = "Idle", value = 0 },
  { name = "Running", value = 10, display_name = "运行" },
]

[[points]]
id = "Mode"
parent = "Process"
browse_name = "Mode"
display_name = "模式"
data_type = "enum"
enum_type = "ProcessMode"
initial_value = "Idle"
access = "read_write"

[[methods]]
id = "SetModeFixed"
display_name = "Set Mode Fixed"
parent = "Process"
role = "operator"
target = "Mode"
value = "Running"
output_args = [{ name = "Current", type = "int32" }]

[[methods]]
id = "SetModeLabel"
display_name = "Set Mode Label"
parent = "Process"
role = "operator"
target = "Mode"
input_args = [{ name = "Mode", type = "string" }]
output_args = [{ name = "Current", type = "int32" }]

[[methods]]
id = "SetModeInt"
display_name = "Set Mode Int"
parent = "Process"
role = "operator"
target = "Mode"
input_args = [{ name = "Mode", type = "int32" }]
"#;

/// 枚举目标点位：固定值按变体名解析，String 参数按名称/展示名解析，
/// Int32 参数按定义中的枚举值校验。
#[tokio::test]
async fn methods_write_enum_target_by_value_or_label() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let (config, settings) =
        prepare_secure_config(port, &[("operator", "secret", "operator")], ENUM_POINTS)?;
    let (child, _logs) = spawn_capture(config.dir())?;
    let _server = TestServer {
        child,
        _config: config,
    };
    let client = wait_connectable(&endpoint, &settings[0]).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let process = ua::NodeId::string(ns, "Process");
    let mode = ua::NodeId::string(ns, "Mode");

    // 1) 固定值按变体名校验：Running = 10。
    let outputs = call_method(
        &client,
        &process,
        &ua::NodeId::string(ns, "SetModeFixed"),
        &[],
        CALL_TIMEOUT,
    )
    .await
    .context("SetModeFixed 调用失败")?;
    assert_eq!(
        outputs[0]
            .to_scalar::<ua::Int32>()
            .map(|value| value.value()),
        Some(10)
    );
    let value = client.read_value(&mode).await?;
    assert_eq!(
        value
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Int32>())
            .map(|value| value.value()),
        Some(10)
    );

    // 2) String 参数按名称（大小写不敏感）解析。
    let set_label = ua::NodeId::string(ns, "SetModeLabel");
    let outputs = call_method(
        &client,
        &process,
        &set_label,
        &[ua::Variant::scalar(ua::String::new("idle")?)],
        CALL_TIMEOUT,
    )
    .await
    .context("SetModeLabel(Idle) 调用失败")?;
    assert_eq!(
        outputs[0]
            .to_scalar::<ua::Int32>()
            .map(|value| value.value()),
        Some(0)
    );

    // 3) String 参数也可用 display_name。
    let outputs = call_method(
        &client,
        &process,
        &set_label,
        &[ua::Variant::scalar(ua::String::new("运行")?)],
        CALL_TIMEOUT,
    )
    .await
    .context("SetModeLabel(运行) 调用失败")?;
    assert_eq!(
        outputs[0]
            .to_scalar::<ua::Int32>()
            .map(|value| value.value()),
        Some(10)
    );

    // 4) Int32 参数按定义中的枚举值校验。
    let set_int = ua::NodeId::string(ns, "SetModeInt");
    call_method(
        &client,
        &process,
        &set_int,
        &[ua::Variant::scalar(ua::Int32::new(0))],
        CALL_TIMEOUT,
    )
    .await
    .context("SetModeInt(0) 调用失败")?;
    let rejected = call_method(
        &client,
        &process,
        &set_int,
        &[ua::Variant::scalar(ua::Int32::new(5))],
        CALL_TIMEOUT,
    )
    .await
    .expect_err("未定义的枚举值应被拒绝");
    assert_eq!(rejected.failure(), MethodCallFailure::OutOfRange);

    // 5) 未知标签返回 BadInvalidArgument，值保持 0。
    let rejected = call_method(
        &client,
        &process,
        &set_label,
        &[ua::Variant::scalar(ua::String::new("bogus")?)],
        CALL_TIMEOUT,
    )
    .await
    .expect_err("未知枚举标签应被拒绝");
    let expected_status =
        u32::from_ne_bytes(ua::StatusCode::BADINVALIDARGUMENT.raw_code().to_ne_bytes());
    assert_eq!(rejected.status_code(), Some(expected_status));
    let value = client.read_value(&mode).await?;
    assert_eq!(
        value
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Int32>())
            .map(|value| value.value()),
        Some(0)
    );

    Ok(())
}

const ARRAY_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Samples"
parent = "Process"
browse_name = "Samples"
display_name = "Samples"
data_type = "double_array"
initial_value = [0.0]
access = "read_write"

[[points]]
id = "Levels"
parent = "Process"
browse_name = "Levels"
display_name = "Levels"
data_type = "int32_array"
initial_value = [0]
access = "read_write"

[[methods]]
id = "SetSamples"
display_name = "Set Samples"
parent = "Process"
role = "operator"
target = "Samples"
input_args = [{ name = "Values", type = "double_array" }]
output_args = [{ name = "Current", type = "double_array" }]

[[methods]]
id = "ResetLevels"
display_name = "Reset Levels"
parent = "Process"
role = "operator"
target = "Levels"
value = [1, -2, 3]
output_args = [{ name = "Current", type = "int32_array" }]
"#;

/// 一维数组点位：方法签名带 valueRank=1，支持数组输入/输出与固定数组值。
#[tokio::test]
async fn methods_support_array_points_and_arguments() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let (config, settings) =
        prepare_secure_config(port, &[("operator", "secret", "operator")], ARRAY_POINTS)?;
    let (child, _logs) = spawn_capture(config.dir())?;
    let _server = TestServer {
        child,
        _config: config,
    };
    let client = wait_connectable(&endpoint, &settings[0]).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let process = ua::NodeId::string(ns, "Process");
    let samples = ua::NodeId::string(ns, "Samples");
    let levels = ua::NodeId::string(ns, "Levels");
    let set_samples = ua::NodeId::string(ns, "SetSamples");
    let reset_levels = ua::NodeId::string(ns, "ResetLevels");

    let arguments = read_method_arguments(&client, &set_samples).await?;
    assert_eq!(arguments.len(), 1);
    assert_eq!(arguments[0].value_rank, 1, "Double[] 参数 valueRank 应为 1");
    assert_eq!(arguments[0].data_type, ua::NodeId::ns0(11));

    let input = ua::Variant::array(ua::Array::from_slice(&[
        ua::Double::new(1.5),
        ua::Double::new(-2.0),
        ua::Double::new(3.25),
    ]));
    let outputs = call_method(&client, &process, &set_samples, &[input], CALL_TIMEOUT)
        .await
        .context("SetSamples 调用失败")?;
    let output = outputs[0]
        .to_array::<ua::Double>()
        .context("SetSamples 输出不是 Double[]")?;
    let numbers = output.iter().map(|value| value.value()).collect::<Vec<_>>();
    assert_eq!(numbers, vec![1.5, -2.0, 3.25]);

    let value = client.read_value(&samples).await?;
    let stored = value
        .value()
        .and_then(|variant| variant.to_array::<ua::Double>())
        .context("Samples 点位值不是 Double[]")?
        .iter()
        .map(|value| value.value())
        .collect::<Vec<_>>();
    assert_eq!(stored, vec![1.5, -2.0, 3.25]);

    // 固定数组值写入 Int32[] 点位并作为数组输出返回。
    let outputs = call_method(&client, &process, &reset_levels, &[], CALL_TIMEOUT)
        .await
        .context("ResetLevels 调用失败")?;
    let output = outputs[0]
        .to_array::<ua::Int32>()
        .context("ResetLevels 输出不是 Int32[]")?;
    let numbers = output.iter().map(|value| value.value()).collect::<Vec<_>>();
    assert_eq!(numbers, vec![1, -2, 3]);
    let value = client.read_value(&levels).await?;
    let stored = value
        .value()
        .and_then(|variant| variant.to_array::<ua::Int32>())
        .context("Levels 点位值不是 Int32[]")?
        .iter()
        .map(|value| value.value())
        .collect::<Vec<_>>();
    assert_eq!(stored, vec![1, -2, 3]);

    // 标量参数不能写入数组方法；含 NaN 的数组输入应返回 OutOfRange 且不落库。
    let rejected = call_method(
        &client,
        &process,
        &set_samples,
        &[ua::Variant::scalar(ua::Double::new(9.0))],
        CALL_TIMEOUT,
    )
    .await
    .expect_err("标量参数应被数组签名拒绝");
    assert_eq!(rejected.failure(), MethodCallFailure::TypeMismatch);

    let rejected = call_method(
        &client,
        &process,
        &set_samples,
        &[ua::Variant::array(ua::Array::from_slice(&[
            ua::Double::new(7.0),
            ua::Double::new(f64::NAN),
        ]))],
        CALL_TIMEOUT,
    )
    .await
    .expect_err("含 NaN 的数组输入应被拒绝");
    assert_eq!(rejected.failure(), MethodCallFailure::OutOfRange);
    let value = client.read_value(&samples).await?;
    let stored = value
        .value()
        .and_then(|variant| variant.to_array::<ua::Double>())
        .context("Samples 点位值不是 Double[]")?
        .iter()
        .map(|value| value.value())
        .collect::<Vec<_>>();
    assert_eq!(stored, vec![1.5, -2.0, 3.25], "被拒绝的写入不应改变点位值");

    Ok(())
}

/// 父对象与点位迁移 namespace 时，方法节点先按旧布局移除、随新父对象 NodeId 重新注册，
/// 已有认证会话保持且方法可继续调用。
#[tokio::test]
async fn method_parent_namespace_change_re_registers_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Counter"
parent = "Process"
browse_name = "Counter"
display_name = "Counter"
data_type = "int64"
initial_value = 5
access = "read_write"

[[methods]]
id = "ResetCounter"
display_name = "Reset Counter"
parent = "Process"
role = "operator"
target = "Counter"
value = 0
output_args = [{ name = "Current", type = "int64" }]
idempotent = true
"#;
    let updated = initial
        .replace(
            "id = \"Process\"\n",
            "id = \"Process\"\nnamespace = \"urn:dtsp:opcua:aux\"\n",
        )
        .replace(
            "id = \"Counter\"\n",
            "id = \"Counter\"\nnamespace = \"urn:dtsp:opcua:aux\"\n",
        );
    assert!(updated.contains(r#"namespace = "urn:dtsp:opcua:aux""#));
    let (config, settings) =
        prepare_secure_config(port, &[("operator", "secret", "operator")], initial)?;
    let server_file = config.dir().join("config").join("server.toml");
    let server_toml = std::fs::read_to_string(&server_file)?;
    let multi_ns = server_toml.replace(
        r#"namespace_uri = "urn:dtsp:opcua:lab""#,
        r#"namespace_uris = ["urn:dtsp:opcua:lab", "urn:dtsp:opcua:aux"]"#,
    );
    assert!(multi_ns.contains("namespace_uris"));
    std::fs::write(&server_file, multi_ns)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (child, mut logs) = spawn_capture(config.dir())?;
    let _server = TestServer {
        child,
        _config: config,
    };

    let client = wait_connectable(&endpoint, &settings[0]).await?;
    let lab_ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let aux_ns = resolve_namespace(&client, "urn:dtsp:opcua:aux").await?;
    let old_process = ua::NodeId::string(lab_ns, "Process");
    let old_reset = ua::NodeId::string(lab_ns, "ResetCounter");
    let old_counter = ua::NodeId::string(lab_ns, "Counter");
    let outputs = call_method(&client, &old_process, &old_reset, &[], CALL_TIMEOUT).await?;
    assert_eq!(
        outputs[0]
            .to_scalar::<ua::Int64>()
            .map(|value| value.value()),
        Some(0)
    );
    let _ = wait_audit(&mut logs, "method=ResetCounter").await?;

    std::fs::write(&points_file, &updated)?;
    let applied = timeout(Duration::from_secs(10), async {
        while let Some(line) = logs.recv().await {
            if line.contains("[ConfigReload]") && line.contains("点位配置已增量应用") {
                return Some(line);
            }
        }
        None
    })
    .await
    .context("等待热重载日志超时")?
    .context("日志通道提前关闭")?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    let process = ua::NodeId::string(aux_ns, "Process");
    let reset = ua::NodeId::string(aux_ns, "ResetCounter");
    let counter = ua::NodeId::string(aux_ns, "Counter");
    let arguments = read_method_arguments(&client, &reset).await?;
    assert!(arguments.is_empty());
    assert!(read_method_arguments(&client, &old_reset).await.is_err());
    let outputs = call_method(&client, &process, &reset, &[], CALL_TIMEOUT).await?;
    assert_eq!(
        outputs[0]
            .to_scalar::<ua::Int64>()
            .map(|value| value.value()),
        Some(0),
        "迁移后的方法应绑定新命名空间父对象并正常调用"
    );
    let value = client.read_value(&counter).await?;
    assert_eq!(
        value
            .value()
            .and_then(|value| value.to_scalar::<ua::Int64>())
            .map(|value| value.value()),
        Some(0)
    );
    let outcome = client.read_value(&old_counter).await;
    assert!(
        outcome.is_err()
            || outcome
                .ok()
                .and_then(|value| value.value().cloned())
                .is_none(),
        "旧命名空间点位应失效"
    );

    // 再切换到端点未暴露的 URI：父对象、点位与方法一起增量隐藏；切回后重新注册并可调用。
    let hidden = updated.replace("urn:dtsp:opcua:aux", "urn:dtsp:opcua:unexposed");
    std::fs::write(&points_file, &hidden)?;
    let applied = timeout(Duration::from_secs(10), async {
        while let Some(line) = logs.recv().await {
            if line.contains("[ConfigReload]") && line.contains("点位配置已增量应用") {
                return Some(line);
            }
        }
        None
    })
    .await
    .context("等待隐藏命名空间热重载日志超时")?
    .context("日志通道提前关闭")?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert!(read_method_arguments(&client, &reset).await.is_err());
    let outcome = client.read_value(&counter).await;
    assert!(
        outcome.is_err()
            || outcome
                .ok()
                .and_then(|value| value.value().cloned())
                .is_none(),
        "未暴露命名空间下的点位应隐藏"
    );

    std::fs::write(&points_file, &updated)?;
    let applied = timeout(Duration::from_secs(10), async {
        while let Some(line) = logs.recv().await {
            if line.contains("[ConfigReload]") && line.contains("点位配置已增量应用") {
                return Some(line);
            }
        }
        None
    })
    .await
    .context("等待重新暴露命名空间热重载日志超时")?
    .context("日志通道提前关闭")?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert!(read_method_arguments(&client, &reset).await?.is_empty());
    let outputs = call_method(&client, &process, &reset, &[], CALL_TIMEOUT).await?;
    assert_eq!(
        outputs[0]
            .to_scalar::<ua::Int64>()
            .map(|value| value.value()),
        Some(0)
    );
    let _ = client.disconnect().await;
    Ok(())
}
