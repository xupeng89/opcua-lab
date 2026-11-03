use anyhow::{Context, Result};
use comm_config::{AppConfig, ConnectionConfig, OpcuaRole, PointsConfig};

use crate::client_api::{
    BrowseNode, PointUpdate, browse_objects, browse_tree, data_type_name, read_access_level,
    read_data_type, read_user_access_level, subscribe_forever, write_typed_value,
};
use open62541::{AsyncClient, ua};
use std::collections::HashMap;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::LocalSet;

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(3);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(2);
const RECONNECT_INTERVAL: Duration = Duration::from_secs(3);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HEARTBEAT_FAILURES: u32 = 2;

pub async fn run_client(app: &AppConfig, points: &PointsConfig) -> Result<()> {
    let opcua = app
        .connections
        .iter()
        .find_map(|connection| match connection {
            ConnectionConfig::Opcua {
                role: OpcuaRole::Client,
                enabled: true,
                opcua,
                ..
            } => Some(opcua),
            _ => None,
        })
        .context("未找到启用的 OPC UA Client 配置")?;

    let endpoint = &opcua.endpoint;
    let mut attempt = 0u64;

    println!("OPC UA Client 启动: {endpoint}");

    loop {
        attempt += 1;

        println!("\n[Connecting] 第 {attempt} 次连接: {endpoint}");

        // AsyncClient::new() 创建客户端。
        // 下面的首次 Read 用来确认服务端实际可用。
        let client = match AsyncClient::new(endpoint) {
            Ok(client) => client,
            Err(error) => {
                println!("[Disconnected] 创建客户端失败: {error:?}");

                if wait_for_retry().await? {
                    break;
                }

                continue;
            }
        };

        let check_node = ua::NodeId::numeric(0, 2255);

        let connect_result =
            tokio::time::timeout(CONNECT_TIMEOUT, client.read_value(&check_node)).await;

        let discovered_nodes = match connect_result {
            Ok(Ok(_)) => {
                println!("[Connected] OPC UA Server 已连接");

                let namespace_array_node = ua::NodeId::numeric(0, 2255);

                let namespace_array = client.read_value(&namespace_array_node).await?;

                let namespace_uri = "urn:dtsp:opcua:lab";

                let variant = namespace_array
                    .value()
                    .context("NamespaceArray 没有 Value")?;

                let namespaces = variant
                    .to_array::<ua::String>()
                    .context("NamespaceArray 不是 String 数组")?;

                let ns = namespaces
                    .iter()
                    .position(|uri| uri.as_str() == Some(namespace_uri))
                    .context("找不到目标 Namespace URI")?;

                let ns = u16::try_from(ns)?;

                println!("[Namespace] URI = {namespace_uri}, Index = {ns}");

                // 浏览 ObjectsFolder
                let discovered_nodes = browse_objects(&client, ns).await?;

                println!("[Discovery] 共发现 {} 个节点", discovered_nodes.len());

                for (name, node_id) in &discovered_nodes {
                    println!("[Discovery] {name} => {node_id:?}");
                }

                let browse_nodes = browse_tree(&client, ua::NodeId::numeric(0, 85), ns, 5).await?;

                println!("[Browse Tree] 共发现 {} 个根节点", browse_nodes.len());

                print_browse_tree(&browse_nodes, "");

                discovered_nodes
            }
            Ok(Err(error)) => {
                println!("[Connecting] 连接验证失败: {error:?}");
                client.disconnect().await;

                if wait_for_retry().await? {
                    break;
                }

                continue;
            }
            Err(_) => {
                println!("[Connecting] 连接验证超时");
                client.disconnect().await;

                if wait_for_retry().await? {
                    break;
                }

                continue;
            }
        };

        println!("\n[DataType]");

        for (name, node_id) in &discovered_nodes {
            let data_type = read_data_type(&client, node_id).await?;

            println!("{name} => {} ({data_type:?})", data_type_name(&data_type));

            let access_level = read_access_level(&client, node_id).await?;

            println!("{name} => AccessLevel: {access_level:?}");

            let user_access_level = read_user_access_level(&client, node_id).await?;

            println!("{name} => UserAccessLevel: {user_access_level}");
        }

        let disconnected = run_connected_session(&client, points, &discovered_nodes).await;

        client.disconnect().await;

        match disconnected {
            Ok(true) => {
                println!("[Disconnected] 连接已断开，准备重新连接");

                if wait_for_retry().await? {
                    break;
                }
            }
            Ok(false) => {
                println!("[Stopped] 用户主动退出");
                break;
            }
            Err(error) => {
                println!("[Disconnected] 会话运行失败: {error:?}");

                if wait_for_retry().await? {
                    break;
                }
            }
        }
    }

    println!("OPC UA Client 已退出");
    Ok(())
}

