//! 协议无关的工业点位领域原语。
//!
//! 访问能力（[`AccessLevel`] / [`UserAccessLevel`]）、工程单位（[`EngineeringUnit`]）、
//! 工程量程（[`EngineeringRange`]）与写入限制（[`WriteLimits`]）描述点位的工业语义，
//! 不依赖任何通信协议。`comm-core` 依赖并重导出这些类型，通信适配器只负责把领域语义
//! 映射为各自协议的类型，不重复实现规则。

use crate::points::{PointAccess, PointDataType, PointIoType};
use serde::{Deserialize, Serialize};

/// UNECE CEFACT 单位码命名空间：OPC UA `EUInformation.namespaceUri` 在 `unitId > 0` 时使用。
pub const ENGINEERING_UNIT_NAMESPACE_URI: &str = "http://www.opcfoundation.org/UA/units/un/cefact";

/// 点位允许具备的访问能力（对应 OPC UA `AccessLevel` 的 CurrentRead / CurrentWrite 位）。
///
/// 它由点位配置的 `access` 决定，描述“这个点位允许具备什么访问能力”，
/// 与某个登录用户的实际权限（[`UserAccessLevel`]）分离。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessLevel {
    pub read: bool,
    pub write: bool,
}

impl AccessLevel {
    /// 不可读写。
    pub const NONE: Self = Self {
        read: false,
        write: false,
    };
    /// 只读。
    pub const READ_ONLY: Self = Self {
        read: true,
        write: false,
    };
    /// 可读写。
    pub const READ_WRITE: Self = Self {
        read: true,
        write: true,
    };

    /// 由配置层 `access` 得到点位访问能力。
    #[must_use]
    pub const fn from_point_access(access: PointAccess) -> Self {
        match access {
            PointAccess::ReadOnly => Self::READ_ONLY,
            PointAccess::ReadWrite => Self::READ_WRITE,
        }
    }

    /// 是否允许读。
    #[must_use]
    pub const fn can_read(self) -> bool {
        self.read
    }

    /// 是否允许写。
    #[must_use]
    pub const fn can_write(self) -> bool {
        self.write
    }

    /// OPC UA `AccessLevel` 位：CurrentRead = 0x01，CurrentWrite = 0x02。
    #[must_use]
    pub const fn bits(self) -> u8 {
        let mut bits = 0;
        if self.read {
            bits |= 0x01;
        }
        if self.write {
            bits |= 0x02;
        }
        bits
    }

    /// 从 OPC UA `AccessLevel` 位还原（只保留读写位）。
    #[must_use]
    pub const fn from_bits(bits: u8) -> Self {
        Self {
            read: bits & 0x01 != 0,
            write: bits & 0x02 != 0,
        }
    }
}

/// 当前用户实际拥有的访问能力：点位访问能力 ∩ 角色权限（对应 OPC UA `UserAccessLevel`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserAccessLevel {
    pub read: bool,
    pub write: bool,
}

impl UserAccessLevel {
    /// 无任何权限。
    pub const NONE: Self = Self {
        read: false,
        write: false,
    };

    /// 按点位访问能力与角色规则计算当前用户的有效访问能力。
    ///
    /// 只读点位即使角色允许写也不具备写能力；未配置角色规则时 `allowed = true`。
    #[must_use]
    pub const fn from_access_and_roles(
        access: AccessLevel,
        role_allows_read: bool,
        role_allows_write: bool,
    ) -> Self {
        Self {
            read: access.read && role_allows_read,
            write: access.write && role_allows_write,
        }
    }

    /// 是否允许读。
    #[must_use]
    pub const fn can_read(self) -> bool {
        self.read
    }

    /// 是否允许写。
    #[must_use]
    pub const fn can_write(self) -> bool {
        self.write
    }

    /// OPC UA `UserAccessLevel` 位：CurrentRead = 0x01，CurrentWrite = 0x02。
    #[must_use]
    pub const fn bits(self) -> u8 {
        let mut bits = 0;
        if self.read {
            bits |= 0x01;
        }
        if self.write {
            bits |= 0x02;
        }
        bits
    }
}

