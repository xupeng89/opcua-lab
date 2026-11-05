//! 订阅：监控项创建、事件通道与生命周期管理。

use anyhow::{Context, Result};
use comm_config::SubscriptionConfig;
use comm_core::PointQuality;
use open62541::{
    AsyncClient, AsyncMonitoredItem, AsyncSubscription, MonitoredItemCreateRequestBuilder,
    SubscriptionBuilder,
};
use std::collections::HashSet;
use std::num::NonZeroU32;
use std::time::{Duration, SystemTime};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::common::conversion::{status_to_quality, ua_datetime_to_systemtime, variant_to_string};
use crate::node_mapping::{NodeMapper, NodeMapping};

/// 一条点位更新：由监控项任务产出，经通道交给上层。
#[derive(Debug, Clone)]
pub struct PointUpdate {
    pub point_id: String,
    pub value: Option<String>,
    pub quality: PointQuality,
    /// 服务端数据源时间戳；缺失（如 Bad 状态）时为 None。
    pub source_time: Option<SystemTime>,
}

/// 订阅与监控项参数。默认值取自 OPC UA 规范默认值，显式暴露以便按采样率、
/// 网络带宽和点位数调整。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubscriptionOptions {
    pub publishing_interval: Duration,
    /// `None` 表示跟随发布间隔（UA 的 samplingInterval = -1）。
    pub sampling_interval: Option<Duration>,
    pub queue_size: u32,
    pub discard_oldest: bool,
    pub lifetime_count: u32,
    pub max_keep_alive_count: NonZeroU32,
}

impl Default for SubscriptionOptions {
    fn default() -> Self {
        Self {
            publishing_interval: Duration::from_millis(500),
            sampling_interval: None,
            queue_size: 1,
            discard_oldest: true,
            lifetime_count: 10_000,
            max_keep_alive_count: NonZeroU32::new(10).expect("10 非零"),
        }
    }
}

impl SubscriptionOptions {
    /// 从 `config/client.toml` 的 `[connections.opcua.subscription]` 构建。
    /// 缺省段使用默认值；非法的零值直接报错，不静默回退。
    pub fn from_config(config: Option<&SubscriptionConfig>) -> Result<Self> {
        let Some(config) = config else {
            return Ok(Self::default());
        };

        anyhow::ensure!(
            config.publishing_interval_ms > 0,
            "subscription.publishing_interval_ms 必须大于 0"
        );
        anyhow::ensure!(config.queue_size > 0, "subscription.queue_size 必须大于 0");
        let max_keep_alive_count = NonZeroU32::new(config.max_keep_alive_count)
            .context("subscription.max_keep_alive_count 必须大于 0")?;

        Ok(Self {
            publishing_interval: Duration::from_millis(config.publishing_interval_ms),
            sampling_interval: config.sampling_interval_ms.map(Duration::from_millis),
            queue_size: config.queue_size,
            discard_oldest: config.discard_oldest,
            lifetime_count: config.lifetime_count,
            max_keep_alive_count,
        })
    }
}

/// 一次连接会话内的 Subscription 及其全部监控项后台任务。
///
/// 在 LocalSet 中创建使用：
/// - 创建订阅或任一监控项失败时返回 `Err`，已建订阅随 drop 自动删除，调用方应重连；
/// - 根 `tx` 不被长期持有：监控项全部结束后通道自动关闭，接收端 `recv() == None` 可信；
/// - Drop 时 [`JoinSet`] 取消全部监控项任务，[`AsyncSubscription`] 的 Drop 会
///   best-effort 向服务端发送 DeleteSubscriptions。会话结束（含重连）前 drop 即可。
///
/// 注意：open62541 0.12 在断线时监控项数据流通常静默挂起、既不结束也不报错，
/// 因此上层仍必须靠心跳主动判定断线，不能只等 [`Self::join_next()`]。
pub struct SubscriptionSession {
    // 仅为 Drop 时自动发送 DeleteSubscriptions 而持有，不直接读取。
    #[allow(dead_code)]
    subscription: AsyncSubscription,
    tasks: JoinSet<()>,
}

impl SubscriptionSession {
    /// 按「本地点位 ID + NodeId」显式配对订阅。
    pub async fn start(
        client: &AsyncClient,
        points: &[(String, open62541::ua::NodeId)],
        tx: mpsc::UnboundedSender<PointUpdate>,
        options: SubscriptionOptions,
    ) -> Result<Self> {
        Self::create(client, points, tx, options).await
    }