// 返回 true 表示用户要求退出，false 表示继续重试。
async fn wait_for_retry() -> Result<bool> {
    println!(
        "[Reconnecting] {} 秒后重试，按 Ctrl+C 退出",
        RECONNECT_INTERVAL.as_secs()
    );

    tokio::select! {
        _ = tokio::time::sleep(RECONNECT_INTERVAL) => Ok(false),
        result = tokio::signal::ctrl_c() => {
            result?;
            Ok(true)
        }
    }
}

// 返回 true 表示连接异常，需要重连。
// 返回 false 表示用户主动退出。
async fn run_connected_session(
    client: &AsyncClient,
    points: &PointsConfig,
    discovered_nodes: &HashMap<String, ua::NodeId>,
) -> Result<bool> {
    let local = LocalSet::new();

    local
        .run_until(async {
            let subscriptions: Vec<(String, ua::NodeId)> = points
                .points
                .iter()
                .map(|point| {
                    let node_id = discovered_nodes
                        .get(&point.id)
                        .with_context(|| format!("未发现 OPC UA 节点: {}", point.id))?;
                    Ok((point.id.clone(), node_id.clone()))
                })
                .collect::<Result<_>>()?;
            let (tx, mut rx) = mpsc::unbounded_channel::<PointUpdate>();
            let subscription_task = subscribe_forever(client, &subscriptions, tx);
            let print_updates = async move {
                while let Some(update) = rx.recv().await {
                    match update.value {
                        Some(value) => println!("[Subscription] {} = {}", update.point_id, value),
                        None => println!(
                            "[Subscription] {} 无值, Status={}",
                            update.point_id, update.status
                        ),
                    }
                }
            };

            println!("正在监听变量，按 Ctrl+C 退出");

            let heartbeat_node = discovered_nodes
                .get("Temperature")
                .context("未发现心跳节点 Temperature")?;

            let heartbeat = async {
                let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);

                let mut failures = 0u32;

                loop {
                    interval.tick().await;

                    let result =
                        tokio::time::timeout(HEARTBEAT_TIMEOUT, client.read_value(heartbeat_node))
                            .await;

                    match result {
                        Ok(Ok(_)) => {
                            if failures > 0 {
                                println!("[Heartbeat] 通信已恢复");
                            }

                            failures = 0;
                        }

                        Ok(Err(error)) => {
                            failures += 1;

                            println!(
                                "[Heartbeat] Read failed ({failures}/{}): {error:?}",
                                MAX_HEARTBEAT_FAILURES
                            );
                        }

                        Err(_) => {
                            failures += 1;

                            println!(
                                "[Heartbeat] Read timeout ({failures}/{})",
                                MAX_HEARTBEAT_FAILURES
                            );
                        }
                    }

                    if failures >= MAX_HEARTBEAT_FAILURES {
                        println!("[Disconnected] 心跳连续失败，结束当前会话");

                        break;
                    }
                }
            };
            tokio::select! {
                result = subscription_task => {
                    result?;
                    Ok(true)
                }
                _ = print_updates => Ok(true),
                _ = heartbeat => {
                    Ok(true)
                }

                result = run_write_commands(client, discovered_nodes) => {
                    result?;
                    println!("[Command] 标准输入已结束");
                    Ok(false)
                }

                result = tokio::signal::ctrl_c() => {
                    result?;
                    Ok(false)
                }
            }
        })
        .await
}

