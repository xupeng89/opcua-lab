use crate::authorization::{take_access_context, unix_millis};
use crate::common::conversion::systemtime_to_ua_datetime;
use comm_core::{
    PointError, PointQuality, PointState, PointStore, PointValue, PointWriteRequest,
    StructureField, StructureFieldValue, StructureValue, WriteBackQueue,
};
use comm_points::PointDataType;
use open62541::{
    CustomDataType, DataSource, DataSourceError, DataSourceReadContext, DataSourceResult,
    DataSourceWriteContext, StructureScalar, StructureScalarKind, ua,
};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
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
        enum_type: Option<CustomDataType>,
        structure: Option<&StructureSpec>,
    ) -> Result<ua::DataValue, DataSourceError> {
        let variant = Self::to_variant(state.value.clone(), enum_type, structure)?;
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

        ctx.set_value(Self::data_value(
            &state,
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
    fn data_value_carries_source_timestamp_and_status() {
        let timestamp = std::time::UNIX_EPOCH + std::time::Duration::from_millis(1_700_000_000_123);
        let state = PointState {
            id: "Temperature".into(),
            value: PointValue::Double(25.0),
            quality: PointQuality::Uncertain,
            timestamp,
            revision: 7,
        };

        let data_value =
            PointDataSource::data_value(&state, None, None).expect("构造 DataValue 失败");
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
