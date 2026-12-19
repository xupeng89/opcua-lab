//! Methods 节点注册与“写点位”回调。
//!
//! 每个方法节点对应一个 [`PointWriteMethod`]：同步校验参数、通过
//! `PointStore::write_external` 写入目标点位（与外部 Write 共用可写性/limits 校验），
//! 并在配置了输出参数时返回写入后的值。配置了 `WriteBackQueue` 时，写入成功后会
//! 像普通 OPC UA 写一样入队，供 Modbus/PLC 下游下发。回调直接运行在 open62541
//! 服务线程，只做内存写入，不 await、不持 tokio 锁。
//!
//! 角色控制在 `authorization::get_user_executable_on_object` 中完成；本模块只负责
//! 业务动作与审计。

use crate::authorization::{
    Authorization, MethodAccessContext, method_audit_line, take_method_access_context,
};
use crate::common::conversion::variant_to_string;
use crate::data_source::WriteStats;
use anyhow::{Context, Result};
use comm_config::{
    EnumConfig, MethodArgConfig, MethodArgType, MethodConfig, PointConfig, PointDataType,
    PointsConfig,
};
use comm_core::{PointStore, PointValue, WriteBackQueue};
use open62541::{
    Attributes, DataType as _, MethodCallback, MethodCallbackContext, MethodCallbackError,
    MethodNode, Server, ua,
};
use open62541_sys::{UA_NS0ID_HASCOMPONENT, UA_NS0ID_HASPROPERTY};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, atomic::Ordering},
    time::Instant,
};

use super::history::{HistorySlot, current_store};

/// 注册全部 `[[methods]]` 节点，并把方法节点登记到授权表。
#[allow(clippy::too_many_arguments)]
pub(crate) fn register_methods(
    server: &Server,
    namespace_uris: &[String],
    ns_list: &[u16],
    methods: &[MethodConfig],
    points: &PointsConfig,
    objects: &HashMap<String, (u16, ua::NodeId)>,
    skipped_objects: &HashSet<String>,
    point_store: &PointStore,
    write_stats: &Arc<WriteStats>,
    write_back: Option<&WriteBackQueue>,
    authorization: Option<&Authorization>,
    history: &HistorySlot,
) -> Result<()> {
    for method in methods {
        register_method_node(
            server,
            namespace_uris,
            ns_list,
            method,
            points,
            objects,
            skipped_objects,
            point_store,
            write_stats,
            write_back,
            authorization,
            history,
        )?;
    }
    Ok(())
}