/// 工程单位：显示名称 + 可选单位编码（UNECE CEFACT Common Code）+ 编码所属命名空间。
///
/// 仅作为点位元数据（OPC UA `EUInformation`）暴露与展示，**不做任何自动单位换算**。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineeringUnit {
    /// 单位显示名称，如 `°C`、`bar`、`m³/h`。
    pub display_name: String,
    /// UNECE 单位编码，如 `°C` = 4408652；0 表示未指定编码。
    pub code: i32,
    /// 单位编码所属命名空间 URI；未显式指定时 `code > 0` 使用 UNECE CEFACT URI，否则为空。
    pub namespace_uri: Option<String>,
}

impl EngineeringUnit {
    /// 按显示名称与单位编码构造；编码为正时自动带 UNECE CEFACT 命名空间。
    #[must_use]
    pub fn new(display_name: impl Into<String>, code: i32) -> Self {
        let namespace_uri = (code > 0).then(|| ENGINEERING_UNIT_NAMESPACE_URI.to_owned());
        Self {
            display_name: display_name.into(),
            code,
            namespace_uri,
        }
    }

    /// 显式指定命名空间 URI 构造（用于自定义单位编码命名空间）。
    #[must_use]
    pub fn with_namespace(
        display_name: impl Into<String>,
        code: i32,
        namespace_uri: Option<String>,
    ) -> Self {
        Self {
            display_name: display_name.into(),
            code,
            namespace_uri,
        }
    }

    /// 是否带单位编码。
    #[must_use]
    pub const fn has_code(&self) -> bool {
        self.code > 0
    }

    /// OPC UA `EUInformation.namespaceUri` 文本：未指定命名空间时为空字符串。
    #[must_use]
    pub fn namespace_uri_or_empty(&self) -> &str {
        self.namespace_uri.as_deref().unwrap_or("")
    }
}

/// 工程量程：工业测量或控制量的工程范围（映射为 OPC UA `EURange`）。
///
/// 仅描述工程量程，不参与外部写入校验；写入范围由 [`WriteLimits`] 独立描述。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineeringRange {
    pub low: f64,
    pub high: f64,
}

impl EngineeringRange {
    /// 构造工程量程。
    #[must_use]
    pub const fn new(low: f64, high: f64) -> Self {
        Self { low, high }
    }

    /// 上下限均为有限数且 `low <= high`。
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.low.is_finite() && self.high.is_finite() && self.low <= self.high
    }

    /// 数值是否落在工程量程内（含边界）。
    #[must_use]
    pub fn contains(&self, value: f64) -> bool {
        value.is_finite() && value >= self.low && value <= self.high
    }
}

/// 外部写入限制：允许通过通信入口写入的数值范围（含边界）。
///
/// 只对数值标量（`Double` / `Int32` / `Int64`）生效；`String`、`Boolean`、数组、
/// 枚举与结构类型不做数值范围校验。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteLimits {
    pub min: f64,
    pub max: f64,
}

impl WriteLimits {
    /// 构造写入限制。
    #[must_use]
    pub const fn new(min: f64, max: f64) -> Self {
        Self { min, max }
    }

    /// 上下限均为有限数且 `min <= max`。
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.min.is_finite() && self.max.is_finite() && self.min <= self.max
    }

    /// 数值是否允许写入（含边界）。
    #[must_use]
    pub fn allows(&self, number: f64) -> bool {
        number.is_finite() && number >= self.min && number <= self.max
    }
}

