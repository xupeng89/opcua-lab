//! 订阅管理器：明确区分 OPC UA SubscriptionId、MonitoredItemId 与业务 PointId。
//!
//! 三层 ID 不混用：
//! - `subscription_id`：服务端分配的订阅 ID；
//! - `monitored_item_id`：服务端分配的监控项 ID（只在所属订阅内唯一）；
//! - `point_id`：业务 PointStore 点位 ID。
//!
//! 客户端订阅回调先送入有界 channel，再由业务任务消费；`SubscriptionManager` 负责
//! 维护映射与恢复状态，不执行阻塞操作。

use crate::mapping::MappedDataValue;
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

/// 监控项三层键。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MonitoredItemKey {
    pub subscription_id: u32,
    pub monitored_item_id: u32,
    pub point_id: String,
}

/// 订阅注册信息。
#[derive(Debug, Clone, Default)]
pub struct SubscriptionRegistration {
    pub subscription_id: u32,
    pub publishing_interval: Duration,
    pub lifetime_count: u32,
    pub keep_alive_count: u32,
    pub max_notifications: u32,
    pub monitored_items: Vec<(u32, String)>,
}

/// 订阅事件（业务层消费）。
#[derive(Debug, Clone)]
pub enum SubscriptionEvent {
    DataChange {
        subscription_id: u32,
        monitored_item_id: u32,
        point_id: String,
        value: MappedDataValue,
    },
    MonitoredItemCreated {
        subscription_id: u32,
        monitored_item_id: u32,
        point_id: String,
    },
    MonitoredItemRemoved {
        subscription_id: u32,
        monitored_item_id: u32,
        point_id: String,
    },
    SubscriptionDeleted {
        subscription_id: u32,
    },
    SubscriptionError {
        subscription_id: u32,
        message: String,
    },
    Restored {
        subscription_id: u32,
        monitored_items: Vec<(u32, String)>,
    },
}

/// 线程安全的订阅映射管理器。
#[derive(Debug, Default)]
pub struct SubscriptionManager {
    subscriptions: HashMap<u32, SubscriptionRegistration>,
    /// (subscription_id, monitored_item_id) -> point_id
    item_to_point: HashMap<(u32, u32), String>,
    /// point_id -> 监控项集合
    point_to_items: HashMap<String, HashSet<(u32, u32)>>,
    /// 全局监控项 ID 是否允许重复由服务端决定；这里以 (sub, item) 唯一。
    next_local_id: u32,
}

impl SubscriptionManager {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_subscription(
        &mut self,
        subscription_id: u32,
        publishing_interval: Duration,
        lifetime_count: u32,
        keep_alive_count: u32,
        max_notifications: u32,
    ) -> Result<(), String> {
        if self.subscriptions.contains_key(&subscription_id) {
            return Err(format!("订阅 {subscription_id} 已注册"));
        }
        self.subscriptions.insert(
            subscription_id,
            SubscriptionRegistration {
                subscription_id,
                publishing_interval,
                lifetime_count,
                keep_alive_count,
                max_notifications,
                monitored_items: Vec::new(),
            },
        );
        Ok(())
    }

    pub fn unregister_subscription(
        &mut self,
        subscription_id: u32,
    ) -> Option<SubscriptionRegistration> {
        let registration = self.subscriptions.remove(&subscription_id)?;
        for (item_id, point_id) in &registration.monitored_items {
            self.item_to_point.remove(&(subscription_id, *item_id));
            if let Some(items) = self.point_to_items.get_mut(point_id) {
                items.remove(&(subscription_id, *item_id));
                if items.is_empty() {
                    self.point_to_items.remove(point_id);
                }
            }
        }
        Some(registration)
    }

    pub fn register_monitored_item(
        &mut self,
        subscription_id: u32,
        monitored_item_id: u32,
        point_id: impl Into<String>,
    ) -> Result<(), String> {
        let subscription = self
            .subscriptions
            .get_mut(&subscription_id)
            .ok_or_else(|| format!("订阅 {subscription_id} 不存在"))?;
        let point_id = point_id.into();
        let key = (subscription_id, monitored_item_id);
        if self.item_to_point.contains_key(&key) {
            return Err(format!(
                "订阅 {subscription_id} 下监控项 {monitored_item_id} 已注册"
            ));
        }
        subscription
            .monitored_items
            .push((monitored_item_id, point_id.clone()));
        self.item_to_point.insert(key, point_id.clone());
        self.point_to_items.entry(point_id).or_default().insert(key);
        Ok(())
    }