/// 注册单个方法节点（启动装配与增量热更新共用）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn register_method_node(
    server: &Server,
    namespace_uris: &[String],
    ns_list: &[u16],
    method: &MethodConfig,
    points: &PointsConfig,
    objects: &HashMap<String, (u16, ua::NodeId)>,
    skipped_objects: &HashSet<String>,
    point_store: &PointStore,
    write_stats: &Arc<WriteStats>,
    write_back: Option<&WriteBackQueue>,
    authorization: Option<&Authorization>,
    history: &HistorySlot,
) -> Result<()> {
    let points_by_id: HashMap<&str, &PointConfig> = points
        .points
        .iter()
        .map(|point| (point.id.as_str(), point))
        .collect();
    let primary_ns = ns_list[0];

    let Some((parent_ns, parent_node_id)) = objects.get(&method.parent) else {
        if skipped_objects.contains(&method.parent) {
            // 父对象 ns 未暴露；validator 已输出 warning。
            return Ok(());
        }
        anyhow::bail!("找不到方法 {} 的父对象: {}", method.id, method.parent);
    };
    // 方法节点随父对象命名空间注册；不单独声明 ns。
    let ns = *parent_ns;
    let target = points_by_id
        .get(method.target.as_str())
        .with_context(|| format!("找不到方法 {} 的目标点位: {}", method.id, method.target))?;
    if skipped_objects.contains(&target.parent) {
        // 目标点位的父对象未暴露，点位本身也不会注册；方法一并跳过。
        return Ok(());
    }
    if !objects.contains_key(&target.parent) {
        anyhow::bail!(
            "找不到方法 {} 目标点位 {} 的父对象: {}",
            method.id,
            method.target,
            target.parent
        );
    }
    let target_ns = resolve_method_namespace(
        target.namespace.as_deref(),
        primary_ns,
        namespace_uris,
        ns_list,
    );
    match target_ns {
        Some(target_ns) => anyhow::ensure!(
            target_ns == ns,
            "方法 {} 与目标点位 {} 的 namespace 不一致",
            method.id,
            method.target
        ),
        None => {
            // 目标点位 ns 未暴露；validator 已输出 warning。
            return Ok(());
        }
    }

    let input_arguments = build_arguments(&method.input_args)
        .with_context(|| format!("构建方法 {} 输入参数失败", method.id))?;
    let output_arguments = build_arguments(&method.output_args)
        .with_context(|| format!("构建方法 {} 输出参数失败", method.id))?;
    let enum_choices = if target.data_type == PointDataType::Enum {
        Some(enum_choices(target, &points.enums)?)
    } else {
        None
    };
    let fixed_value = method
        .value
        .as_ref()
        .map(|_| fixed_point_value(method, target, &points.enums))
        .transpose()?;

    if let Some(authorization) = authorization {
        anyhow::ensure!(
            authorization.method_role_allowed(&method.role),
            "方法 {} 引用了未配置的角色: {}",
            method.id,
            method.role
        );
    }

    let display_name = ua::LocalizedText::new("zh-CN", &method.display_name)?;
    let node_id = ua::NodeId::string(ns, &method.id);
    let (actual_node_id, _) = server
        .add_method_node(
            MethodNode {
                requested_new_node_id: Some(node_id.clone()),
                parent_node_id: parent_node_id.clone(),
                reference_type_id: ua::NodeId::ns0(UA_NS0ID_HASCOMPONENT),
                browse_name: ua::QualifiedName::new(ns, method.browse_name()),
                attributes: ua::MethodAttributes::default().with_display_name(&display_name),
                input_arguments,
                input_arguments_requested_new_node_id: None,
                output_arguments,
                output_arguments_requested_new_node_id: None,
            },
            PointWriteMethod {
                method_id: method.id.clone(),
                node_id: actual_node_id_for_callback(ns, &method.id),
                target: method.target.clone(),
                target_type: target.data_type,
                fixed_value,
                input_arg: method.input_arg().cloned(),
                output_arg: method.output_arg().cloned(),
                store: point_store.clone(),
                write_stats: Arc::clone(write_stats),
                write_back: write_back.cloned(),
                history: Arc::clone(history),
                enum_choices,
            },
        )
        .with_context(|| format!("注册方法 {} 失败", method.id))?;

    if let Some(authorization) = authorization {
        authorization.register_method(actual_node_id, method);
    }
    Ok(())
}

/// 删除一个方法节点及其 InputArguments / OutputArguments 属性子节点。
pub(crate) fn remove_method_node(
    server: &Server,
    method: &MethodConfig,
    objects: &HashMap<String, (u16, ua::NodeId)>,
    skipped_objects: &HashSet<String>,
    authorization: Option<&Authorization>,
) -> Result<()> {
    let Some((ns, _)) = objects.get(&method.parent) else {
        return Ok(());
    };
    if skipped_objects.contains(&method.parent) {
        return Ok(());
    }
    let node_id = ua::NodeId::string(*ns, &method.id);
    // 只删方法节点的属性子节点（InputArguments/OutputArguments），不碰其他引用。
    if let Ok((references, _)) = server.browse(
        64,
        &ua::BrowseDescription::default()
            .with_node_id(&node_id)
            .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASPROPERTY))
            .with_include_subtypes(true),
    ) {
        for reference in references {
            let child = reference.node_id().node_id().clone();
            let _ = server.delete_node(&child);
        }
    }
    let deleted = server.delete_node_if_exists(&node_id);
    if let Some(authorization) = authorization {
        authorization.unregister_method(&node_id);
    }
    deleted.with_context(|| format!("删除方法 {} 的节点失败", method.id))
}

/// 方法节点所属命名空间的索引；None 表示该 URI 未在端点声明。
/// `default_ns` 仅在方法未显式声明 ns 时使用。
fn resolve_method_namespace(
    namespace: Option<&str>,
    default_ns: u16,
    namespace_uris: &[String],
    ns_list: &[u16],
) -> Option<u16> {
    let Some(uri) = namespace else {
        return Some(default_ns);
    };
    namespace_uris
        .iter()
        .position(|candidate| candidate == uri)
        .map(|index| ns_list[index])
}

/// 回调里用来匹配审计上下文的 NodeId；注册前即可确定（请求 NodeId 固定）。
fn actual_node_id_for_callback(ns: u16, method_id: &str) -> ua::NodeId {
    ua::NodeId::string(ns, method_id)
}