    /// 按远程节点身份订阅：只给 NodeId，`point_id` 由 [`NodeMapping`] 反查。
    ///
    /// 这是 DTSP 目标架构的主路径——订阅不再依赖调用方提前配对名字，
    /// 而由 [`ExternalIdentity`](comm_core::ExternalIdentity) 作为唯一真相源：
    /// `NodeId → ExternalIdentity → local_id`。任一节点未映射或映射重复都直接报错，
    /// 不静默退回 NodeId 字符串（否则远端改号会变成"值写到了错误的点位"）。
    pub async fn start_mapped(
        client: &AsyncClient,
        node_ids: &[open62541::ua::NodeId],
        mapper: &NodeMapper,
        mapping: &NodeMapping,
        tx: mpsc::UnboundedSender<PointUpdate>,
        options: SubscriptionOptions,
    ) -> Result<Self> {
        let mut targets = Vec::with_capacity(node_ids.len());
        let mut seen = HashSet::new();

        for node_id in node_ids {
            let identity = mapper.identity(node_id)?;
            let local_id = mapping
                .local_for(&identity)
                .with_context(|| format!("外部节点 {identity} 未映射到任何本地点位"))?;

            anyhow::ensure!(
                seen.insert(local_id.to_owned()),
                "本地点位 {local_id} 被重复订阅"
            );
            targets.push((local_id.to_owned(), node_id.clone()));
        }

        Self::create(client, &targets, tx, options).await
    }

    async fn create(
        client: &AsyncClient,
        points: &[(String, open62541::ua::NodeId)],
        tx: mpsc::UnboundedSender<PointUpdate>,
        options: SubscriptionOptions,
    ) -> Result<Self> {
        let (_, subscription) = SubscriptionBuilder::default()
            .requested_publishing_interval(Some(options.publishing_interval))
            .requested_lifetime_count(options.lifetime_count)
            .requested_max_keep_alive_count(Some(options.max_keep_alive_count))
            .create(client)
            .await?;
        let mut tasks = JoinSet::new();

        for (name, node_id) in points {
            let request = MonitoredItemCreateRequestBuilder::new([node_id.clone()])
                .sampling_interval(options.sampling_interval)
                .queue_size(options.queue_size)
                .discard_oldest(options.discard_oldest);
            let results = AsyncMonitoredItem::create(&subscription, request).await?;
            let Ok::<[_; 1], _>([result]) = results.try_into() else {
                anyhow::bail!("创建监控项返回了意外数量的结果");
            };
            let (_, mut monitored_item) = result?;
            let name = name.clone();
            let tx = tx.clone();
            tasks.spawn_local(async move {
                while let Some(data_value) = monitored_item.next().await {
                    let update = PointUpdate {
                        point_id: name.clone(),
                        value: data_value.value().map(variant_to_string),
                        quality: status_to_quality(data_value.status()),
                        source_time: data_value
                            .source_timestamp()
                            .and_then(ua_datetime_to_systemtime),
                    };
                    if tx.send(update).is_err() {
                        break;
                    }
                }
            });
        }

        // 显式丢弃根 sender：只有任务持有的 clone 存活，通道关闭成为真实的生命周期信号。
        drop(tx);

        Ok(Self {
            subscription,
            tasks,
        })
    }

    /// 任一监控项任务结束即返回结果；任务集合为空或已全部结束时返回 `None`。
    pub async fn join_next(&mut self) -> Option<std::result::Result<(), tokio::task::JoinError>> {
        self.tasks.join_next().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscription_options_follow_config_and_validate() {
        let config = SubscriptionConfig {
            publishing_interval_ms: 1_000,
            sampling_interval_ms: Some(250),
            queue_size: 10,
            discard_oldest: false,
            lifetime_count: 300,
            max_keep_alive_count: 3,
        };
        let options = SubscriptionOptions::from_config(Some(&config)).unwrap();
        assert_eq!(options.publishing_interval, Duration::from_millis(1_000));
        assert_eq!(options.sampling_interval, Some(Duration::from_millis(250)));
        assert_eq!(options.queue_size, 10);
        assert!(!options.discard_oldest);
        assert_eq!(options.max_keep_alive_count.get(), 3);

        assert_eq!(
            SubscriptionOptions::from_config(None).unwrap(),
            SubscriptionOptions::default()
        );

        let invalid = SubscriptionConfig {
            publishing_interval_ms: 0,
            ..config.clone()
        };
        assert!(SubscriptionOptions::from_config(Some(&invalid)).is_err());

        let invalid = SubscriptionConfig {
            max_keep_alive_count: 0,
            ..config
        };
        assert!(SubscriptionOptions::from_config(Some(&invalid)).is_err());
    }
}
