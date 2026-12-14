use crate::authorization::{take_access_context, unix_millis};
use crate::common::conversion::systemtime_to_ua_datetime;
use comm_core::{
    PointError, PointQuality, PointState, PointStore, PointValue, PointWriteRequest, WriteBackQueue,
};
use open62541::{
    CustomDataType, DataSource, DataSourceError, DataSourceReadContext, DataSourceResult,
    DataSourceWriteContext, ua,
};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

/// 外部写入计数，由同一进程内所有 Server 实例共享（它们也共享 PointStore）。
#[derive(Default)]
pub struct WriteStats {
    pub accepted: AtomicU64,
    pub rejected: AtomicU64,
}

pub struct PointDataSource {
    pub point_id: String,
    pub node_id: ua::NodeId,
    pub store: PointStore,
    pub writable: bool,
    pub write_stats: Arc<WriteStats>,
    /// 非空时，成功写入会在落库后进入回写队列，由现场设备侧下发。
    pub write_back: Option<WriteBackQueue>,
    pub(crate) history: Arc<crate::server::history::HistoryStore>,
    /// 枚举点位的自定义 DataType：读值/类型校验需要以该类型编码 Int32。
    pub enum_type: Option<CustomDataType>,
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
    ) -> Result<ua::Variant, DataSourceError> {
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
        enum_type: Option<CustomDataType>,
    ) -> Result<ua::DataValue, DataSourceError> {
        let variant = Self::to_variant(state.value.clone(), enum_type)?;
        let status = Self::quality_status(state.quality);
        let mut data_value = ua::DataValue::new(variant).with_status(&status);

        if let Some(source_timestamp) = systemtime_to_ua_datetime(state.timestamp) {
            data_value = data_value.with_source_timestamp(&source_timestamp);
        }

        Ok(data_value)
    }

    fn from_variant(
        variant: &ua::Variant,
        expected: &PointValue,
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
        }
    }
}

impl DataSource for PointDataSource {
    fn read(&mut self, ctx: &mut DataSourceReadContext) -> DataSourceResult {
        let state = self
            .store
            .get(&self.point_id)
            .map_err(Self::map_point_error)?;

        ctx.set_value(Self::data_value(&state, self.enum_type)?);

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
        if !self.writable {
            return Err(Self::error(ua::StatusCode::BADNOTWRITABLE));
        }

        let current = self
            .store
            .get(&self.point_id)
            .map_err(Self::map_point_error)?;

        let variant = ctx
            .value()
            .value()
            .ok_or_else(|| Self::error(ua::StatusCode::BADTYPEMISMATCH))?;

        let value = Self::from_variant(variant, &current.value)?;
        *parsed_value = Some(format!("{value:?}"));

        let state = self
            .store
            .write_external(&self.point_id, value.clone())
            .map_err(Self::map_point_error)?;
        self.history.record(&self.point_id, &state);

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
    fn data_value_carries_source_timestamp_and_status() {
        let timestamp = std::time::UNIX_EPOCH + std::time::Duration::from_millis(1_700_000_000_123);
        let state = PointState {
            id: "Temperature".into(),
            value: PointValue::Double(25.0),
            quality: PointQuality::Uncertain,
            timestamp,
            revision: 7,
        };

        let data_value = PointDataSource::data_value(&state, None).expect("构造 DataValue 失败");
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
