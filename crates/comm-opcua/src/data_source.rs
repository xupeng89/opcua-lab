use comm_core::{PointError, PointStore, PointValue};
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
    pub store: PointStore,
    pub writable: bool,
    pub write_stats: Arc<WriteStats>,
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
        }
    }
}

impl DataSource for PointDataSource {
    fn read(&mut self, ctx: &mut DataSourceReadContext) -> DataSourceResult {
        let state = self
            .store
            .get(&self.point_id)
            .map_err(Self::map_point_error)?;

        ctx.set_variant(Self::to_variant(state.value)?);

        Ok(())
    }

    fn write(&mut self, ctx: &mut DataSourceWriteContext) -> DataSourceResult {
        let result = self.write_inner(ctx);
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
    fn write_inner(&mut self, ctx: &mut DataSourceWriteContext) -> DataSourceResult {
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

        let state = self
            .store
            .write_external(&self.point_id, value.clone())
            .map_err(Self::map_point_error)?;

        println!(
            "[OPC UA Write → PointStore] {} = {:?}, revision={}",
            self.point_id, value, state.revision
        );

        Ok(())
    }
}