fn build_arguments(args: &[MethodArgConfig]) -> Result<ua::Array<ua::Argument>> {
    let mut arguments = Vec::with_capacity(args.len());

    for arg in args {
        let name = ua::String::new(&arg.name)?;
        let mut argument = ua::Argument::init()
            .with_name(&name)
            .with_data_type(&ua::NodeId::ns0(arg.data_type.ua_data_type_id()))
            .with_value_rank(arg.data_type.value_rank());

        if let Some(description) = arg.description.as_deref() {
            let description = ua::LocalizedText::new("zh-CN", description)?;
            argument = argument.with_description(&description);
        }

        arguments.push(argument);
    }

    Ok(ua::Array::from_slice(&arguments))
}

/// 枚举点位在 Methods 侧的可选值：数值 + 名称 + 展示名。
#[derive(Clone)]
struct EnumChoice {
    value: i32,
    name: String,
    display_name: String,
}

impl EnumChoice {
    fn matches(&self, text: &str) -> bool {
        self.name == text
            || self.name.eq_ignore_ascii_case(text)
            || self.display_name == text
            || self.display_name.eq_ignore_ascii_case(text)
    }
}

fn enum_choices(target: &PointConfig, enums: &[EnumConfig]) -> Result<Vec<EnumChoice>> {
    let enum_name = target
        .enum_type
        .as_deref()
        .with_context(|| format!("枚举点位 {} 缺少 enum_type", target.id))?;
    let enum_config = enums
        .iter()
        .find(|item| item.id == enum_name)
        .with_context(|| format!("找不到枚举类型 {enum_name}"))?;
    Ok(enum_config
        .variants
        .iter()
        .map(|variant| EnumChoice {
            value: variant.value,
            name: variant.name.clone(),
            display_name: variant
                .display_name
                .clone()
                .unwrap_or_else(|| variant.name.clone()),
        })
        .collect())
}

fn fixed_point_value(
    method: &MethodConfig,
    target: &PointConfig,
    enums: &[EnumConfig],
) -> Result<PointValue> {
    let value = method
        .value
        .as_ref()
        .with_context(|| format!("{}: 缺少固定 value", method.id))?;

    let parsed = match target.data_type {
        PointDataType::Boolean => value
            .as_bool()
            .map(PointValue::Boolean)
            .with_context(|| format!("{}: value 必须是 Boolean", method.id))?,
        PointDataType::Int32 => value
            .as_integer()
            .and_then(|number| i32::try_from(number).ok())
            .map(PointValue::Int32)
            .with_context(|| format!("{}: value 超出 Int32 范围", method.id))?,
        PointDataType::Int64 => value
            .as_integer()
            .map(PointValue::Int64)
            .with_context(|| format!("{}: value 必须是 Int64", method.id))?,
        PointDataType::Double => {
            let number = value
                .as_float()
                .or_else(|| value.as_integer().map(|number| number as f64))
                .with_context(|| format!("{}: value 必须是 Double", method.id))?;
            anyhow::ensure!(
                number.is_finite(),
                "{}: value 不能是 NaN/Infinity",
                method.id
            );
            PointValue::Double(number)
        }
        PointDataType::String => value
            .as_str()
            .map(|text| PointValue::String(text.to_owned()))
            .with_context(|| format!("{}: value 必须是 String", method.id))?,
        PointDataType::DoubleArray => {
            let items = value
                .as_array()
                .with_context(|| format!("{}: value 必须是 Double[]", method.id))?;
            let mut numbers = Vec::with_capacity(items.len());
            for item in items {
                let number = item
                    .as_float()
                    .or_else(|| item.as_integer().map(|number| number as f64))
                    .with_context(|| format!("{}: value 元素必须是 Double", method.id))?;
                anyhow::ensure!(
                    number.is_finite(),
                    "{}: value 不能包含 NaN/Infinity",
                    method.id
                );
                numbers.push(number);
            }
            PointValue::DoubleArray(numbers)
        }
        PointDataType::Int32Array => {
            let items = value
                .as_array()
                .with_context(|| format!("{}: value 必须是 Int32[]", method.id))?;
            let mut numbers = Vec::with_capacity(items.len());
            for item in items {
                let number = item
                    .as_integer()
                    .and_then(|number| i32::try_from(number).ok())
                    .with_context(|| format!("{}: value 元素超出 Int32 范围", method.id))?;
                numbers.push(number);
            }
            PointValue::Int32Array(numbers)
        }
        PointDataType::Enum => {
            let enum_name = target
                .enum_type
                .as_deref()
                .with_context(|| format!("枚举点位 {} 缺少 enum_type", target.id))?;
            let enum_config = enums
                .iter()
                .find(|item| item.id == enum_name)
                .with_context(|| format!("找不到枚举类型 {enum_name}"))?;
            let resolved = enum_config
                .resolve_value(value)
                .map_err(anyhow::Error::msg)
                .with_context(|| {
                    format!("{}: value 不是枚举 {} 的合法取值", method.id, enum_name)
                })?;
            PointValue::Int32(resolved)
        }
        other => anyhow::bail!(
            "{}: 目标点位类型 {:?} 不支持 Methods 写入",
            method.id,
            other
        ),
    };

    Ok(parsed)
}