/// 判断 `io_type` 与 `data_type` 是否兼容。
///
/// 矩阵在 [`PointIoType::accepts_data_type`] 单点维护：
/// - `AI` / `AO`：数值标量与数值数组（Double / Int32 / Int64 / DoubleArray / Int32Array）；
/// - `DI` / `DO`：Boolean、整数（位/字状态）、Int32Array 与 Enum（多态离散量）。
///
/// 其余组合（如模拟量 + Boolean/String/Enum/结构体、开关量 + Double/String/结构体）
/// 返回不兼容，由配置校验层拒绝。
#[must_use]
pub fn is_io_type_compatible(io_type: PointIoType, data_type: PointDataType) -> bool {
    io_type.accepts_data_type(data_type)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_level_bits_and_role_filtering() {
        assert_eq!(AccessLevel::READ_ONLY.bits(), 1);
        assert_eq!(AccessLevel::READ_WRITE.bits(), 3);
        assert_eq!(AccessLevel::from_bits(3), AccessLevel::READ_WRITE);
        assert!(!AccessLevel::READ_ONLY.can_write());

        let user = UserAccessLevel::from_access_and_roles(AccessLevel::READ_WRITE, true, false);
        assert!(user.can_read());
        assert!(!user.can_write());
        assert_eq!(user.bits(), 1);

        // 只读点位即使角色允许写，也不具备写能力。
        let readonly = UserAccessLevel::from_access_and_roles(AccessLevel::READ_ONLY, true, true);
        assert_eq!(
            readonly,
            UserAccessLevel {
                read: true,
                write: false,
            }
        );
        assert_eq!(UserAccessLevel::NONE.bits(), 0);
    }

    #[test]
    fn engineering_unit_maps_namespace_by_code() {
        let unit = EngineeringUnit::new("°C", 4408652);
        assert_eq!(unit.code, 4408652);
        assert_eq!(
            unit.namespace_uri_or_empty(),
            ENGINEERING_UNIT_NAMESPACE_URI
        );
        assert!(unit.has_code());

        let unnamed = EngineeringUnit::new("rpm", 0);
        assert_eq!(unnamed.namespace_uri, None);
        assert_eq!(unnamed.namespace_uri_or_empty(), "");
        assert!(!unnamed.has_code());

        let custom = EngineeringUnit::with_namespace("x", 7, Some("urn:custom:units".into()));
        assert_eq!(custom.namespace_uri_or_empty(), "urn:custom:units");
    }

    #[test]
    fn engineering_range_and_write_limits_validate_bounds() {
        let range = EngineeringRange::new(0.0, 200.0);
        assert!(range.is_valid());
        assert!(range.contains(0.0));
        assert!(range.contains(200.0));
        assert!(!range.contains(200.1));
        assert!(!EngineeringRange::new(1.0, 0.0).is_valid());
        assert!(!EngineeringRange::new(f64::NAN, 1.0).is_valid());

        let limits = WriteLimits::new(0.0, 150.0);
        assert!(limits.is_valid());
        assert!(limits.allows(150.0));
        assert!(!limits.allows(150.5));
        assert!(!limits.allows(f64::NAN));
        assert!(!WriteLimits::new(2.0, 1.0).is_valid());
    }

    #[test]
    fn io_type_data_type_matrix() {
        use PointDataType::*;
        use PointIoType::*;

        for io_type in [Ai, Ao] {
            for data_type in [Double, Int32, Int64, DoubleArray, Int32Array] {
                assert!(
                    is_io_type_compatible(io_type, data_type),
                    "{io_type:?} 应兼容 {data_type:?}"
                );
            }
            for data_type in [Boolean, String, Enum, Struct, Structure] {
                assert!(
                    !is_io_type_compatible(io_type, data_type),
                    "{io_type:?} 不应兼容 {data_type:?}"
                );
            }
        }

        for io_type in [Di, Do] {
            for data_type in [Boolean, Int32, Int64, Int32Array, Enum] {
                assert!(
                    is_io_type_compatible(io_type, data_type),
                    "{io_type:?} 应兼容 {data_type:?}"
                );
            }
            for data_type in [Double, String, DoubleArray, Struct, Structure] {
                assert!(
                    !is_io_type_compatible(io_type, data_type),
                    "{io_type:?} 不应兼容 {data_type:?}"
                );
            }
        }
    }
}