    pub fn unregister_monitored_item(
        &mut self,
        subscription_id: u32,
        monitored_item_id: u32,
    ) -> Option<String> {
        let key = (subscription_id, monitored_item_id);
        let point_id = self.item_to_point.remove(&key)?;
        if let Some(subscription) = self.subscriptions.get_mut(&subscription_id) {
            subscription
                .monitored_items
                .retain(|(item_id, _)| *item_id != monitored_item_id);
        }
        if let Some(items) = self.point_to_items.get_mut(&point_id) {
            items.remove(&key);
            if items.is_empty() {
                self.point_to_items.remove(&point_id);
            }
        }
        Some(point_id)
    }

    /// 更新发布间隔（订阅级）。
    pub fn update_publishing_interval(
        &mut self,
        subscription_id: u32,
        interval: Duration,
    ) -> Result<(), String> {
        let subscription = self
            .subscriptions
            .get_mut(&subscription_id)
            .ok_or_else(|| format!("订阅 {subscription_id} 不存在"))?;
        subscription.publishing_interval = interval;
        Ok(())
    }

    /// 清除订阅下的所有监控项（订阅重建/恢复前调用）。
    pub fn clear_monitored_items(&mut self, subscription_id: u32) {
        let Some(subscription) = self.subscriptions.get_mut(&subscription_id) else {
            return;
        };
        let items = std::mem::take(&mut subscription.monitored_items);
        for (item_id, point_id) in items {
            let key = (subscription_id, item_id);
            self.item_to_point.remove(&key);
            if let Some(set) = self.point_to_items.get_mut(&point_id) {
                set.remove(&key);
                if set.is_empty() {
                    self.point_to_items.remove(&point_id);
                }
            }
        }
    }

    /// 用服务端返回的新 (item_id, point_id) 列表替换订阅的监控项（订阅恢复后调用）。
    pub fn replace_monitored_items(&mut self, subscription_id: u32, items: Vec<(u32, String)>) {
        self.clear_monitored_items(subscription_id);
        let Some(subscription) = self.subscriptions.get_mut(&subscription_id) else {
            return;
        };
        for (item_id, point_id) in items {
            let key = (subscription_id, item_id);
            subscription
                .monitored_items
                .push((item_id, point_id.clone()));
            self.item_to_point.insert(key, point_id.clone());
            self.point_to_items.entry(point_id).or_default().insert(key);
        }
    }

    #[must_use]
    pub fn point_for_item(&self, subscription_id: u32, monitored_item_id: u32) -> Option<&str> {
        self.item_to_point
            .get(&(subscription_id, monitored_item_id))
            .map(String::as_str)
    }

    #[must_use]
    pub fn items_for_point(&self, point_id: &str) -> Vec<(u32, u32)> {
        self.point_to_items
            .get(point_id)
            .map(|items| items.iter().copied().collect())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn subscription(&self, subscription_id: u32) -> Option<&SubscriptionRegistration> {
        self.subscriptions.get(&subscription_id)
    }

    #[must_use]
    pub fn subscription_ids(&self) -> Vec<u32> {
        self.subscriptions.keys().copied().collect()
    }

    #[must_use]
    pub fn all_items(&self) -> Vec<MonitoredItemKey> {
        let mut result = self
            .item_to_point
            .iter()
            .map(
                |((subscription_id, monitored_item_id), point_id)| MonitoredItemKey {
                    subscription_id: *subscription_id,
                    monitored_item_id: *monitored_item_id,
                    point_id: point_id.clone(),
                },
            )
            .collect::<Vec<_>>();
        result.sort_by_key(|key| (key.subscription_id, key.monitored_item_id));
        result
    }

    /// 生成业务侧临时 ID（用于尚未由服务端分配的监控项键）。
    pub fn allocate_local_item_id(&mut self) -> u32 {
        self.next_local_id = self.next_local_id.wrapping_add(1).max(1);
        self.next_local_id
    }
}