/// 方法执行体：固定值或唯一输入参数 → `PointStore::update` → 可选输出值。
struct PointWriteMethod {
    method_id: String,
    node_id: ua::NodeId,
    target: String,
    target_type: PointDataType,
    fixed_value: Option<PointValue>,
    input_arg: Option<MethodArgConfig>,
    output_arg: Option<MethodArgConfig>,
    store: PointStore,
    write_stats: Arc<WriteStats>,
    write_back: Option<WriteBackQueue>,
    history: HistorySlot,
    /// 枚举目标点位的可选值；非枚举目标为 `None`。
    enum_choices: Option<Vec<EnumChoice>>,
}

impl MethodCallback for PointWriteMethod {
    fn call(&mut self, context: &mut MethodCallbackContext) -> Result<(), MethodCallbackError> {
        let started = Instant::now();
        let access = take_method_access_context(&self.node_id);

        // open62541-rs 的 `input_arguments()` 在“0 个参数但指针不是空数组哨兵”时会
        // 触发其内部 debug_assert。无输入参数的方法不要调用该访问器；有参数的方法
        // 由 open62541 在进入回调前完成个数/类型检查，拿到的就是 1 个参数。
        let input_arguments = self.input_arg.as_ref().map(|_| context.input_arguments());
        let args = input_arguments.map_or_else(|| "-".into(), audit_args);

        let value = match (&self.input_arg, &self.fixed_value) {
            (Some(arg), _) => {
                let Some(input_arguments) = input_arguments else {
                    return self.reject(
                        access.as_ref(),
                        &args,
                        ua::StatusCode::BADARGUMENTSMISSING,
                        "argument-view-missing",
                    );
                };
                let Some(input) = input_arguments.first() else {
                    return self.reject(
                        access.as_ref(),
                        &args,
                        ua::StatusCode::BADARGUMENTSMISSING,
                        "argument-missing",
                    );
                };
                match input_point_value(arg, input, self.target_type, self.enum_choices.as_deref())
                {
                    Ok(value) => value,
                    Err(status) => {
                        return self.reject(access.as_ref(), &args, status, "input-argument");
                    }
                }
            }
            (None, Some(value)) => value.clone(),
            (None, None) => {
                return self.reject(
                    access.as_ref(),
                    &args,
                    ua::StatusCode::BADINTERNALERROR,
                    "missing-action-value",
                );
            }
        };

        // 先校验输出参数能否表示目标值，再落库；避免“已经写入但返回参数失败”
        // 让调用方误以为方法整体失败。
        let output = match &self.output_arg {
            Some(arg) => match output_variant(arg, &value) {
                Ok(output) => Some(output),
                Err(status) => {
                    return self.reject(access.as_ref(), &args, status, "output-argument");
                }
            },
            None => None,
        };

        let state = match self.store.write_external(&self.target, value) {
            Ok(state) => {
                self.write_stats.accepted.fetch_add(1, Ordering::Relaxed);
                state
            }
            Err(error) => {
                self.write_stats.rejected.fetch_add(1, Ordering::Relaxed);
                let status = point_error_status(&error);
                return self.reject(access.as_ref(), &args, status, "point-write");
            }
        };
        current_store(&self.history).record(&self.target, &state);
        if let Some(queue) = &self.write_back {
            queue.push(comm_core::PointWriteRequest {
                point_id: self.target.clone(),
                value: state.value.clone(),
            });
        }

        if let Some(output) = output {
            let Some(slot) = context.output_arguments_mut().first_mut() else {
                return self.reject(
                    access.as_ref(),
                    &args,
                    ua::StatusCode::BADINTERNALERROR,
                    "output-slot-missing",
                );
            };
            *slot = output;
        }

        let elapsed = started.elapsed();
        self.accept(access.as_ref(), &args);
        if elapsed.as_millis() > 100 {
            comm_core::log_out!(
                "[MethodAudit] slow method={} duration_ms={}",
                self.method_id,
                elapsed.as_millis()
            );
        }

        Ok(())
    }
}

