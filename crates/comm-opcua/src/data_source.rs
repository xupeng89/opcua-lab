use crate::authorization::{take_access_context, unix_millis};
use crate::common::conversion::systemtime_to_ua_datetime;
use comm_core::{
    FreshnessPolicy, PointError, PointQuality, PointState, PointStore, PointValue,
    PointWriteRequest, StructureField, StructureFieldValue, StructureValue, WriteBackQueue,
};
use comm_points::{PointConfig, PointDataType, PointsConfig};
use open62541::{
    CustomDataType, DataSource, DataSourceError, DataSourceReadContext, DataSourceResult,
    DataSourceWriteContext, StructureScalar, StructureScalarKind, ua,
};
use std::{
    collections::HashMap,
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

/// 运行计数（外部写入、方法执行与事件触发），由同一进程内所有 Server 实例共享
/// （它们也共享 PointStore）。
#[derive(Default)]
pub struct WriteStats {
    pub accepted: AtomicU64,
    pub rejected: AtomicU64,
    pub method_accepted: AtomicU64,
    pub method_rejected: AtomicU64,
    pub event_triggers: AtomicU64,
}

/// 结构类型在服务端侧的编码规格：已注册的自定义类型 + 字段顺序与标量类型。
#[derive(Clone)]
pub(crate) struct StructureSpec {
    pub(crate) data_type: CustomDataType,
    pub(crate) names: Vec<String>,
    pub(crate) kinds: Vec<StructureScalarKind>,
}

/// 解析客户端发来的 ExtensionObject 结构体字节流（字段顺序与类型来自结构定义）。
fn decode_extension_structure(
    variant: &ua::Variant,
    kinds: &[StructureScalarKind],
) -> Option<Vec<StructureScalar>> {
    let extension = variant.to_scalar::<ua::ExtensionObject>()?;
    let (_, body) = extension.encoded_content_bytestring()?;
    let bytes = body.as_bytes()?;
    let mut offset = 0usize;
    let mut values = Vec::with_capacity(kinds.len());
    for kind in kinds {
        let take = |offset: &mut usize, count: usize| {
            let end = offset.checked_add(count)?;
            let slice = bytes.get(*offset..end)?;
            *offset = end;
            Some(slice)
        };
        let value = match kind {
            StructureScalarKind::Boolean => StructureScalar::Boolean(take(&mut offset, 1)?[0] != 0),
            StructureScalarKind::Int32 | StructureScalarKind::Enum => {
                StructureScalar::Int32(i32::from_le_bytes(take(&mut offset, 4)?.try_into().ok()?))
            }
            StructureScalarKind::Int64 => {
                StructureScalar::Int64(i64::from_le_bytes(take(&mut offset, 8)?.try_into().ok()?))
            }
            StructureScalarKind::Double => {
                StructureScalar::Double(f64::from_le_bytes(take(&mut offset, 8)?.try_into().ok()?))
            }
            StructureScalarKind::String => {
                let length = i32::from_le_bytes(take(&mut offset, 4)?.try_into().ok()?);
                if length <= 0 {
                    StructureScalar::String(String::new())
                } else {
                    let raw = take(&mut offset, usize::try_from(length).ok()?)?;
                    StructureScalar::String(std::str::from_utf8(raw).ok()?.to_owned())
                }
            }
        };
        values.push(value);
    }
    Some(values)
}

impl StructureSpec {
    /// 配置数据类型 → 结构标量类型；支持内置标量与配置内枚举（按 Int32 编码）。
    pub(crate) fn kind_for(data_type: PointDataType) -> Option<StructureScalarKind> {
        match data_type {
            PointDataType::Boolean => Some(StructureScalarKind::Boolean),
            PointDataType::Int32 => Some(StructureScalarKind::Int32),
            PointDataType::Int64 => Some(StructureScalarKind::Int64),
            PointDataType::Double => Some(StructureScalarKind::Double),
            PointDataType::String => Some(StructureScalarKind::String),
            PointDataType::Enum => Some(StructureScalarKind::Enum),
            _ => None,
        }
    }

    /// 内部值 → 按类型定义顺序排列的标量列表；字段缺失/类型不匹配返回 `None`。
    pub(crate) fn scalars_from_value(
        &self,
        value: &StructureValue,
    ) -> Option<Vec<StructureScalar>> {
        if value.fields.len() != self.names.len() {
            return None;
        }
        self.names
            .iter()
            .zip(&self.kinds)
            .map(|(name, kind)| {
                let field = value.fields.iter().find(|field| &field.name == name)?;
                match (kind, &field.value) {
                    (StructureScalarKind::Boolean, StructureFieldValue::Boolean(v)) => {
                        Some(StructureScalar::Boolean(*v))
                    }
                    (StructureScalarKind::Int32, StructureFieldValue::Int32(v)) => {
                        Some(StructureScalar::Int32(*v))
                    }
                    (StructureScalarKind::Int64, StructureFieldValue::Int64(v)) => {
                        Some(StructureScalar::Int64(*v))
                    }
                    (StructureScalarKind::Double, StructureFieldValue::Double(v)) => {
                        Some(StructureScalar::Double(*v))
                    }
                    (StructureScalarKind::String, StructureFieldValue::String(v)) => {
                        Some(StructureScalar::String(v.clone()))
                    }
                    (StructureScalarKind::Enum, StructureFieldValue::Int32(v)) => {
                        Some(StructureScalar::Int32(*v))
                    }
                    _ => None,
                }
            })
            .collect()
    }

    /// 标量列表 → 内部结构值（按类型定义顺序填字段名）。
    pub(crate) fn value_from_scalars(&self, scalars: &[StructureScalar]) -> Option<StructureValue> {
        if scalars.len() != self.names.len() {
            return None;
        }
        let fields = self
            .names
            .iter()
            .zip(scalars)
            .map(|(name, scalar)| StructureField {
                name: name.clone(),
                value: match scalar {
                    StructureScalar::Boolean(v) => StructureFieldValue::Boolean(*v),
                    StructureScalar::Int32(v) => StructureFieldValue::Int32(*v),
                    StructureScalar::Int64(v) => StructureFieldValue::Int64(*v),
                    StructureScalar::Double(v) => StructureFieldValue::Double(*v),
                    StructureScalar::String(v) => StructureFieldValue::String(v.clone()),
                },
            })
            .collect();
        Some(StructureValue { fields })
    }
}

fn structure_scalars_contain_nul(scalars: &[StructureScalar]) -> bool {
    scalars
        .iter()
        .any(|scalar| matches!(scalar, StructureScalar::String(text) if text.contains('\0')))
}

fn structure_scalars_have_non_finite(scalars: &[StructureScalar]) -> bool {
    scalars
        .iter()
        .any(|scalar| matches!(scalar, StructureScalar::Double(number) if !number.is_finite()))
}

/// 所有点位 ID → 解析后的陈旧策略；热重载换内容而不重建节点/会话。
pub(crate) type FreshnessTableSlot = Arc<RwLock<HashMap<String, FreshnessPolicy>>>;

/// 解析单个点位的陈旧策略：点位 > 数据源块 > 全局 > 默认。
pub(crate) fn policy_for_point(point: &PointConfig, global: FreshnessPolicy) -> FreshnessPolicy {
    let global_ms = u64::try_from(global.stale_after().as_millis()).unwrap_or(u64::MAX);
    let stale_after_ms = point.resolve_stale_after_ms(Some(global_ms));
    FreshnessPolicy::from_millis(stale_after_ms).unwrap_or(global)
}

fn freshness_map(
    points: &PointsConfig,
    global: FreshnessPolicy,
) -> HashMap<String, FreshnessPolicy> {
    points
        .points
        .iter()
        .map(|point| (point.id.clone(), policy_for_point(point, global)))
        .collect()
}

pub(crate) fn build_freshness_table(
    points: &PointsConfig,
    global: FreshnessPolicy,
) -> FreshnessTableSlot {
    Arc::new(RwLock::new(freshness_map(points, global)))
}

/// 热重载后替换所有点位策略；不改 `PointState.received_at_*`，已有样本按本地接收时间继续计时。
pub(crate) fn refresh_freshness_table(
    slot: &FreshnessTableSlot,
    points: &PointsConfig,
    global: FreshnessPolicy,
) {
    let next = freshness_map(points, global);
    *slot.write().unwrap_or_else(|err| err.into_inner()) = next;
}

/// 按本地单调接收时间判定对外上报质量；陈旧只将 Good 降为 Uncertain，Bad 保持不变。
fn reported_quality(state: &PointState, policy: FreshnessPolicy, now: Instant) -> PointQuality {
    let elapsed = now.saturating_duration_since(state.received_at_mono);
    policy.classify_elapsed(elapsed).degrade(state.quality)
}

pub struct PointDataSource {
    pub point_id: String,
    pub node_id: ua::NodeId,
    pub store: PointStore,
    pub write_stats: Arc<WriteStats>,
    /// 非空时，成功写入会在落库后进入回写队列，由现场设备侧下发。
    pub write_back: Option<WriteBackQueue>,
    pub(crate) history: crate::server::history::HistorySlot,
    /// 枚举点位的自定义 DataType：读值/类型校验需要以该类型编码 Int32。
    pub enum_type: Option<CustomDataType>,
    /// 结构点位的编码规格：读值/写入按已注册 Structure DataType 布局编解码。
    pub(crate) structure: Option<StructureSpec>,
    /// 跨代共享的逐点陈旧策略槽，由热更新整体刷新。
    pub(crate) freshness: FreshnessTableSlot,
    /// 槽内暂未包含该点位时（例如增量更新窗口内新建节点）的回退策略。
    pub(crate) default_freshness: FreshnessPolicy,
}

/// 把内部点位值转成 UA Variant；字符串含 NUL 等非法内容时返回 `None`。
pub(crate) fn point_value_variant(value: &PointValue) -> Option<ua::Variant> {
    let variant = match value {
        PointValue::Boolean(v) => ua::Variant::scalar(ua::Boolean::new(*v)),
        PointValue::Int32(v) => ua::Variant::scalar(ua::Int32::new(*v)),
        PointValue::Int64(v) => ua::Variant::scalar(ua::Int64::new(*v)),
        PointValue::Double(v) => ua::Variant::scalar(ua::Double::new(*v)),
        PointValue::String(v) => ua::Variant::scalar(ua::String::new(v).ok()?),
        PointValue::DoubleArray(values) => {
            let items = values
                .iter()
                .copied()
                .map(ua::Double::new)
                .collect::<Vec<_>>();
            ua::Variant::array(ua::Array::from_slice(&items))
        }
        PointValue::Int32Array(values) => {
            let items = values
                .iter()
                .copied()
                .map(ua::Int32::new)
                .collect::<Vec<_>>();
            ua::Variant::array(ua::Array::from_slice(&items))
        }
        // 结构体需要自定义 Structure DataType 的类型布局（由 PointDataSource 的
        // 结构类型句柄构造）；通用点值转换不处理。
        PointValue::Structure(_) => return None,
    };

    Some(variant)
}

fn audit_line(
    user: &str,
    role: &str,
    session: &str,
    point: &str,
    value: &str,
    accepted: bool,
    error: Option<&str>,
) -> String {
    let timestamp = unix_millis();
    let result = if accepted { "accepted" } else { "rejected" };
    let mut line = format!(
        "[WriteAudit] ts={timestamp} user={user} role={role} session={session} point={point} value={value} result={result}"
    );

    if let Some(error) = error {
        line.push_str(&format!(" error={error}"));
    }

    line
}

impl PointDataSource {
    fn error(code: ua::StatusCode) -> DataSourceError {
        DataSourceError::from_status_code(code)
    }

    fn map_point_error(error: PointError) -> DataSourceError {
        let status = match error {
            PointError::NotFound(_) => ua::StatusCode::BADNODEIDUNKNOWN,
            PointError::NotWritable(_) => ua::StatusCode::BADNOTWRITABLE,
            PointError::OutOfRange { .. } => ua::StatusCode::BADOUTOFRANGE,
            PointError::TypeMismatch(_) => ua::StatusCode::BADTYPEMISMATCH,
            PointError::InvalidValue(_) => ua::StatusCode::BADINVALIDARGUMENT,
            _ => ua::StatusCode::BADINTERNALERROR,
        };

        Self::error(status)
    }

    /// 把内部质量映射成 UA 状态码。只写值、不写状态时 open62541 一律按 Good 上报，
    /// 采集侧标记为 Bad/Uncertain 的点位就会被客户端当成可信实时值。
    pub(crate) fn quality_status(quality: PointQuality) -> ua::StatusCode {
        match quality {
            PointQuality::Good => ua::StatusCode::GOOD,
            PointQuality::Uncertain => ua::StatusCode::UNCERTAIN,
            PointQuality::Bad => ua::StatusCode::BAD,
        }
    }

    fn to_variant(
        value: PointValue,
        enum_type: Option<CustomDataType>,
        structure: Option<&StructureSpec>,
    ) -> Result<ua::Variant, DataSourceError> {
        if let (Some(spec), PointValue::Structure(structure_value)) = (structure, &value) {
            let scalars = spec
                .scalars_from_value(structure_value)
                .ok_or_else(|| Self::error(ua::StatusCode::BADTYPEMISMATCH))?;
            return spec
                .data_type
                .structure_variant(&spec.kinds, &scalars)
                .map_err(|_| Self::error(ua::StatusCode::BADTYPEMISMATCH));
        }
        if let (Some(data_type), PointValue::Int32(raw)) = (enum_type, &value) {
            return Ok(data_type.int32_variant(*raw));
        }
        point_value_variant(&value).ok_or_else(|| Self::error(ua::StatusCode::BADINVALIDARGUMENT))
    }

    /// 构造读回值：状态 + 数据源时间戳。
    ///
    /// 时间戳取采集侧写入 `PointStore` 的时刻，不是 Server 响应时刻；
    /// 客户端据此判断数据在链路上停留了多久。
    fn data_value(
        state: &PointState,
        quality: PointQuality,
        enum_type: Option<CustomDataType>,
        structure: Option<&StructureSpec>,
    ) -> Result<ua::DataValue, DataSourceError> {
        let variant = Self::to_variant(state.value.clone(), enum_type, structure)?;
        let status = Self::quality_status(quality);
        let mut data_value = ua::DataValue::new(variant).with_status(&status);

        if let Some(source_timestamp) = systemtime_to_ua_datetime(state.timestamp) {
            data_value = data_value.with_source_timestamp(&source_timestamp);
        }

        Ok(data_value)
    }

    fn from_variant(
        variant: &ua::Variant,
        expected: &PointValue,
        structure: Option<&StructureSpec>,
    ) -> Result<PointValue, DataSourceError> {
        let mismatch = || Self::error(ua::StatusCode::BADTYPEMISMATCH);

        match expected {
            PointValue::Boolean(_) => {
                let v = variant.to_scalar::<ua::Boolean>().ok_or_else(mismatch)?;
                Ok(PointValue::Boolean(v.value()))
            }

            PointValue::Int32(_) => {
                // 服务端会把外部写入的 Int32 自动调整成自定义枚举类型；
                // 两种编码都按 4 字节整数读取。
                let value = variant.to_enum_i32().ok_or_else(mismatch)?;
                Ok(PointValue::Int32(value))
            }

            PointValue::Int64(_) => {
                let v = variant.to_scalar::<ua::Int64>().ok_or_else(mismatch)?;
                Ok(PointValue::Int64(v.value()))
            }

            PointValue::Double(_) => {
                let v = variant.to_scalar::<ua::Double>().ok_or_else(mismatch)?;
                let value = v.value();

                if !value.is_finite() {
                    return Err(Self::error(ua::StatusCode::BADOUTOFRANGE));
                }

                Ok(PointValue::Double(value))
            }

            PointValue::String(_) => {
                let v = variant.to_scalar::<ua::String>().ok_or_else(mismatch)?;

                let value = v
                    .as_str()
                    .ok_or_else(|| Self::error(ua::StatusCode::BADINVALIDARGUMENT))?;
                if value.contains('\0') {
                    return Err(Self::error(ua::StatusCode::BADINVALIDARGUMENT));
                }

                Ok(PointValue::String(value.to_owned()))
            }

            PointValue::DoubleArray(_) => {
                let values = variant.to_array::<ua::Double>().ok_or_else(mismatch)?;
                let numbers = values.iter().map(|v| v.value()).collect::<Vec<f64>>();

                if numbers.iter().any(|value| !value.is_finite()) {
                    return Err(Self::error(ua::StatusCode::BADOUTOFRANGE));
                }

                Ok(PointValue::DoubleArray(numbers))
            }

            PointValue::Int32Array(_) => {
                let values = variant.to_array::<ua::Int32>().ok_or_else(mismatch)?;
                Ok(PointValue::Int32Array(
                    values.iter().map(|v| v.value()).collect::<Vec<i32>>(),
                ))
            }

            PointValue::Structure(_) => {
                let spec = structure.ok_or_else(mismatch)?;
                let scalars = spec
                    .data_type
                    .read_structure(variant, &spec.kinds)
                    .or_else(|| decode_extension_structure(variant, &spec.kinds))
                    .ok_or_else(mismatch)?;
                if structure_scalars_contain_nul(&scalars) {
                    return Err(Self::error(ua::StatusCode::BADINVALIDARGUMENT));
                }
                if structure_scalars_have_non_finite(&scalars) {
                    return Err(Self::error(ua::StatusCode::BADOUTOFRANGE));
                }
                spec.value_from_scalars(&scalars)
                    .map(PointValue::Structure)
                    .ok_or_else(mismatch)
            }
        }
    }
}

impl DataSource for PointDataSource {
    fn read(&mut self, ctx: &mut DataSourceReadContext) -> DataSourceResult {
        let state = self
            .store
            .get(&self.point_id)
            .map_err(Self::map_point_error)?;
        let policy = self
            .freshness
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .get(&self.point_id)
            .copied()
            .unwrap_or(self.default_freshness);
        let quality = reported_quality(&state, policy, Instant::now());

        ctx.set_value(Self::data_value(
            &state,
            quality,
            self.enum_type,
            self.structure.as_ref(),
        )?);

        Ok(())
    }

    fn write(&mut self, ctx: &mut DataSourceWriteContext) -> DataSourceResult {
        let access = take_access_context(&self.node_id);
        let mut parsed_value = None;
        let result = self.write_inner(ctx, &mut parsed_value);
        let error = result.as_ref().err().map(ToString::to_string);

        comm_core::log_out!(
            "{}",
            audit_line(
                access
                    .as_ref()
                    .map_or("anonymous", |access| access.username.as_str()),
                access.as_ref().map_or("-", |access| access.role.as_str()),
                access
                    .as_ref()
                    .map_or("-", |access| access.session_id.as_str()),
                &self.point_id,
                parsed_value.as_deref().unwrap_or("<invalid>"),
                result.is_ok(),
                error.as_deref(),
            )
        );

        let counter = if result.is_ok() {
            &self.write_stats.accepted
        } else {
            &self.write_stats.rejected
        };
        counter.fetch_add(1, Ordering::Relaxed);
        result
    }
}

impl PointDataSource {
    fn write_inner(
        &mut self,
        ctx: &mut DataSourceWriteContext,
        parsed_value: &mut Option<String>,
    ) -> DataSourceResult {
        let current = self
            .store
            .get(&self.point_id)
            .map_err(Self::map_point_error)?;

        let variant = ctx
            .value()
            .value()
            .ok_or_else(|| Self::error(ua::StatusCode::BADTYPEMISMATCH))?;

        let value = Self::from_variant(variant, &current.value, self.structure.as_ref())?;
        *parsed_value = Some(format!("{value:?}"));

        let state = self
            .store
            .write_external(&self.point_id, value.clone())
            .map_err(Self::map_point_error)?;
        if self.structure.is_none() {
            crate::server::history::current_store(&self.history).record(&self.point_id, &state);
        }

        // 落库成功才下发：设备写失败时上层至少还能看到「写入已被接受」的审计与历史。
        if let Some(queue) = &self.write_back {
            queue.push(PointWriteRequest {
                point_id: self.point_id.clone(),
                value,
            });
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{PointDataSource, audit_line};
    use comm_core::{PointQuality, PointState, PointValue};
    use open62541::ua;

    #[test]
    fn reported_quality_uses_monotonic_receive_time_and_degrades_only_good() {
        use super::reported_quality;
        use comm_core::FreshnessPolicy;
        use std::time::{Duration, Instant};

        let policy = FreshnessPolicy::from_millis(1_000).expect("策略有效");
        let now = Instant::now();
        let mut state = PointState {
            id: "Temperature".into(),
            value: PointValue::Double(25.0),
            quality: PointQuality::Good,
            // 设备源时间很旧也不应单独触发陈旧：判据只用本地单调接收时间。
            timestamp: std::time::UNIX_EPOCH,
            received_at_mono: now - Duration::from_millis(1_500),
            received_at_wall: std::time::UNIX_EPOCH,
            revision: 1,
        };
        assert_eq!(
            reported_quality(&state, policy, now),
            PointQuality::Uncertain,
            "超过阈值且原质量 Good 应降为 Uncertain，值本身不改"
        );
        state.quality = PointQuality::Bad;
        assert_eq!(
            reported_quality(&state, policy, now),
            PointQuality::Bad,
            "陈旧不能把 Bad 恢复为 Uncertain"
        );

        state.quality = PointQuality::Good;
        state.received_at_mono = now - Duration::from_millis(1_000);
        assert_eq!(
            reported_quality(&state, policy, now),
            PointQuality::Good,
            "elapsed 等于阈值仍是 Fresh"
        );
        state.received_at_mono = now;
        state.timestamp = std::time::UNIX_EPOCH;
        assert_eq!(
            reported_quality(&state, policy, now),
            PointQuality::Good,
            "新到达样本即使源时间很旧也按本地接收时间重新计时"
        );
    }

    #[test]
    fn source_clock_skew_and_near_threshold_use_local_monotonic_receive_time() {
        use super::reported_quality;
        use comm_core::FreshnessPolicy;
        use std::time::{Duration, Instant, SystemTime};

        let policy = FreshnessPolicy::from_millis(1_000).expect("策略有效");
        let now = Instant::now();
        let future_wall = SystemTime::now() + Duration::from_secs(3_600);
        let old_wall = SystemTime::now() - Duration::from_secs(3_600);
        let state = |timestamp, received_at_mono, quality| PointState {
            id: "Temperature".into(),
            value: PointValue::Double(25.0),
            quality,
            timestamp,
            received_at_mono,
            received_at_wall: timestamp,
            revision: 1,
        };

        // 设备源时间在 1h 后，但本地接收已超过阈值：仍按本地单调时间判陈旧。
        let ahead_old = state(
            future_wall,
            now - Duration::from_millis(1_001),
            PointQuality::Good,
        );
        assert_eq!(
            reported_quality(&ahead_old, policy, now),
            PointQuality::Uncertain
        );

        // 采样周期贴近阈值：elapsed 为 999ms / 1000ms 都 Fresh，即使源时间是 1h 前。
        for elapsed_ms in [999, 1_000] {
            let near = state(
                old_wall,
                now - Duration::from_millis(elapsed_ms),
                PointQuality::Good,
            );
            assert_eq!(
                reported_quality(&near, policy, now),
                PointQuality::Good,
                "elapsed={elapsed_ms}ms 不应误判为陈旧"
            );
        }

        // 断线 Bad 在本地计时超过阈值后仍是 Bad，不会被陈旧规则改成 Uncertain。
        let bad_stale = state(
            old_wall,
            now - Duration::from_millis(5_000),
            PointQuality::Bad,
        );
        assert_eq!(reported_quality(&bad_stale, policy, now), PointQuality::Bad);

        // 新 Good 样本即使携带旧源时间（回拨/断线缓存），到达即按本地接收重新计时。
        let cached_good = state(old_wall, now, PointQuality::Good);
        assert_eq!(
            reported_quality(&cached_good, policy, now),
            PointQuality::Good
        );
    }

    #[test]
    fn data_value_carries_source_timestamp_and_status() {
        let timestamp = std::time::UNIX_EPOCH + std::time::Duration::from_millis(1_700_000_000_123);
        let state = PointState {
            id: "Temperature".into(),
            value: PointValue::Double(25.0),
            quality: PointQuality::Uncertain,
            timestamp,
            received_at_mono: std::time::Instant::now(),
            received_at_wall: timestamp,
            revision: 7,
        };

        let data_value = PointDataSource::data_value(&state, state.quality, None, None)
            .expect("构造 DataValue 失败");
        let source_timestamp = data_value.source_timestamp().expect("缺少 SourceTimestamp");
        let expected = i128::try_from(
            timestamp
                .duration_since(std::time::UNIX_EPOCH)
                .expect("时间早于 epoch")
                .as_nanos(),
        )
        .expect("纳秒超出 i128");

        assert_eq!(source_timestamp.as_unix_timestamp_nanos(), expected);
        assert_eq!(data_value.status(), Some(ua::StatusCode::UNCERTAIN));
    }

    #[test]
    fn quality_maps_to_ua_status_code() {
        assert_eq!(
            PointDataSource::quality_status(PointQuality::Good),
            ua::StatusCode::GOOD
        );
        assert_eq!(
            PointDataSource::quality_status(PointQuality::Uncertain),
            ua::StatusCode::UNCERTAIN
        );
        assert_eq!(
            PointDataSource::quality_status(PointQuality::Bad),
            ua::StatusCode::BAD
        );
    }

    #[test]
    fn writes_reject_embedded_nul_strings() {
        let mut raw = open62541_sys::UA_String {
            length: 0,
            data: std::ptr::null_mut(),
        };
        let status = unsafe { open62541_sys::UA_ByteString_allocBuffer(&mut raw, 3) };
        assert_eq!(status, open62541_sys::UA_STATUSCODE_GOOD);
        unsafe {
            std::ptr::copy_nonoverlapping(b"a\0b".as_ptr(), raw.data, 3);
        }
        let string = unsafe { <ua::String as open62541::DataType>::from_raw(raw) };
        let variant = ua::Variant::scalar(string);
        let result =
            PointDataSource::from_variant(&variant, &PointValue::String(String::new()), None);
        assert!(result.is_err(), "含 NUL 的字符串写入应被拒绝");

        assert!(super::structure_scalars_contain_nul(&[
            super::StructureScalar::String("ok".into()),
            super::StructureScalar::String("bad\0text".into()),
        ]));
        assert!(!super::structure_scalars_contain_nul(&[
            super::StructureScalar::String("ok".into()),
            super::StructureScalar::Boolean(true),
        ]));
    }

    #[test]
    fn structure_scalars_reject_non_finite_doubles() {
        assert!(super::structure_scalars_have_non_finite(&[
            super::StructureScalar::Double(f64::NAN),
        ]));
        assert!(super::structure_scalars_have_non_finite(&[
            super::StructureScalar::Double(f64::INFINITY),
        ]));
        assert!(!super::structure_scalars_have_non_finite(&[
            super::StructureScalar::Double(1.5),
            super::StructureScalar::Int32(2),
        ]));
    }

    #[test]
    fn audit_line_includes_user_point_value_and_result() {
        let accepted = audit_line(
            "operator",
            "operator",
            "session-1",
            "Temperature",
            "Double(42.0)",
            true,
            None,
        );
        assert!(accepted.starts_with("[WriteAudit] ts="));
        assert!(accepted.contains("user=operator"));
        assert!(accepted.contains("role=operator"));
        assert!(accepted.contains("point=Temperature"));
        assert!(accepted.contains("value=Double(42.0)"));
        assert!(accepted.contains("result=accepted"));

        let rejected = audit_line(
            "operator",
            "operator",
            "session-1",
            "Temperature",
            "Double(200.0)",
            false,
            Some("OutOfRange"),
        );
        assert!(rejected.contains("result=rejected"));
        assert!(rejected.contains("error=OutOfRange"));
    }
}
