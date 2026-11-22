use crate::authorization::{take_access_context, unix_millis};
use comm_core::{PointError, PointQuality, PointStore, PointValue};
use open62541::{
    DataSource, DataSourceError, DataSourceReadContext, DataSourceResult, DataSourceWriteContext,
    ua,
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
    fn quality_status(quality: PointQuality) -> ua::StatusCode {
        match quality {
            PointQuality::Good => ua::StatusCode::GOOD,
            PointQuality::Uncertain => ua::StatusCode::UNCERTAIN,
            PointQuality::Bad => ua::StatusCode::BAD,
        }
    }

    fn to_variant(value: PointValue) -> Result<ua::Variant, DataSourceError> {
        let variant = match value {
            PointValue::Boolean(v) => ua::Variant::scalar(ua::Boolean::new(v)),
            PointValue::Int32(v) => ua::Variant::scalar(ua::Int32::new(v)),
            PointValue::Int64(v) => ua::Variant::scalar(ua::Int64::new(v)),
            PointValue::Double(v) => ua::Variant::scalar(ua::Double::new(v)),
            PointValue::String(v) => {
                let s = ua::String::new(&v)
                    .map_err(|_| Self::error(ua::StatusCode::BADINVALIDARGUMENT))?;

                ua::Variant::scalar(s)
            }
            PointValue::DoubleArray(values) => {
                let items = values.into_iter().map(ua::Double::new).collect::<Vec<_>>();

                ua::Variant::array(ua::Array::from_slice(&items))
            }
            PointValue::Int32Array(values) => {
                let items = values.into_iter().map(ua::Int32::new).collect::<Vec<_>>();

                ua::Variant::array(ua::Array::from_slice(&items))
            }
        };

        Ok(variant)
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
                let v = variant.to_scalar::<ua::Int32>().ok_or_else(mismatch)?;
                Ok(PointValue::Int32(v.value()))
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

        let variant = Self::to_variant(state.value)?;
        let status = Self::quality_status(state.quality);
        ctx.set_value(ua::DataValue::new(variant).with_status(&status));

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

        self.store
            .write_external(&self.point_id, value)
            .map_err(Self::map_point_error)?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{PointDataSource, audit_line};
    use comm_core::PointQuality;
    use open62541::ua;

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