impl PointWriteMethod {
    fn accept(&self, access: Option<&MethodAccessContext>, args: &str) {
        self.write_stats
            .method_accepted
            .fetch_add(1, Ordering::Relaxed);
        log_audit(access, &self.method_id, args, "accepted", "-");
    }

    fn reject(
        &self,
        access: Option<&MethodAccessContext>,
        args: &str,
        status: ua::StatusCode,
        reason: &str,
    ) -> Result<(), MethodCallbackError> {
        self.write_stats
            .method_rejected
            .fetch_add(1, Ordering::Relaxed);
        log_audit(
            access,
            &self.method_id,
            args,
            "rejected",
            &format!("{status} ({reason})"),
        );
        Err(MethodCallbackError::from_status_code(status))
    }
}

fn log_audit(
    access: Option<&MethodAccessContext>,
    method_id: &str,
    args: &str,
    result: &str,
    error: &str,
) {
    let (user, role, session) = access.map_or(("<unknown>", "-", "-"), |access| {
        (
            access.username.as_str(),
            access.role.as_str(),
            access.session_id.as_str(),
        )
    });
    comm_core::log_out!(
        "{}",
        method_audit_line(user, role, session, method_id, args, result, error)
    );
}

/// 输入 Variant 先按声明类型校验，再转换为目标点位类型。
fn input_point_value(
    arg: &MethodArgConfig,
    variant: &ua::Variant,
    target_type: PointDataType,
    enum_choices: Option<&[EnumChoice]>,
) -> Result<PointValue, ua::StatusCode> {
    match arg.data_type {
        MethodArgType::Boolean => variant
            .to_scalar::<ua::Boolean>()
            .map(|value| PointValue::Boolean(value.value()))
            .ok_or(ua::StatusCode::BADTYPEMISMATCH),
        MethodArgType::Int32 => {
            let value = variant
                .to_scalar::<ua::Int32>()
                .map(|value| value.value())
                .ok_or(ua::StatusCode::BADTYPEMISMATCH)?;
            if target_type == PointDataType::Enum
                && !enum_choices
                    .is_some_and(|choices| choices.iter().any(|entry| entry.value == value))
            {
                return Err(ua::StatusCode::BADOUTOFRANGE);
            }
            Ok(PointValue::Int32(value))
        }
        MethodArgType::UInt32 => {
            let value = variant
                .to_scalar::<ua::UInt32>()
                .map(|value| value.value())
                .ok_or(ua::StatusCode::BADTYPEMISMATCH)?;
            match target_type {
                PointDataType::Int64 => Ok(PointValue::Int64(i64::from(value))),
                _ => Err(ua::StatusCode::BADTYPEMISMATCH),
            }
        }
        MethodArgType::Int64 => variant
            .to_scalar::<ua::Int64>()
            .map(|value| PointValue::Int64(value.value()))
            .ok_or(ua::StatusCode::BADTYPEMISMATCH),
        MethodArgType::Double => {
            let value = variant
                .to_scalar::<ua::Double>()
                .map(|value| value.value())
                .ok_or(ua::StatusCode::BADTYPEMISMATCH)?;
            if value.is_finite() {
                Ok(PointValue::Double(value))
            } else {
                Err(ua::StatusCode::BADOUTOFRANGE)
            }
        }
        MethodArgType::String => {
            let text = variant
                .to_scalar::<ua::String>()
                .and_then(|value| value.as_str().map(str::to_owned))
                .ok_or(ua::StatusCode::BADTYPEMISMATCH)?;
            if text.contains('\0') {
                return Err(ua::StatusCode::BADINVALIDARGUMENT);
            }
            if target_type == PointDataType::Enum {
                // String 参数写枚举：接受变体名称或 display_name（大小写不敏感）。
                let choices = enum_choices.ok_or(ua::StatusCode::BADTYPEMISMATCH)?;
                let value = choices
                    .iter()
                    .find(|entry| entry.matches(&text))
                    .map(|entry| entry.value)
                    .ok_or(ua::StatusCode::BADINVALIDARGUMENT)?;
                return Ok(PointValue::Int32(value));
            }
            Ok(PointValue::String(text))
        }
        MethodArgType::DoubleArray => {
            let values = variant
                .to_array::<ua::Double>()
                .ok_or(ua::StatusCode::BADTYPEMISMATCH)?;
            let numbers = values.iter().map(|value| value.value()).collect::<Vec<_>>();
            if numbers.iter().any(|value| !value.is_finite()) {
                return Err(ua::StatusCode::BADOUTOFRANGE);
            }
            Ok(PointValue::DoubleArray(numbers))
        }
        MethodArgType::Int32Array => {
            let values = variant
                .to_array::<ua::Int32>()
                .ok_or(ua::StatusCode::BADTYPEMISMATCH)?;
            Ok(PointValue::Int32Array(
                values.iter().map(|value| value.value()).collect(),
            ))
        }
    }
}

