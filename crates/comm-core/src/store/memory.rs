//! 内存版 `PointStore`：进程内点位存储 + 修订号 + 变化事件广播。
//!
//! Server 与 Client 共享同一实例；写入方与订阅方通过 [`PointStore::subscribe`] 解耦。
//! 本模块不含任何协议逻辑，迁移自原 `store.rs`，只调整了 `use` 路径。

use crate::{
    error::PointError,
    event::{PointEvent, RuntimeEvent},
    point::{
        PointMetadata, PointQuality, PointState, PointValue, StructureFieldValue, StructureValue,
    },
};
use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
    time::{Instant, SystemTime},
};
use tokio::sync::broadcast;

#[derive(Clone)]
pub struct PointStore {
    inner: Arc<PointStoreInner>,
}

struct PointStoreInner {
    points: RwLock<HashMap<String, PointState>>,
    sender: broadcast::Sender<RuntimeEvent>,
    metadata: RwLock<HashMap<String, PointMetadata>>,
}

impl PointStore {
    pub fn new(event_capacity: usize) -> Self {
        let (sender, _) = broadcast::channel(event_capacity.max(1));

        Self {
            inner: Arc::new(PointStoreInner {
                points: RwLock::new(HashMap::new()),
                metadata: RwLock::new(HashMap::new()),
                sender,
            }),
        }
    }

    pub fn register(&self, id: impl Into<String>, value: PointValue) -> Result<(), PointError> {
        let id = id.into();

        if id.trim().is_empty() {
            return Err(PointError::InvalidValue("点位 ID 不能为空".into()));
        }

        validate_value(&id, &value)?;

        let mut points = self
            .inner
            .points
            .write()
            .map_err(|_| PointError::LockPoisoned)?;

        if points.contains_key(&id) {
            return Err(PointError::AlreadyExists(id));
        }

        let received_at_wall = SystemTime::now();
        let received_at_mono = Instant::now();
        points.insert(
            id.clone(),
            PointState {
                id,
                value,
                quality: PointQuality::Good,
                timestamp: received_at_wall,
                received_at_mono,
                received_at_wall,
                revision: 0,
            },
        );

        Ok(())
    }

    pub fn register_metadata(&self, id: String, metadata: PointMetadata) -> Result<(), PointError> {
        // 先确认点位存在
        self.get(&id)?;

        let mut map = self
            .inner
            .metadata
            .write()
            .map_err(|_| PointError::LockPoisoned)?;

        map.insert(id, metadata);
        Ok(())
    }

    /// 注销已从配置移除的点位值、质量与元数据；不存在时保持幂等。
    ///
    /// 点位热重载移除配置后清理存储，后续同 ID 重新加入按新配置初始值注册，不继承旧值。
    pub fn unregister(&self, id: &str) -> Result<(), PointError> {
        let mut points = self
            .inner
            .points
            .write()
            .map_err(|_| PointError::LockPoisoned)?;
        let mut metadata = self
            .inner
            .metadata
            .write()
            .map_err(|_| PointError::LockPoisoned)?;
        points.remove(id);
        metadata.remove(id);
        Ok(())
    }
    pub fn write_external(&self, id: &str, value: PointValue) -> Result<PointState, PointError> {
        let metadata = {
            let map = self
                .inner
                .metadata
                .read()
                .map_err(|_| PointError::LockPoisoned)?;

            match map.get(id).cloned() {
                Some(metadata) => metadata,
                // `register` 不写 metadata（可写性必须由业务显式声明），所以这里要
                // 区分「点位根本没有」和「点位存在但没声明可写」：
                // 后者报 NotFound 会让人以为点位注册失败，排查方向完全错。
                None => {
                    drop(map);
                    self.get(id)?;
                    return Err(PointError::NotWritable(id.to_string()));
                }
            }
        };

        if !metadata.access.can_write() {
            return Err(PointError::NotWritable(id.to_string()));
        }

        // 写入限制仅约束数值标量（Double / Int32 / Int64）；String、Boolean、数组、
        // 结构与枚举等类型不做不合理的数值范围校验。整数按 f64 提升比较，配置层已限制
        // Int32 全范围与 Int64 ±2^53 的精确整数范围。
        let numeric = match &value {
            PointValue::Double(v) => Some(*v),
            PointValue::Int32(v) => Some(f64::from(*v)),
            PointValue::Int64(v) => Some(*v as f64),
            _ => None,
        };
        if let Some(number) = numeric {
            let out_of_range = !number.is_finite()
                || metadata
                    .write_limits
                    .is_some_and(|limits| !limits.allows(number));
            if out_of_range {
                return Err(PointError::OutOfRange {
                    id: id.to_string(),
                    value: number,
                });
            }
        }

        self.update(id, value)
    }