#[allow(dead_code)]
async fn run_write_tests(
    client: &AsyncClient,
    discovered_nodes: &HashMap<String, ua::NodeId>,
) -> Result<()> {
    let test_cases = [
        ("Temperature", 35.0),
        ("Temperature", 50.0),
        ("Pressure", 1.5),
        ("ValveOpening", 75.0),
        ("ValveOpening", 150.0),
    ];

    println!("\n========== OPC UA Write 测试开始 ==========");

    for (point_id, value) in test_cases {
        let node_id = discovered_nodes
            .get(point_id)
            .with_context(|| format!("未发现 OPC UA 节点: {point_id}"))?;

        println!("\n[Test] {point_id} = {value}");

        let before = client.read_value(node_id).await?;
        println!("[Read Before] {point_id} = {before:?}");

        let data_value = ua::DataValue::new(ua::Variant::scalar(ua::Double::new(value)));

        match client.write_value(&node_id, &data_value).await {
            Ok(()) => {
                println!("[Write OK] {point_id} = {value}");
            }

            Err(error) => {
                println!("[Write Rejected] {point_id} = {value}, error = {error:?}");
            }
        }

        let after = client.read_value(node_id).await?;
        println!("[Read After] {point_id} = {after:?}");
    }

    println!("\n========== OPC UA Write 测试结束 ==========\n");

    Ok(())
}

async fn run_write_commands(
    client: &AsyncClient,
    discovered_nodes: &HashMap<String, ua::NodeId>,
) -> Result<()> {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    println!("输入命令: write <点位名称> <值> | read <点位名称>");
    while let Some(line) = lines.next_line().await? {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(3, char::is_whitespace);
        let command = parts.next().unwrap_or("");
        let point_id = parts.next().unwrap_or("");
        let input = parts.next().unwrap_or("").trim();
        let Some(node_id) = discovered_nodes.get(point_id) else {
            println!("[Command] 未发现节点: {point_id}");
            continue;
        };
        match command {
            "read" => match crate::client_api::read_typed_value(client, node_id).await {
                Ok(value) => println!("[Read OK] {point_id} = {value}"),
                Err(error) => println!("[Read Failed] {point_id}: {error:#}"),
            },
            "write" if !input.is_empty() => match write_typed_value(client, node_id, input).await {
                Ok(()) => println!("[Write OK] {point_id} = {input}"),
                Err(error) => println!("[Write Rejected] {point_id}: {error:#}"),
            },
            _ => println!("[Command] 格式: read <点位名称> | write <点位名称> <值>"),
        }
    }
    Ok(())
}

fn print_browse_tree(nodes: &[BrowseNode], prefix: &str) {
    for (index, node) in nodes.iter().enumerate() {
        let is_last = index == nodes.len() - 1;
        let connector = if is_last { "└── " } else { "├── " };

        let type_info = node
            .data_type
            .as_ref()
            .map(|dt| format!(" [{}]", data_type_name(dt)))
            .unwrap_or_default();
        let access_info = node
            .user_access_level
            .map(|level| {
                let read = level & 0x01 != 0;
                let write = level & 0x02 != 0;

                match (read, write) {
                    (true, true) => " [RW]",
                    (true, false) => " [R]",
                    (false, true) => " [W]",
                    (false, false) => " [-]",
                }
            })
            .unwrap_or("");

        let rank_info = match node.value_rank {
            Some(-1) => " [Scalar]",
            Some(1) => " [Array]",
            Some(0) => " [Array1D+]",
            Some(-2) => " [Any]",
            Some(-3) => " [ScalarOrArray]",
            Some(_) => " [MultiDim]",
            None => "",
        };
        println!(
            "{}{}{}{}{}{} ({:?})",
            prefix, connector, node.browse_name, type_info, access_info, rank_info, node.node_id
        );
        let child_prefix = format!("{}{}", prefix, if is_last { "    " } else { "│   " });

        print_browse_tree(&node.children, &child_prefix);
    }
}