/// 目标点位的新值转换为声明输出类型；UInt32 由 Int64 做范围收窄。
fn output_variant(
    arg: &MethodArgConfig,
    value: &PointValue,
) -> Result<ua::Variant, ua::StatusCode> {
    match (arg.data_type, value) {
        (MethodArgType::Boolean, PointValue::Boolean(value)) => {
            Ok(ua::Variant::scalar(ua::Boolean::new(*value)))
        }
        (MethodArgType::Int32, PointValue::Int32(value)) => {
            Ok(ua::Variant::scalar(ua::Int32::new(*value)))
        }
        (MethodArgType::UInt32, PointValue::Int64(value)) => {
            let value = u32::try_from(*value).map_err(|_| ua::StatusCode::BADOUTOFRANGE)?;
            Ok(ua::Variant::scalar(ua::UInt32::new(value)))
        }
        (MethodArgType::Int64, PointValue::Int64(value)) => {
            Ok(ua::Variant::scalar(ua::Int64::new(*value)))
        }
        (MethodArgType::Double, PointValue::Double(value)) => {
            Ok(ua::Variant::scalar(ua::Double::new(*value)))
        }
        (MethodArgType::String, PointValue::String(value)) => ua::String::new(value)
            .map(ua::Variant::scalar)
            .map_err(|_| ua::StatusCode::BADINTERNALERROR),
        (MethodArgType::DoubleArray, PointValue::DoubleArray(values)) => {
            let values = values
                .iter()
                .map(|value| ua::Double::new(*value))
                .collect::<Vec<_>>();
            Ok(ua::Variant::array(ua::Array::from_slice(&values)))
        }
        (MethodArgType::Int32Array, PointValue::Int32Array(values)) => {
            let values = values
                .iter()
                .map(|value| ua::Int32::new(*value))
                .collect::<Vec<_>>();
            Ok(ua::Variant::array(ua::Array::from_slice(&values)))
        }
        _ => Err(ua::StatusCode::BADTYPEMISMATCH),
    }
}

fn point_error_status(error: &comm_core::PointError) -> ua::StatusCode {
    use comm_core::PointError;
    match error {
        PointError::NotFound(_) => ua::StatusCode::BADNODEIDUNKNOWN,
        PointError::NotWritable(_) => ua::StatusCode::BADNOTWRITABLE,
        PointError::TypeMismatch(_) => ua::StatusCode::BADTYPEMISMATCH,
        PointError::OutOfRange { .. } => ua::StatusCode::BADOUTOFRANGE,
        PointError::InvalidValue(_) => ua::StatusCode::BADINVALIDARGUMENT,
        _ => ua::StatusCode::BADINTERNALERROR,
    }
}

fn audit_args(arguments: &[ua::Variant]) -> String {
    if arguments.is_empty() {
        return "-".into();
    }

    let mut text = arguments
        .iter()
        .map(variant_to_string)
        .collect::<Vec<_>>()
        .join(",");
    text = text.replace(['\r', '\n'], " ");
    if text.chars().count() > 200 {
        text = text.chars().take(200).collect();
        text.push('…');
    }
    text
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string_input_rejects_embedded_nul() {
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
        let arg = MethodArgConfig {
            name: "Value".into(),
            data_type: MethodArgType::String,
            description: None,
        };
        assert_eq!(
            input_point_value(&arg, &variant, PointDataType::String, None),
            Err(ua::StatusCode::BADINVALIDARGUMENT)
        );
    }
}