    pub fn get(&self, id: &str) -> Result<PointState, PointError> {
        let points = self
            .inner
            .points
            .read()
            .map_err(|_| PointError::LockPoisoned)?;

        points
            .get(id)
            .cloned()
            .ok_or_else(|| PointError::NotFound(id.into()))
    }

    pub fn snapshot(&self) -> Result<Vec<PointState>, PointError> {
        let points = self
            .inner
            .points
            .read()
            .map_err(|_| PointError::LockPoisoned)?;

        let mut result: Vec<_> = points.values().cloned().collect();
        result.sort_by(|a, b| a.id.cmp(&b.id));

        Ok(result)
    }

    pub fn update(&self, id: &str, value: PointValue) -> Result<PointState, PointError> {
        self.update_with_quality(id, value, PointQuality::Good)
    }

    /// 带质量的一次写入。
    ///
    /// 采集侧读失败时要用 `Bad` 推「上次的值」：值本身没变，但上层必须看到
    /// 这个点已经不可信。`update` 是它 `Good` 的简写。
    pub fn update_with_quality(
        &self,
        id: &str,
        value: PointValue,
        quality: PointQuality,
    ) -> Result<PointState, PointError> {
        self.update_with_quality_at(id, value, quality, None)
    }

    /// 带采集侧时间戳的更新：`source_time` 为 `Some` 时用它作为 SourceTimestamp（反映值实际
    /// 被采集的时刻，而非本地接收时刻），为 `None` 时回退本地当前时间。陈旧/缓存样本因此能
    /// 携带真实采集时间，而不是被盖上接收时间。
    pub fn update_with_quality_at(
        &self,
        id: &str,
        value: PointValue,
        quality: PointQuality,
        source_time: Option<SystemTime>,
    ) -> Result<PointState, PointError> {
        validate_value(id, &value)?;

        let mut points = self
            .inner
            .points
            .write()
            .map_err(|_| PointError::LockPoisoned)?;

        let point = points
            .get_mut(id)
            .ok_or_else(|| PointError::NotFound(id.into()))?;

        if std::mem::discriminant(&point.value) != std::mem::discriminant(&value) {
            return Err(PointError::TypeMismatch(id.into()));
        }

        let received_at_mono = Instant::now();
        let received_at_wall = SystemTime::now();
        point.value = value;
        point.quality = quality;
        point.timestamp = source_time.unwrap_or(received_at_wall);
        point.received_at_mono = received_at_mono;
        point.received_at_wall = received_at_wall;
        point.revision += 1;

        let state = point.clone();

        // 在写锁内发送，保持多个写入者的事件发送顺序。
        // broadcast::send 不会等待订阅者处理事件。
        let _ = self
            .inner
            .sender
            .send(RuntimeEvent::PointChanged(PointEvent {
                id: id.into(),
                state: state.clone(),
            }));

        Ok(state)
    }

    /// 仅替换点位当前值的表示形式（数据类型热迁移使用）。
    ///
    /// 保持质量、时间戳与修订号不变，也不广播变更事件；调用方负责确保新旧表示语义等价。
    pub fn replace_value(&self, id: &str, value: PointValue) -> Result<PointState, PointError> {
        validate_value(id, &value)?;

        let mut points = self
            .inner
            .points
            .write()
            .map_err(|_| PointError::LockPoisoned)?;

        let point = points
            .get_mut(id)
            .ok_or_else(|| PointError::NotFound(id.into()))?;

        point.value = value;
        Ok(point.clone())
    }

    pub fn subscribe(&self) -> broadcast::Receiver<RuntimeEvent> {
        self.inner.sender.subscribe()
    }

    pub fn shutdown(&self) {
        let _ = self.inner.sender.send(RuntimeEvent::Shutdown);
    }
}

fn validate_value(id: &str, value: &PointValue) -> Result<(), PointError> {
    match value {
        PointValue::Double(number) if !number.is_finite() => Err(PointError::InvalidValue(
            format!("{id}: Double 不允许 NaN 或 Infinity"),
        )),
        PointValue::DoubleArray(numbers) => {
            if numbers.iter().any(|number| !number.is_finite()) {
                return Err(PointError::InvalidValue(format!(
                    "{id}: Double 数组不允许 NaN 或 Infinity"
                )));
            }
            Ok(())
        }
        PointValue::String(text) => validate_string_value(id, text),
        PointValue::Structure(structure) => validate_structure_value(id, structure, None),
        _ => Ok(()),
    }
}

fn validate_structure_value(
    id: &str,
    structure: &StructureValue,
    parent: Option<&str>,
) -> Result<(), PointError> {
    for field in &structure.fields {
        let path = match parent {
            Some(parent) => format!("{parent}.{}", field.name),
            None => field.name.clone(),
        };
        match &field.value {
            StructureFieldValue::String(text) => {
                validate_string_value(id, text).map_err(|_| {
                    PointError::InvalidValue(format!(
                        "{id}: 结构字段 {path} 的字符串不能包含 NUL 字符"
                    ))
                })?;
            }
            StructureFieldValue::Double(number) if !number.is_finite() => {
                return Err(PointError::InvalidValue(format!(
                    "{id}: 结构字段 {path} 的 Double 不允许 NaN 或 Infinity"
                )));
            }
            StructureFieldValue::DoubleArray(values) if values.iter().any(|v| !v.is_finite()) => {
                return Err(PointError::InvalidValue(format!(
                    "{id}: 结构字段 {path} 的 DoubleArray 不允许 NaN 或 Infinity"
                )));
            }
            StructureFieldValue::Structure(nested) => {
                validate_structure_value(id, nested, Some(&path))?;
            }
            StructureFieldValue::StructureArray(values) => {
                for (index, nested) in values.iter().enumerate() {
                    validate_structure_value(id, nested, Some(&format!("{path}[{index}]")))?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn validate_string_value(id: &str, text: &str) -> Result<(), PointError> {
    if text.contains('\0') {
        return Err(PointError::InvalidValue(format!(
            "{id}: String 不能包含 NUL 字符"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{PointQuality, PointStore, PointValue};
    use std::time::{Duration, SystemTime};

    #[test]
    fn update_with_source_time_uses_acquisition_timestamp() {
        let store = PointStore::new(8);
        store
            .register("Temperature", PointValue::Double(0.0))
            .unwrap();
        // 一小时前采集的陈旧样本：应携带采集时间，而不是被盖上接收时间。
        let before = SystemTime::now();
        let acquired = before - Duration::from_secs(3600);
        let state = store
            .update_with_quality_at(
                "Temperature",
                PointValue::Double(25.0),
                PointQuality::Good,
                Some(acquired),
            )
            .unwrap();
        assert_eq!(state.timestamp, acquired);
        assert!(
            state.received_at_wall >= before,
            "received_at_wall 应记录本进程实际接收墙钟，而不是设备采集时间"
        );
        assert!(
            state.received_at_mono.elapsed() < Duration::from_secs(5),
            "received_at_mono 应记录本地单调接收时刻"
        );
    }

    #[test]
    fn update_without_source_time_falls_back_to_receive_time() {
        let store = PointStore::new(8);
        store
            .register("Temperature", PointValue::Double(0.0))
            .unwrap();
        let before = SystemTime::now();
        let state = store
            .update_with_quality("Temperature", PointValue::Double(25.0), PointQuality::Good)
            .unwrap();
        assert!(state.timestamp >= before);
        assert_eq!(state.timestamp, state.received_at_wall);
        assert!(state.received_at_mono.elapsed() < Duration::from_secs(5));
    }
}
