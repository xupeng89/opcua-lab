//! 点位配置的增量热更新：变更分类 + 在线应用（点位/对象增删、元数据更新与 Methods、Views 增删改）。
//!
//! 只处理能在运行中安全应用的变更；已有对象与点位的 BrowseName 均可通过 nodestore 原位替换
//! 更新并保留子节点/订阅监控项，已有点位可在标量数值/枚举族内无损切换 `data_type` 并迁移当前值；
//! 结构类型字段可增量更新（新版自定义 DataType 前置注册，迁移结构点位当前值、数据源与类型成员
//! 实例值）；已暴露命名空间之间的对象/点位/自定义类型 namespace 变化会原位迁移 NodeId、引用、
//! 数据类型与成员值，目标 URI 未暴露时按依赖关系级联隐藏相关节点，重新暴露时按新配置恢复并
//! 保留 PointStore 当前值；配置解析/校验失败或不兼容的类型约束变更返回 `Rejected`，保留旧配置且不中断会话。

use crate::authorization::Authorization;
use crate::data_source::WriteStats;
use anyhow::{Context, Result, bail};
use comm_core::{PointStore, WriteBackQueue};
use comm_points::{
    EnumConfig, EventTypeConfig, MethodConfig, ObjectConfig, ObjectTypeConfig, PointConfig,
    PointsConfig, StructTypeConfig, VariableTypeConfig, ViewConfig, load_points, validate_points,
};
use open62541::{Server, ua};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use super::address_space::{
    NodeLayout, detach_reparented_children_before_object_removal, namespace_transition,
    point_node_registered, refresh_custom_type_member_data_types, refresh_structure_member_values,
    refresh_structure_point_data_sources, register_enum_node, register_event_types_added,
    register_object_node, register_object_types, register_point_node, register_struct_types,
    register_variable_types, relocate_namespaces, remove_enum_node, remove_event_type_node,
    remove_object_node, remove_object_type_node, remove_point_node, remove_struct_node,
    remove_variable_type_node, resolve_layout_namespace, sync_object_type_instances,
    sync_variable_type_instances, update_all_historizing, update_enum_node, update_event_type_node,
    update_object_node, update_object_type_node, update_point_metadata, update_struct_node,
    update_variable_type_node,
};
use super::address_space::{register_view_node, remove_view_node, resync_recreated_view_targets};
use super::events::EventConfigSlot;
use super::history::{HistoryPointConfig, HistorySlot, HistoryStore, current_store};
use super::methods::{register_method_node, remove_method_node};
use super::node_registry::{
    apply_points_store, convert_point_store_data_types, ensure_compatible_points,
    point_data_type_change_supported, point_type_definition_data_type_matches,
    restore_point_store_values, unregister_removed_points_store,
    variable_type_data_type_change_is_safe,
};

/// 可增量应用的点位变更集合。
#[derive(Debug, Default, PartialEq)]
pub(crate) struct PointsDelta {
    /// 需要新增的点位（新配置）。
    pub added: Vec<PointConfig>,
    /// 需要删除的点位（旧配置）。
    pub removed: Vec<PointConfig>,
    /// 需要更新元数据的点位（新配置）。
    pub updated: Vec<PointConfig>,
    /// 需要删除或替换的旧方法（删除与修改都会先移除旧节点）。
    pub methods_removed: Vec<MethodConfig>,
    /// 需要新增或替换的新方法。
    pub methods_added: Vec<MethodConfig>,
    /// 需要删除或替换的旧 View（删除与修改都会先移除旧节点）。
    pub views_removed: Vec<ViewConfig>,
    /// 需要新增或替换的新 View。
    pub views_added: Vec<ViewConfig>,
    /// 需要删除的旧对象（其子点位/方法/View 须同时被删除）。
    pub objects_removed: Vec<ObjectConfig>,
    /// 需要新增的对象（按父子依赖分层注册）。
    pub objects_added: Vec<ObjectConfig>,
    /// 需要在线更新元数据/父引用/类型定义引用的对象（新配置）。
    pub objects_updated: Vec<ObjectConfig>,
    /// 需要删除的自定义 EventType（须无事件规则引用）。
    pub event_types_removed: Vec<EventTypeConfig>,
    /// 需要在线新增的自定义 EventType。
    pub event_types_added: Vec<EventTypeConfig>,
    /// 需要在线更新显示名/描述/字段的自定义 EventType（新配置）。
    pub event_types_updated: Vec<EventTypeConfig>,
    /// 新增/删除/仅元数据更新的自定义枚举、结构、ObjectType、VariableType。
    pub enums_removed: Vec<EnumConfig>,
    pub enums_added: Vec<EnumConfig>,
    pub enums_updated: Vec<EnumConfig>,
    pub structs_removed: Vec<StructTypeConfig>,
    pub structs_added: Vec<StructTypeConfig>,
    pub structs_updated: Vec<StructTypeConfig>,
    pub object_types_removed: Vec<ObjectTypeConfig>,
    pub object_types_added: Vec<ObjectTypeConfig>,
    pub object_types_updated: Vec<ObjectTypeConfig>,
    pub variable_types_removed: Vec<VariableTypeConfig>,
    pub variable_types_added: Vec<VariableTypeConfig>,
    pub variable_types_updated: Vec<VariableTypeConfig>,
}

impl PointsDelta {
    /// 没有任何点位级变更（例如只 touch 了文件）。
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.removed.is_empty()
            && self.updated.is_empty()
            && self.methods_removed.is_empty()
            && self.methods_added.is_empty()
            && self.views_removed.is_empty()
            && self.views_added.is_empty()
            && self.objects_removed.is_empty()
            && self.objects_added.is_empty()
            && self.objects_updated.is_empty()
            && self.event_types_removed.is_empty()
            && self.event_types_added.is_empty()
            && self.event_types_updated.is_empty()
            && self.enums_removed.is_empty()
            && self.enums_added.is_empty()
            && self.enums_updated.is_empty()
            && self.structs_removed.is_empty()
            && self.structs_added.is_empty()
            && self.structs_updated.is_empty()
            && self.object_types_removed.is_empty()
            && self.object_types_added.is_empty()
            && self.object_types_updated.is_empty()
            && self.variable_types_removed.is_empty()
            && self.variable_types_added.is_empty()
            && self.variable_types_updated.is_empty()
    }
}

/// 历史存储需要记录的点位（结构点位不记历史）。
pub(crate) fn history_point_configs(points: &PointsConfig) -> Vec<HistoryPointConfig> {
    points
        .points
        .iter()
        .filter(|point| point.history && point.data_type != comm_points::PointDataType::Structure)
        .map(|point| HistoryPointConfig {
            id: point.id.clone(),
            data_type: point.data_type,
            sample_interval_ms: point.sample_interval_ms,
            deadband: point.deadband,
        })
        .collect()
}

/// 运行中的一个 Server 实例句柄：增量热更新直接操作其地址空间。
pub(crate) struct LiveServer {
    pub(crate) server: Server,
    pub(crate) layout: NodeLayout,
    pub(crate) authorization: Option<Arc<Authorization>>,
    /// 诊断对象里的业务点位数节点，增量增删点位后同步刷新。
    pub(crate) point_count: ua::NodeId,
    /// 事件源映射共享给事件监控线程，增量事件规则变更后同步替换。
    pub(crate) event_sources: Arc<RwLock<HashMap<String, ua::NodeId>>>,
    /// 自定义事件类型节点映射共享给事件监控线程，增量类型变更后同步替换。
    pub(crate) event_types: Arc<RwLock<HashMap<String, ua::NodeId>>>,
}

/// 一次增量热更新的结局。
pub(crate) enum IncrementalOutcome {
    /// 应用成功，返回新的点位配置。
    Applied(Box<PointsConfig>),
    /// 配置无效或变更被拒绝：保留旧配置并继续当前 Server 代，不重建、不断开会话。
    Rejected(String),
    /// 增量应用过程中失败，回退整代重建。
    Failed(anyhow::Error),
}

/// 把分类好的增量应用到单个 Server 实例：先删、再加、最后更新元数据。
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_points_delta(
    server: &Server,
    layout: &mut NodeLayout,
    points_before: &PointsConfig,
    points_after: &PointsConfig,
    delta: &PointsDelta,
    point_store: &PointStore,
    write_stats: &Arc<WriteStats>,
    write_back: Option<&WriteBackQueue>,
    history: &HistorySlot,
    authorization: Option<&Authorization>,
    event_sources: &RwLock<HashMap<String, ua::NodeId>>,
    event_types: &RwLock<HashMap<String, ua::NodeId>>,
) -> Result<()> {
    let exposure = plan_namespace_exposure(layout, points_before, points_after, delta);
    // View 与 Methods 都依赖点位/对象节点：先移除旧 View，再移除旧方法，
    // 然后增删点位，最后注册新方法和新 View。
    for view in &delta.views_removed {
        remove_view_node(server, layout, view)
            .with_context(|| format!("删除 View {} 失败", view.id))?;
    }
    for view in &exposure.hide_views {
        remove_view_node(server, layout, view)
            .with_context(|| format!("隐藏 View {} 失败", view.id))?;
    }
    for method in &delta.methods_removed {
        remove_method_node(
            server,
            method,
            &layout.objects,
            &layout.skipped_objects,
            authorization,
        )?;
    }
    for method in &exposure.hide_methods {
        remove_method_node(
            server,
            method,
            &layout.objects,
            &layout.skipped_objects,
            authorization,
        )?;
    }
    for point in &delta.removed {
        remove_point_node(server, layout, point, authorization)?;
    }
    for point in &exposure.hide_points {
        remove_point_node(server, layout, point, authorization)?;
    }
    // 删除对象按子先父后排序：open62541 deleteNode 可能级联删除子节点。
    let hidden_objects: HashSet<&str> = exposure
        .hide_objects
        .iter()
        .map(|object| object.id.as_str())
        .collect();
    let mut removed_objects = delta
        .objects_removed
        .iter()
        .chain(exposure.hide_objects.iter())
        .collect::<Vec<_>>();
    removed_objects.sort_by_key(|object| std::cmp::Reverse(object_depth(object, points_before)));
    for object in removed_objects {
        detach_reparented_children_before_object_removal(
            server,
            layout,
            points_before,
            points_after,
            &object.id,
        )?;
        remove_object_node(server, layout, &object.id)?;
        if hidden_objects.contains(object.id.as_str()) {
            layout.skipped_objects.insert(object.id.clone());
        }
    }
    // 命名空间发生迁移的对象下的既有方法需先按旧布局移除，待对象迁移后重新注册。
    let mut relocated_object_ids = HashSet::new();
    for object in &delta.objects_updated {
        if !exposure.active_objects.contains(&object.id) {
            continue;
        }
        let Some(before) = points_before
            .objects
            .iter()
            .find(|item| item.id == object.id)
        else {
            continue;
        };
        if namespace_transition(
            before.namespace.as_deref(),
            object.namespace.as_deref(),
            layout,
        )
        .is_some()
        {
            relocated_object_ids.insert(object.id.clone());
        }
    }
    let mut relocated_methods = Vec::new();
    for method in &points_before.methods {
        if !relocated_object_ids.contains(&method.parent) {
            continue;
        }
        let handled = delta
            .methods_removed
            .iter()
            .any(|item| item.id == method.id)
            || delta.methods_added.iter().any(|item| item.id == method.id);
        if handled {
            continue;
        }
        remove_method_node(
            server,
            method,
            &layout.objects,
            &layout.skipped_objects,
            authorization,
        )?;
        if let Some(after) = points_after
            .methods
            .iter()
            .find(|item| item.id == method.id)
        {
            relocated_methods.push(after.clone());
        }
    }

    let mut old_struct_specs = HashMap::new();
    let relocation = relocate_namespaces(
        server,
        layout,
        points_before,
        points_after,
        point_store,
        write_stats,
        write_back,
        history,
        authorization,
        &mut old_struct_specs,
    )?;

    // 同一 ID 跨节点类别切换（如枚举→结构、VariableType→点位）时，旧类型节点与新节点
    // 共用 NodeId：在注册任何新节点前先摘除旧类型引用并删除，避免 AddNode 报 BadNodeIdExists。
    let mut incoming_node_ids: HashSet<&str> = HashSet::new();
    incoming_node_ids.extend(delta.enums_added.iter().map(|item| item.id.as_str()));
    incoming_node_ids.extend(delta.structs_added.iter().map(|item| item.id.as_str()));
    incoming_node_ids.extend(delta.object_types_added.iter().map(|item| item.id.as_str()));
    incoming_node_ids.extend(
        delta
            .variable_types_added
            .iter()
            .map(|item| item.id.as_str()),
    );
    incoming_node_ids.extend(delta.event_types_added.iter().map(|item| item.id.as_str()));
    incoming_node_ids.extend(delta.objects_added.iter().map(|item| item.id.as_str()));
    incoming_node_ids.extend(delta.added.iter().map(|item| item.id.as_str()));
    incoming_node_ids.extend(delta.methods_added.iter().map(|item| item.id.as_str()));
    incoming_node_ids.extend(delta.views_added.iter().map(|item| item.id.as_str()));
    for item in &delta.enums_removed {
        if incoming_node_ids.contains(item.id.as_str()) {
            remove_enum_node(server, layout, &item.id)?;
        }
    }
    for item in &delta.structs_removed {
        if incoming_node_ids.contains(item.id.as_str()) {
            remove_struct_node(server, layout, &item.id)?;
        }
    }
    for item in &delta.object_types_removed {
        if incoming_node_ids.contains(item.id.as_str()) {
            remove_object_type_node(server, layout, &item.id)?;
        }
    }
    for item in &delta.variable_types_removed {
        if incoming_node_ids.contains(item.id.as_str()) {
            remove_variable_type_node(server, layout, &item.id)?;
        }
    }
    for item in &delta.event_types_removed {
        if incoming_node_ids.contains(item.id.as_str()) {
            remove_event_type_node(server, layout, item)?;
        }
    }

    // 命名空间暴露状态切换隐藏的节点在依赖它们的对象/点位已移除后再删除类型节点；
    // 子类型先于父类型，避免 open62541 因仍有子类型或实例拒绝删除。
    for item in &exposure.hide_object_types {
        remove_object_type_node(server, layout, &item.id)?;
    }
    for item in &exposure.hide_variable_types {
        remove_variable_type_node(server, layout, &item.id)?;
    }
    for item in &exposure.hide_event_types {
        remove_event_type_node(server, layout, item)?;
    }
    let before_struct_supers = struct_supers(points_before);
    let mut hidden_structs: Vec<&StructTypeConfig> = exposure.hide_structs.iter().collect();
    hidden_structs
        .sort_by_key(|item| std::cmp::Reverse(super_depth(&item.id, &before_struct_supers)));
    for item in hidden_structs {
        remove_struct_node(server, layout, &item.id)?;
    }
    for item in &exposure.hide_enums {
        remove_enum_node(server, layout, &item.id)?;
    }

    // 自定义类型先于对象/点位注册：新增或重新暴露的类型可在同一次重载中被新节点引用。
    for enum_config in delta.enums_added.iter().chain(exposure.show_enums.iter()) {
        register_enum_node(server, layout, enum_config)?;
    }
    let added_structs: Vec<StructTypeConfig> = delta
        .structs_added
        .iter()
        .chain(exposure.show_structs.iter())
        .cloned()
        .collect();
    if !added_structs.is_empty() {
        register_struct_types(server, layout, points_after, &added_structs)?;
    }
    let added_object_types: Vec<ObjectTypeConfig> = delta
        .object_types_added
        .iter()
        .chain(exposure.show_object_types.iter())
        .cloned()
        .collect();
    if !added_object_types.is_empty() {
        register_object_types(server, layout, points_after, &added_object_types)?;
    }
    let added_variable_types: Vec<VariableTypeConfig> = delta
        .variable_types_added
        .iter()
        .chain(exposure.show_variable_types.iter())
        .cloned()
        .collect();
    if !added_variable_types.is_empty() {
        register_variable_types(server, layout, points_after, &added_variable_types)?;
    }
    for item in &delta.enums_updated {
        if !exposure.active_enums.contains(&item.id) {
            continue;
        }
        let Some(before) = points_before.enums.iter().find(|old| old.id == item.id) else {
            continue;
        };
        update_enum_node(server, layout, before, item)?;
    }
    for item in &delta.structs_updated {
        if !exposure.active_structs.contains(&item.id) {
            continue;
        }
        let Some(before) = points_before
            .struct_types
            .iter()
            .find(|old| old.id == item.id)
        else {
            continue;
        };
        update_struct_node(server, layout, points_before, points_after, before, item)?;
    }
    if !old_struct_specs.is_empty() {
        let changed_structs: HashSet<String> = old_struct_specs.keys().cloned().collect();
        refresh_structure_point_data_sources(
            server,
            layout,
            points_before,
            points_after,
            point_store,
            write_stats,
            write_back,
            history,
            &changed_structs,
        )?;
    }
    let mut object_membership_changed = false;
    for item in &delta.object_types_updated {
        if !exposure.active_object_types.contains(&item.id) {
            continue;
        }
        let Some(before) = points_before
            .object_types
            .iter()
            .find(|old| old.id == item.id)
        else {
            continue;
        };
        if before.members != item.members || before.super_type != item.super_type {
            object_membership_changed = true;
        }
        update_object_type_node(server, layout, points_before, points_after, before, item)?;
    }
    let mut variable_membership_changed = false;
    for item in &delta.variable_types_updated {
        if !exposure.active_variable_types.contains(&item.id) {
            continue;
        }
        let Some(before) = points_before
            .variable_types
            .iter()
            .find(|old| old.id == item.id)
        else {
            continue;
        };
        if before.members != item.members || before.super_type != item.super_type {
            variable_membership_changed = true;
        }
        update_variable_type_node(server, layout, points_before, points_after, before, item)?;
    }
    if object_membership_changed {
        sync_object_type_instances(server, layout, points_before, points_after)?;
    }
    if variable_membership_changed {
        sync_variable_type_instances(server, layout, points_before, points_after)?;
    }

    // 新增或重新暴露的对象按父子依赖分层注册（父对象可能也在本次集合中）。
    for object in &exposure.show_objects {
        layout.skipped_objects.remove(&object.id);
    }
    let mut pending: Vec<&ObjectConfig> = delta
        .objects_added
        .iter()
        .chain(exposure.show_objects.iter())
        .collect();
    while !pending.is_empty() {
        let before = pending.len();
        let mut unresolved = Vec::new();
        for object in pending {
            let parent_ready = match object.parent.as_deref() {
                None => true,
                Some(parent) => {
                    layout.objects.contains_key(parent) || layout.skipped_objects.contains(parent)
                }
            };
            if parent_ready {
                register_object_node(server, layout, object, points_after)
                    .with_context(|| format!("注册 Object {} 失败", object.id))?;
            } else {
                unresolved.push(object);
            }
        }
        anyhow::ensure!(
            unresolved.len() < before,
            "新增对象的父对象无法解析：父对象缺失或存在循环依赖"
        );
        pending = unresolved;
    }
    for object in &delta.objects_updated {
        if !exposure.active_objects.contains(&object.id) {
            continue;
        }
        let Some(before) = points_before
            .objects
            .iter()
            .find(|item| item.id == object.id)
        else {
            continue;
        };
        update_object_node(server, layout, points_before, points_after, before, object)?;
    }
    for point in delta.added.iter().chain(exposure.show_points.iter()) {
        register_point_node(
            server,
            layout,
            points_after,
            point,
            point_store,
            write_stats,
            write_back,
            history,
            authorization,
        )?;
    }
    for method in delta
        .methods_added
        .iter()
        .chain(relocated_methods.iter())
        .chain(exposure.show_methods.iter())
    {
        register_method_node(
            server,
            &layout.namespace_uris,
            &layout.ns_list,
            method,
            points_after,
            &layout.objects,
            &layout.skipped_objects,
            point_store,
            write_stats,
            write_back,
            authorization,
            history,
        )?;
    }
    for view in delta.views_added.iter().chain(exposure.show_views.iter()) {
        register_view_node(server, layout, view, points_after)?;
    }
    let recreated_targets: HashSet<&str> = delta
        .removed
        .iter()
        .map(|point| point.id.as_str())
        .chain(
            delta
                .objects_removed
                .iter()
                .map(|object| object.id.as_str()),
        )
        .filter(|id| {
            points_after.objects.iter().any(|object| object.id == *id)
                || points_after.points.iter().any(|point| point.id == *id)
        })
        .collect();
    resync_recreated_view_targets(server, layout, points_after, &recreated_targets)?;
    for point in &delta.updated {
        if !exposure.active_points.contains(&point.id) {
            continue;
        }
        let Some(before) = points_before.points.iter().find(|item| item.id == point.id) else {
            continue;
        };
        update_point_metadata(
            server,
            layout,
            points_before,
            points_after,
            before,
            point,
            point_store,
            write_stats,
            write_back,
            history,
            authorization,
        )?;
    }
    if !old_struct_specs.is_empty() {
        refresh_structure_member_values(
            server,
            layout,
            points_before,
            points_after,
            &old_struct_specs,
        )?;
    }
    if relocation.custom_type_nodes_moved {
        refresh_custom_type_member_data_types(
            server,
            layout,
            points_after,
            &relocation.old_enum_types,
        )?;
    }
    for item in &delta.enums_removed {
        remove_enum_node(server, layout, &item.id)?;
    }
    let mut removed_structs: Vec<&StructTypeConfig> = delta.structs_removed.iter().collect();
    removed_structs
        .sort_by_key(|item| std::cmp::Reverse(super_depth(&item.id, &before_struct_supers)));
    for item in removed_structs {
        remove_struct_node(server, layout, &item.id)?;
    }
    if points_before.history.enabled != points_after.history.enabled {
        update_all_historizing(server, layout, points_after, points_after.history.enabled)?;
    }
    // open62541 拒绝删除仍存在子类型的类型节点：同一次重载删除父子类型链时按子先父后处理。
    let object_type_supers: HashMap<String, Option<String>> = points_before
        .object_types
        .iter()
        .map(|item| {
            let parent = item
                .super_type
                .as_deref()
                .and_then(|super_type| points_before.object_type_by_reference(super_type))
                .map(|parent| parent.id.clone());
            (item.id.clone(), parent)
        })
        .collect();
    let mut removed_object_types: Vec<&ObjectTypeConfig> =
        delta.object_types_removed.iter().collect();
    removed_object_types
        .sort_by_key(|item| std::cmp::Reverse(super_depth(&item.id, &object_type_supers)));
    for item in removed_object_types {
        remove_object_type_node(server, layout, &item.id)?;
    }
    let variable_type_supers: HashMap<String, Option<String>> = points_before
        .variable_types
        .iter()
        .map(|item| {
            let parent = item
                .super_type
                .as_deref()
                .and_then(|super_type| points_before.variable_type_by_reference(super_type))
                .map(|parent| parent.id.clone());
            (item.id.clone(), parent)
        })
        .collect();
    let mut removed_variable_types: Vec<&VariableTypeConfig> =
        delta.variable_types_removed.iter().collect();
    removed_variable_types
        .sort_by_key(|item| std::cmp::Reverse(super_depth(&item.id, &variable_type_supers)));
    for item in removed_variable_types {
        remove_variable_type_node(server, layout, &item.id)?;
    }
    let event_type_supers: HashMap<String, Option<String>> = points_before
        .event_types
        .iter()
        .map(|item| {
            let parent = item
                .super_type
                .as_deref()
                .and_then(|super_type| points_before.event_type_by_reference(super_type))
                .map(|parent| parent.id.clone());
            (item.id.clone(), parent)
        })
        .collect();
    let mut removed_event_types: Vec<&EventTypeConfig> = delta.event_types_removed.iter().collect();
    removed_event_types
        .sort_by_key(|item| std::cmp::Reverse(super_depth(&item.id, &event_type_supers)));
    for event_type in removed_event_types {
        remove_event_type_node(server, layout, event_type)?;
    }
    let added_event_types: Vec<EventTypeConfig> = delta
        .event_types_added
        .iter()
        .chain(exposure.show_event_types.iter())
        .cloned()
        .collect();
    register_event_types_added(server, layout, points_after, &added_event_types)?;
    for event_type in &delta.event_types_updated {
        if !exposure.active_event_types.contains(&event_type.id) {
            continue;
        }
        let Some(before) = points_before
            .event_types
            .iter()
            .find(|item| item.id == event_type.id)
        else {
            continue;
        };
        update_event_type_node(
            server,
            layout,
            points_before,
            points_after,
            before,
            event_type,
        )?;
    }
    let next_event_types = layout
        .event_types
        .iter()
        .map(|(id, (_, node_id))| (id.clone(), node_id.clone()))
        .collect();
    *event_types.write().unwrap_or_else(|err| err.into_inner()) = next_event_types;
    // 新增事件源对象时打开 EventNotifier；移除事件源时保持属性为真（open62541
    // 在存在事件监控项时写该属性会触发断言，且无规则时不会产生事件）。
    let old_event_sources = points_before
        .events
        .iter()
        .map(|event| event.source.as_str())
        .collect::<HashSet<_>>();
    let new_event_sources = points_after
        .events
        .iter()
        .map(|event| event.source.as_str())
        .collect::<HashSet<_>>();
    for source_id in &new_event_sources {
        if old_event_sources.contains(source_id) {
            continue;
        }
        let Some((_, node_id)) = layout.objects.get(*source_id) else {
            continue;
        };
        server
            .write_event_notifier(node_id, true)
            .with_context(|| format!("更新事件源对象 {source_id} 的 EventNotifier 失败"))?;
    }
    let next_sources = points_after
        .events
        .iter()
        .filter_map(|event| {
            layout
                .objects
                .get(&event.source)
                .map(|(_, node_id)| (event.source.clone(), node_id.clone()))
        })
        .collect();
    *event_sources.write().unwrap_or_else(|err| err.into_inner()) = next_sources;
    Ok(())
}

/// 对象在配置树中的深度（根对象为 0），用于对象删除顺序排序。
fn object_depth(object: &ObjectConfig, points: &PointsConfig) -> usize {
    let mut depth = 0usize;
    let mut current = object;
    while let Some(parent_id) = current.parent.as_deref() {
        let Some(parent) = points.objects.iter().find(|item| item.id == parent_id) else {
            break;
        };
        depth += 1;
        if depth > points.objects.len() {
            break;
        }
        current = parent;
    }
    depth
}

/// 尝试对运行中的 Server 做点位增量热更新（不重建 Server、不断开会话与订阅）。
///
/// 读取并校验磁盘上的 `points.toml`，分类后把增删改应用到所有实例、按需迁移点位当前值表示、
/// 换入新的历史存储并更新共享点位配置。返回 `Rejected` 时保留旧配置继续运行，
/// 返回 `Failed` 时调用方应回退整代重建。
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_apply_points_reload(
    points_path: &Path,
    history_base: &Path,
    current_points: &PointsConfig,
    points_config: &RwLock<PointsConfig>,
    history_slot: &HistorySlot,
    points_generation: &AtomicU64,
    point_store: &PointStore,
    write_stats: &Arc<WriteStats>,
    write_back: Option<&WriteBackQueue>,
    live_servers: &mut [LiveServer],
    event_config: &EventConfigSlot,
) -> IncrementalOutcome {
    let next = match load_points(points_path) {
        Ok(next) => next,
        Err(error) => return IncrementalOutcome::Rejected(format!("{error:#}")),
    };
    if let Err(error) = validate_points(&next) {
        return IncrementalOutcome::Rejected(format!("{error:#}"));
    }
    if let Err(error) = ensure_compatible_points(current_points, &next) {
        return IncrementalOutcome::Rejected(format!("{error:#}"));
    }
    let delta = match classify_points_delta(current_points, &next) {
        Ok(delta) => delta,
        Err(error) => return IncrementalOutcome::Rejected(format!("{error:#}")),
    };

    // 先完成所有可迁移点位的当前值表示转换（整批预检后再写入，失败自动回滚），
    // 后续数据源回调与 DataType 属性写入读取到的都是新类型值。
    let converted_values = match convert_point_store_data_types(current_points, &next, point_store)
    {
        Ok(backups) => backups,
        Err(error) => return IncrementalOutcome::Failed(error),
    };

    let previous_history = current_store(history_slot);
    let next_history = match HistoryStore::from_config(
        &next.history,
        history_point_configs(&next),
        history_base,
    ) {
        Ok(store) => Arc::new(store),
        Err(error) => {
            restore_point_store_values(point_store, &converted_values);
            return IncrementalOutcome::Rejected(format!("初始化历史存储失败: {error:#}"));
        }
    };
    next_history.merge_from(&previous_history);
    // 先换入新历史存储：新点位的 `Historizing` 判定与数据源回调都要看到新 store。
    *history_slot.write().unwrap_or_else(|err| err.into_inner()) = Arc::clone(&next_history);

    if let Err(error) = apply_points_store(point_store, &next) {
        restore_point_store_values(point_store, &converted_values);
        *history_slot.write().unwrap_or_else(|err| err.into_inner()) = previous_history;
        return IncrementalOutcome::Failed(error);
    }

    for live in live_servers.iter_mut() {
        if let Err(error) = apply_points_delta(
            &live.server,
            &mut live.layout,
            current_points,
            &next,
            &delta,
            point_store,
            write_stats,
            write_back,
            history_slot,
            live.authorization.as_deref(),
            &live.event_sources,
            &live.event_types,
        ) {
            restore_point_store_values(point_store, &converted_values);
            *history_slot.write().unwrap_or_else(|err| err.into_inner()) = previous_history;
            return IncrementalOutcome::Failed(error);
        }
        let count = u32::try_from(next.points.len()).unwrap_or(u32::MAX);
        if let Err(error) = live.server.write_value(
            &live.point_count,
            &ua::Variant::scalar(ua::UInt32::new(count)),
        ) {
            comm_core::log_err!("[ConfigReload] 更新诊断点位数失败: {error:#}");
        }
    }

    // 所有实例应用成功后再换逐点陈旧策略；已有接收时间不重置，新阈值立即生效。
    for live in live_servers {
        live.layout.refresh_freshness(&next);
    }

    if let Err(error) = unregister_removed_points_store(point_store, current_points, &next) {
        comm_core::log_err!("[ConfigReload] 清理已移除点位存储失败: {error:#}");
    }

    let events_changed =
        current_points.events != next.events || current_points.event_types != next.event_types;
    {
        let mut config = event_config.write().unwrap_or_else(|err| err.into_inner());
        config.rules = next.events.clone();
        config.event_type_defs = next.event_types.clone();
        config.source_names = next
            .objects
            .iter()
            .map(|object| (object.id.clone(), object.display_name.clone()))
            .collect();
        if events_changed {
            config.version = config.version.wrapping_add(1);
        }
    }
    *points_config.write().unwrap_or_else(|err| err.into_inner()) = next.clone();
    points_generation.fetch_add(1, Ordering::Relaxed);
    comm_core::log_out!(
        "[ConfigReload] 点位配置已增量应用（+{} -{} ~{}），对象 +{} -{} ~{}，会话与订阅保持",
        delta.added.len(),
        delta.removed.len(),
        delta.updated.len(),
        delta.objects_added.len(),
        delta.objects_removed.len(),
        delta.objects_updated.len()
    );
    IncrementalOutcome::Applied(Box::new(next))
}

/// 把 `current → next` 的点位变更分类；不能增量应用时返回不适用原因。
pub(crate) fn classify_points_delta(
    current: &PointsConfig,
    next: &PointsConfig,
) -> Result<PointsDelta> {
    let mut delta = PointsDelta::default();
    for object in &next.objects {
        match current.objects.iter().find(|item| item.id == object.id) {
            None => delta.objects_added.push(object.clone()),
            Some(old) if old != object => {
                delta.objects_updated.push(object.clone());
            }
            Some(_) => {}
        }
    }
    for object in &current.objects {
        if !next.objects.iter().any(|item| item.id == object.id) {
            delta.objects_removed.push(object.clone());
        }
    }
    for event_type in &next.event_types {
        match current
            .event_types
            .iter()
            .find(|item| item.id == event_type.id)
        {
            None => delta.event_types_added.push(event_type.clone()),
            Some(old) if old != event_type => {
                delta.event_types_updated.push(event_type.clone());
            }
            Some(_) => {}
        }
    }
    for event_type in &current.event_types {
        if !next.event_types.iter().any(|item| item.id == event_type.id) {
            delta.event_types_removed.push(event_type.clone());
        }
    }
    classify_custom_types(current, next, &mut delta)?;

    for point in &next.points {
        let Some(old) = current.points.iter().find(|item| item.id == point.id) else {
            delta.added.push(point.clone());
            continue;
        };
        ensure_compatible_point(old, point, next)?;
        if old != point {
            delta.updated.push(point.clone());
        }
    }
    for point in &current.points {
        if !next.points.iter().any(|item| item.id == point.id) {
            delta.removed.push(point.clone());
        }
    }
    // 方法节点 ID 全局唯一；同 ID 配置变化按“删旧建新”替换节点。
    for method in &next.methods {
        match current.methods.iter().find(|item| item.id == method.id) {
            None => delta.methods_added.push(method.clone()),
            Some(old) if old != method => {
                delta.methods_removed.push(old.clone());
                delta.methods_added.push(method.clone());
            }
            Some(_) => {}
        }
    }
    for method in &current.methods {
        if !next.methods.iter().any(|item| item.id == method.id) {
            delta.methods_removed.push(method.clone());
        }
    }
    // View 节点同 ID 配置变化同样按“删旧建新”替换。
    for view in &next.views {
        match current.views.iter().find(|item| item.id == view.id) {
            None => delta.views_added.push(view.clone()),
            Some(old) if old != view => {
                delta.views_removed.push(old.clone());
                delta.views_added.push(view.clone());
            }
            Some(_) => {}
        }
    }
    for view in &current.views {
        if !next.views.iter().any(|item| item.id == view.id) {
            delta.views_removed.push(view.clone());
        }
    }
    Ok(delta)
}

/// 自定义类型定义增量分类：支持增删、元数据与 BrowseName 更新、命名空间迁移、枚举变体更新
/// （原地替换自定义 UA_DataType 并刷新 EnumValues/EnumStrings）、结构字段更新（前置新版
/// 自定义 UA_DataType 并迁移现有点位/成员值）、ObjectType/VariableType 成员/父类型/属性变化
/// 及子类型与现有实例数据类型兼容的 VariableType data_type 更新。
fn classify_custom_types(
    current: &PointsConfig,
    next: &PointsConfig,
    delta: &mut PointsDelta,
) -> Result<()> {
    for item in &next.enums {
        match current.enums.iter().find(|old| old.id == item.id) {
            None => delta.enums_added.push(item.clone()),
            Some(old) if old != item => {
                delta.enums_updated.push(item.clone());
            }
            Some(_) => {}
        }
    }
    for old in &current.enums {
        if !next.enums.iter().any(|item| item.id == old.id) {
            delta.enums_removed.push(old.clone());
        }
    }
    for item in &next.struct_types {
        match current.struct_types.iter().find(|old| old.id == item.id) {
            None => delta.structs_added.push(item.clone()),
            Some(old) if old != item => {
                delta.structs_updated.push(item.clone());
            }
            Some(_) => {}
        }
    }
    for old in &current.struct_types {
        if !next.struct_types.iter().any(|item| item.id == old.id) {
            delta.structs_removed.push(old.clone());
        }
    }
    for item in &next.object_types {
        match current.object_types.iter().find(|old| old.id == item.id) {
            None => delta.object_types_added.push(item.clone()),
            Some(old) if old != item => {
                delta.object_types_updated.push(item.clone());
            }
            Some(_) => {}
        }
    }
    for old in &current.object_types {
        if !next.object_types.iter().any(|item| item.id == old.id) {
            delta.object_types_removed.push(old.clone());
        }
    }
    for item in &next.variable_types {
        match current.variable_types.iter().find(|old| old.id == item.id) {
            None => delta.variable_types_added.push(item.clone()),
            Some(old) if old != item => {
                if (old.data_type != item.data_type
                    || old.enum_type != item.enum_type
                    || old.struct_type != item.struct_type)
                    && !variable_type_data_type_change_is_safe(next, &item.id)
                {
                    bail!(
                        "VariableType {} 仍被不兼容实例或子类型引用，数据类型变更被拒绝并继续使用旧配置",
                        item.id
                    );
                }
                delta.variable_types_updated.push(item.clone());
            }
            Some(_) => {}
        }
    }
    for old in &current.variable_types {
        if !next.variable_types.iter().any(|item| item.id == old.id) {
            delta.variable_types_removed.push(old.clone());
        }
    }
    Ok(())
}

/// 命名空间暴露状态变化（已暴露 ↔ 未暴露）涉及的增量删除/注册计划。
///
/// 仅统计 `points_before` 与 `points_after` 中都存在且配置 ID 不变的实体；配置新增/删除
/// 继续走 `PointsDelta` 原有路径。`active_*` 只包含变更前后都处于已注册状态、可走原位更新
/// 的 ID，其余 ID 的更新循环直接跳过（隐藏→删除、显示→按新配置注册、两边都隐藏→无操作）。
#[derive(Default)]
struct NamespaceExposurePlan {
    active_enums: HashSet<String>,
    active_structs: HashSet<String>,
    active_object_types: HashSet<String>,
    active_variable_types: HashSet<String>,
    active_event_types: HashSet<String>,
    active_objects: HashSet<String>,
    active_points: HashSet<String>,
    hide_enums: Vec<EnumConfig>,
    show_enums: Vec<EnumConfig>,
    hide_structs: Vec<StructTypeConfig>,
    show_structs: Vec<StructTypeConfig>,
    hide_object_types: Vec<ObjectTypeConfig>,
    show_object_types: Vec<ObjectTypeConfig>,
    hide_variable_types: Vec<VariableTypeConfig>,
    show_variable_types: Vec<VariableTypeConfig>,
    hide_event_types: Vec<EventTypeConfig>,
    show_event_types: Vec<EventTypeConfig>,
    hide_objects: Vec<ObjectConfig>,
    show_objects: Vec<ObjectConfig>,
    hide_points: Vec<PointConfig>,
    show_points: Vec<PointConfig>,
    hide_methods: Vec<MethodConfig>,
    show_methods: Vec<MethodConfig>,
    hide_views: Vec<ViewConfig>,
    show_views: Vec<ViewConfig>,
}

fn type_members_visible(
    members: &[comm_points::TypeMemberConfig],
    enums: &HashSet<String>,
    structs: &HashSet<String>,
) -> bool {
    members.iter().all(|member| match member.data_type {
        comm_points::PointDataType::Enum => member
            .enum_type
            .as_deref()
            .is_some_and(|id| enums.contains(id)),
        comm_points::PointDataType::Structure => member
            .struct_type
            .as_deref()
            .is_some_and(|id| structs.contains(id)),
        _ => true,
    })
}

fn method_registered_in_layout(
    layout: &NodeLayout,
    points: &PointsConfig,
    method: &MethodConfig,
) -> bool {
    let Some((parent_ns, _)) = layout.objects.get(&method.parent) else {
        return false;
    };
    let Some(target) = points.points.iter().find(|point| point.id == method.target) else {
        return false;
    };
    if !point_node_registered(layout, points, target) {
        return false;
    }
    resolve_layout_namespace(layout, target.namespace.as_deref()) == Some(*parent_ns)
}

fn view_registered_in_layout(
    layout: &NodeLayout,
    points: &PointsConfig,
    view: &ViewConfig,
) -> bool {
    let Some(view_ns) = resolve_layout_namespace(layout, view.namespace.as_deref()) else {
        return false;
    };
    if view.nodes.is_empty() {
        return false;
    }
    for target in &view.nodes {
        let target_ns = if let Some((ns, _)) = layout.objects.get(target) {
            *ns
        } else if let Some(point) = points.points.iter().find(|point| point.id == *target) {
            if !point_node_registered(layout, points, point) {
                return false;
            }
            let Some(ns) = resolve_layout_namespace(layout, point.namespace.as_deref()) else {
                return false;
            };
            ns
        } else {
            return false;
        };
        if target_ns != view_ns {
            return false;
        }
    }
    true
}

fn struct_supers(points: &PointsConfig) -> HashMap<String, Option<String>> {
    points
        .struct_types
        .iter()
        .map(|item| {
            let parent = item
                .super_type
                .as_deref()
                .and_then(|reference| points.struct_type_by_reference(reference))
                .map(|parent| parent.id.clone());
            (item.id.clone(), parent)
        })
        .collect()
}

fn super_depth(id: &str, supers: &HashMap<String, Option<String>>) -> usize {
    let mut depth = 0usize;
    let mut current = supers.get(id).and_then(|value| value.as_deref());
    while let Some(next) = current {
        depth += 1;
        if depth > supers.len() {
            break;
        }
        let Some(parent) = supers.get(next) else {
            break;
        };
        current = parent.as_deref();
    }
    depth
}

/// 计算命名空间暴露状态切换时要删除/重新注册的节点集合。
///
/// 依赖关系与启动注册一致：先确定已暴露的自定义类型，再依次推导 ObjectType/VariableType/
/// EventType、对象、点位、方法、View 的有效可见性；父对象、类型或目标节点隐藏会级联隐藏
/// 依赖它的子对象、点位、方法与 View。隐藏实体按依赖逆序删除，显示实体按依赖顺序注册。
fn plan_namespace_exposure(
    layout: &NodeLayout,
    points_before: &PointsConfig,
    points_after: &PointsConfig,
    delta: &PointsDelta,
) -> NamespaceExposurePlan {
    let namespace_visible =
        |namespace: Option<&str>| resolve_layout_namespace(layout, namespace).is_some();
    let enums: HashSet<String> = points_after
        .enums
        .iter()
        .filter(|item| namespace_visible(item.namespace.as_deref()))
        .map(|item| item.id.clone())
        .collect();
    let mut structs = HashSet::new();
    loop {
        let mut changed = false;
        for item in &points_after.struct_types {
            if structs.contains(&item.id) || !namespace_visible(item.namespace.as_deref()) {
                continue;
            }
            if let Some(super_type) = item.super_type.as_deref()
                && let Some(parent) = points_after.struct_type_by_reference(super_type)
                && !structs.contains(&parent.id)
            {
                continue;
            }
            if !item.fields.iter().all(|field| {
                field.data_type != comm_points::PointDataType::Enum
                    || field
                        .enum_type
                        .as_deref()
                        .is_some_and(|id| enums.contains(id))
            }) {
                continue;
            }
            structs.insert(item.id.clone());
            changed = true;
        }
        if !changed {
            break;
        }
    }

    let mut object_types = HashSet::new();
    loop {
        let mut changed = false;
        for item in &points_after.object_types {
            if object_types.contains(&item.id) || !namespace_visible(item.namespace.as_deref()) {
                continue;
            }
            if let Some(super_type) = item.super_type.as_deref()
                && let Some(parent) = points_after.object_type_by_reference(super_type)
                && !object_types.contains(&parent.id)
            {
                continue;
            }
            if !type_members_visible(&item.members, &enums, &structs) {
                continue;
            }
            object_types.insert(item.id.clone());
            changed = true;
        }
        if !changed {
            break;
        }
    }

    let mut variable_types = HashSet::new();
    loop {
        let mut changed = false;
        for item in &points_after.variable_types {
            if variable_types.contains(&item.id) || !namespace_visible(item.namespace.as_deref()) {
                continue;
            }
            if let Some(super_type) = item.super_type.as_deref()
                && let Some(parent) = points_after.variable_type_by_reference(super_type)
                && !variable_types.contains(&parent.id)
            {
                continue;
            }
            let data_type_visible = match item.data_type {
                Some(comm_points::PointDataType::Enum) => item
                    .enum_type
                    .as_deref()
                    .is_some_and(|id| enums.contains(id)),
                Some(comm_points::PointDataType::Structure) => item
                    .struct_type
                    .as_deref()
                    .is_some_and(|id| structs.contains(id)),
                Some(comm_points::PointDataType::Struct) => false,
                _ => true,
            };
            if !data_type_visible || !type_members_visible(&item.members, &enums, &structs) {
                continue;
            }
            variable_types.insert(item.id.clone());
            changed = true;
        }
        if !changed {
            break;
        }
    }

    let mut event_types = HashSet::new();
    loop {
        let mut changed = false;
        for item in &points_after.event_types {
            if event_types.contains(&item.id) || !namespace_visible(item.namespace.as_deref()) {
                continue;
            }
            if let Some(super_type) = item.super_type.as_deref()
                && let Some(parent) = points_after.event_type_by_reference(super_type)
                && !event_types.contains(&parent.id)
            {
                continue;
            }
            event_types.insert(item.id.clone());
            changed = true;
        }
        if !changed {
            break;
        }
    }

    let mut objects = HashSet::new();
    loop {
        let mut changed = false;
        for item in &points_after.objects {
            if objects.contains(&item.id) || !namespace_visible(item.namespace.as_deref()) {
                continue;
            }
            if let Some(parent) = item.parent.as_deref() {
                let Some(parent_config) = points_after
                    .objects
                    .iter()
                    .find(|object| object.id == parent)
                else {
                    continue;
                };
                if !objects.contains(parent)
                    || resolve_layout_namespace(layout, parent_config.namespace.as_deref())
                        != resolve_layout_namespace(layout, item.namespace.as_deref())
                {
                    continue;
                }
            }
            if let Some(type_definition) = item.type_definition.as_deref()
                && let Some(parent) = points_after.object_type_by_reference(type_definition)
                && !object_types.contains(&parent.id)
            {
                continue;
            }
            objects.insert(item.id.clone());
            changed = true;
        }
        if !changed {
            break;
        }
    }

    let points: HashSet<String> = points_after
        .points
        .iter()
        .filter(|point| {
            let Some(ns) = resolve_layout_namespace(layout, point.namespace.as_deref()) else {
                return false;
            };
            let Some(parent) = points_after
                .objects
                .iter()
                .find(|object| object.id == point.parent)
            else {
                return false;
            };
            if !objects.contains(&point.parent)
                || resolve_layout_namespace(layout, parent.namespace.as_deref()) != Some(ns)
            {
                return false;
            }
            (match point.data_type {
                comm_points::PointDataType::Enum => point
                    .enum_type
                    .as_deref()
                    .is_some_and(|id| enums.contains(id)),
                comm_points::PointDataType::Structure => point
                    .struct_type
                    .as_deref()
                    .is_some_and(|id| structs.contains(id)),
                _ => true,
            }) && point.type_definition.as_deref().is_none_or(|reference| {
                points_after
                    .variable_type_by_reference(reference)
                    .is_none_or(|variable_type| variable_types.contains(&variable_type.id))
            })
        })
        .map(|point| point.id.clone())
        .collect();

    let methods: HashSet<String> = points_after
        .methods
        .iter()
        .filter(|method| {
            let Some(parent) = points_after
                .objects
                .iter()
                .find(|object| object.id == method.parent)
            else {
                return false;
            };
            let Some(target) = points_after
                .points
                .iter()
                .find(|point| point.id == method.target)
            else {
                return false;
            };
            if !objects.contains(&parent.id) || !points.contains(&target.id) {
                return false;
            }
            let parent_ns = resolve_layout_namespace(layout, parent.namespace.as_deref());
            let target_ns = resolve_layout_namespace(layout, target.namespace.as_deref());
            parent_ns.is_some() && parent_ns == target_ns
        })
        .map(|method| method.id.clone())
        .collect();

    let views: HashSet<String> = points_after
        .views
        .iter()
        .filter(|view| {
            let Some(view_ns) = resolve_layout_namespace(layout, view.namespace.as_deref()) else {
                return false;
            };
            if view.nodes.is_empty() {
                return false;
            }
            view.nodes.iter().all(|target| {
                if let Some(object) = points_after
                    .objects
                    .iter()
                    .find(|object| object.id == *target)
                {
                    objects.contains(target)
                        && resolve_layout_namespace(layout, object.namespace.as_deref())
                            == Some(view_ns)
                } else if let Some(point) =
                    points_after.points.iter().find(|point| point.id == *target)
                {
                    points.contains(target)
                        && resolve_layout_namespace(layout, point.namespace.as_deref())
                            == Some(view_ns)
                } else {
                    false
                }
            })
        })
        .map(|view| view.id.clone())
        .collect();

    let mut plan = NamespaceExposurePlan::default();
    for old in &points_before.enums {
        let Some(new) = points_after.enums.iter().find(|item| item.id == old.id) else {
            continue;
        };
        let old_registered = layout.enum_nodes.contains_key(&old.id);
        let new_registered = enums.contains(&new.id);
        match (old_registered, new_registered) {
            (true, true) => {
                plan.active_enums.insert(old.id.clone());
            }
            (true, false) => plan.hide_enums.push(old.clone()),
            (false, true) => plan.show_enums.push(new.clone()),
            (false, false) => {}
        }
    }
    for old in &points_before.struct_types {
        let Some(new) = points_after
            .struct_types
            .iter()
            .find(|item| item.id == old.id)
        else {
            continue;
        };
        let old_registered = layout.struct_types.contains_key(&old.id);
        let new_registered = structs.contains(&new.id);
        match (old_registered, new_registered) {
            (true, true) => {
                plan.active_structs.insert(old.id.clone());
            }
            (true, false) => plan.hide_structs.push(old.clone()),
            (false, true) => plan.show_structs.push(new.clone()),
            (false, false) => {}
        }
    }
    for old in &points_before.object_types {
        let Some(new) = points_after
            .object_types
            .iter()
            .find(|item| item.id == old.id)
        else {
            continue;
        };
        let old_registered = layout.object_types.contains_key(&old.id);
        let new_registered = object_types.contains(&new.id);
        match (old_registered, new_registered) {
            (true, true) => {
                plan.active_object_types.insert(old.id.clone());
            }
            (true, false) => plan.hide_object_types.push(old.clone()),
            (false, true) => plan.show_object_types.push(new.clone()),
            (false, false) => {}
        }
    }
    for old in &points_before.variable_types {
        let Some(new) = points_after
            .variable_types
            .iter()
            .find(|item| item.id == old.id)
        else {
            continue;
        };
        let old_registered = layout.variable_types.contains_key(&old.id);
        let new_registered = variable_types.contains(&new.id);
        match (old_registered, new_registered) {
            (true, true) => {
                plan.active_variable_types.insert(old.id.clone());
            }
            (true, false) => plan.hide_variable_types.push(old.clone()),
            (false, true) => plan.show_variable_types.push(new.clone()),
            (false, false) => {}
        }
    }
    for old in &points_before.event_types {
        let Some(new) = points_after
            .event_types
            .iter()
            .find(|item| item.id == old.id)
        else {
            continue;
        };
        let old_registered = layout.event_types.contains_key(&old.id);
        let new_registered = event_types.contains(&new.id);
        match (old_registered, new_registered) {
            (true, true) => {
                plan.active_event_types.insert(old.id.clone());
            }
            (true, false) => plan.hide_event_types.push(old.clone()),
            (false, true) => plan.show_event_types.push(new.clone()),
            (false, false) => {}
        }
    }
    for old in &points_before.objects {
        let Some(new) = points_after.objects.iter().find(|item| item.id == old.id) else {
            continue;
        };
        let old_registered = layout.objects.contains_key(&old.id);
        let new_registered = objects.contains(&new.id);
        match (old_registered, new_registered) {
            (true, true) => {
                plan.active_objects.insert(old.id.clone());
            }
            (true, false) => plan.hide_objects.push(old.clone()),
            (false, true) => plan.show_objects.push(new.clone()),
            (false, false) => {}
        }
    }
    for old in &points_before.points {
        let Some(new) = points_after.points.iter().find(|item| item.id == old.id) else {
            continue;
        };
        let old_registered = point_node_registered(layout, points_before, old);
        let new_registered = points.contains(&new.id);
        match (old_registered, new_registered) {
            (true, true) => {
                plan.active_points.insert(old.id.clone());
            }
            (true, false) => plan.hide_points.push(old.clone()),
            (false, true) => plan.show_points.push(new.clone()),
            (false, false) => {}
        }
    }

    let handled_methods: HashSet<&str> = delta
        .methods_removed
        .iter()
        .map(|method| method.id.as_str())
        .chain(delta.methods_added.iter().map(|method| method.id.as_str()))
        .collect();
    for old in &points_before.methods {
        let Some(new) = points_after.methods.iter().find(|item| item.id == old.id) else {
            continue;
        };
        if handled_methods.contains(old.id.as_str()) {
            continue;
        }
        let old_registered = method_registered_in_layout(layout, points_before, old);
        let new_registered = methods.contains(&new.id);
        match (old_registered, new_registered) {
            (true, false) => plan.hide_methods.push(old.clone()),
            (false, true) => plan.show_methods.push(new.clone()),
            _ => {}
        }
    }
    let handled_views: HashSet<&str> = delta
        .views_removed
        .iter()
        .map(|view| view.id.as_str())
        .chain(delta.views_added.iter().map(|view| view.id.as_str()))
        .collect();
    for old in &points_before.views {
        let Some(new) = points_after.views.iter().find(|item| item.id == old.id) else {
            continue;
        };
        if handled_views.contains(old.id.as_str()) {
            continue;
        }
        let old_registered = view_registered_in_layout(layout, points_before, old);
        let new_registered = views.contains(&new.id);
        match (old_registered, new_registered) {
            (true, false) => plan.hide_views.push(old.clone()),
            (false, true) => plan.show_views.push(new.clone()),
            _ => {}
        }
    }

    // 删除顺序按依赖逆序：子对象先于父对象，子类型先于父类型。
    plan.hide_objects
        .sort_by_key(|object| std::cmp::Reverse(object_depth(object, points_before)));
    let object_type_supers: HashMap<String, Option<String>> = points_before
        .object_types
        .iter()
        .map(|item| {
            let parent = item
                .super_type
                .as_deref()
                .and_then(|super_type| points_before.object_type_by_reference(super_type))
                .map(|parent| parent.id.clone());
            (item.id.clone(), parent)
        })
        .collect();
    plan.hide_object_types
        .sort_by_key(|item| std::cmp::Reverse(super_depth(&item.id, &object_type_supers)));
    let variable_type_supers: HashMap<String, Option<String>> = points_before
        .variable_types
        .iter()
        .map(|item| {
            let parent = item
                .super_type
                .as_deref()
                .and_then(|super_type| points_before.variable_type_by_reference(super_type))
                .map(|parent| parent.id.clone());
            (item.id.clone(), parent)
        })
        .collect();
    plan.hide_variable_types
        .sort_by_key(|item| std::cmp::Reverse(super_depth(&item.id, &variable_type_supers)));
    let event_type_supers: HashMap<String, Option<String>> = points_before
        .event_types
        .iter()
        .map(|item| {
            let parent = item
                .super_type
                .as_deref()
                .and_then(|super_type| points_before.event_type_by_reference(super_type))
                .map(|parent| parent.id.clone());
            (item.id.clone(), parent)
        })
        .collect();
    plan.hide_event_types
        .sort_by_key(|item| std::cmp::Reverse(super_depth(&item.id, &event_type_supers)));
    plan
}

fn ensure_compatible_point(
    old: &PointConfig,
    next: &PointConfig,
    points: &PointsConfig,
) -> Result<()> {
    if old.data_type != next.data_type {
        if !point_data_type_change_supported(old.data_type, next.data_type) {
            bail!(
                "点位 {} 数据类型变化（{:?} -> {:?}）不受支持，变更被拒绝并继续使用旧配置",
                next.id,
                old.data_type,
                next.data_type
            );
        }
        if !point_type_definition_data_type_matches(points, next) {
            bail!(
                "点位 {} 的数据类型变化与类型定义 {} 不兼容，变更被拒绝并继续使用旧配置",
                next.id,
                next.type_definition.as_deref().unwrap_or_default()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"
[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[objects]]
id = "Other"
browse_name = "Other"
display_name = "Other"

[[enums]]
id = "Mode"
display_name = "Mode"
variants = [ { name = "Idle", value = 0 }, { name = "Run", value = 1 } ]

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
description = "旧描述"
engineering_unit = "°C"
data_type = "double"
initial_value = 25.0
access = "read_write"
limits = { min = 0.0, max = 100.0 }

[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 1.2
access = "read_write"
"#;

    fn parse(text: &str) -> PointsConfig {
        toml::from_str(text).expect("测试 points 配置应可解析")
    }

    /// 在 Pressure 点位块里插入一行字段。
    fn with_pressure_field(line: &str) -> String {
        BASE.replace(
            r#"id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure""#,
            &format!(
                r#"id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
{line}"#
            ),
        )
    }

    #[test]
    fn classifies_metadata_update_add_and_remove() {
        let current = parse(BASE);
        // next：Temperature 更新元数据；Pressure 删除；Flow 新增。
        let next = parse(
            &BASE
                .replace(
                    r#"display_name = "Temperature""#,
                    r#"display_name = "温度""#,
                )
                .replace(r#"description = "旧描述""#, r#"description = "新描述""#)
                .replace(
                    "limits = { min = 0.0, max = 100.0 }",
                    "limits = { min = -10.0, max = 120.0 }",
                )
                .replace(
                    r#"[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 1.2
access = "read_write""#,
                    r#"[[points]]
id = "Flow"
parent = "Process"
browse_name = "Flow"
display_name = "Flow"
data_type = "double"
initial_value = 5.0
access = "read_only""#,
                ),
        );
        let delta = classify_points_delta(&current, &next).expect("应可增量应用");
        assert_eq!(
            delta
                .added
                .iter()
                .map(|p| p.id.as_str())
                .collect::<Vec<_>>(),
            vec!["Flow"]
        );
        assert_eq!(
            delta
                .updated
                .iter()
                .map(|p| p.id.as_str())
                .collect::<Vec<_>>(),
            vec!["Temperature"]
        );
        assert_eq!(
            delta
                .removed
                .iter()
                .map(|p| p.id.as_str())
                .collect::<Vec<_>>(),
            vec!["Pressure"]
        );
        assert!(!delta.is_empty());
    }

    #[test]
    fn classifies_engineering_range_write_limits_and_unit_changes() {
        const ENGINEERING_BASE: &str = r#"
[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
engineering_unit = "°C"
data_type = "double"
initial_value = 25.0
access = "read_write"

[points.engineering_range]
low = 0.0
high = 200.0

[points.write_limits]
min = 0.0
max = 150.0
"#;
        let current = parse(ENGINEERING_BASE);
        let unchanged =
            classify_points_delta(&current, &parse(ENGINEERING_BASE)).expect("相同配置应为空增量");
        assert!(unchanged.updated.is_empty());

        let high_changed = ENGINEERING_BASE.replace("high = 200.0", "high = 250.0");
        let delta = classify_points_delta(&current, &parse(&high_changed))
            .expect("engineering_range 变化应可增量");
        assert_eq!(delta.updated.len(), 1);
        assert_eq!(delta.updated[0].id, "Temperature");

        let max_changed = ENGINEERING_BASE.replace("max = 150.0", "max = 140.0");
        let delta = classify_points_delta(&current, &parse(&max_changed))
            .expect("write_limits 变化应可增量");
        assert_eq!(delta.updated.len(), 1);
        assert_eq!(delta.updated[0].id, "Temperature");

        let unit_changed = ENGINEERING_BASE.replace(
            r#"engineering_unit = "°C""#,
            "engineering_unit = \"°C\"\nengineering_unit_id = 4408652",
        );
        let delta = classify_points_delta(&current, &parse(&unit_changed))
            .expect("engineering_unit_id 变化应可增量");
        assert_eq!(delta.updated.len(), 1);
        assert_eq!(delta.updated[0].id, "Temperature");

        // 移除 write_limits 与写入限制只影响写入校验，不应强制整代重建。
        let no_limits =
            ENGINEERING_BASE.replace("\n[points.write_limits]\nmin = 0.0\nmax = 150.0\n", "\n");
        let delta =
            classify_points_delta(&current, &parse(&no_limits)).expect("write_limits 移除应可增量");
        assert_eq!(delta.updated.len(), 1);
        assert_eq!(delta.updated[0].id, "Temperature");
    }

    #[test]
    fn identical_config_is_empty_delta() {
        let current = parse(BASE);
        let delta = classify_points_delta(&current, &parse(BASE)).expect("相同配置应为空增量");
        assert!(delta.is_empty());
    }

    #[test]
    fn rejects_non_point_section_changes() {
        let current = parse(BASE);

        let objects = parse(&format!(
            "{BASE}\n[[objects]]\nid = \"Extra\"\nbrowse_name = \"Extra\"\ndisplay_name = \"Extra\"\n"
        ));
        let delta = classify_points_delta(&current, &objects).expect("新增对象应可增量");
        assert_eq!(delta.objects_added.len(), 1);
        assert_eq!(delta.objects_added[0].id, "Extra");
        assert!(delta.objects_removed.is_empty());

        let renamed = parse(&format!(
            "{BASE}\n[[objects]]\nid = \"Extra\"\nbrowse_name = \"Extra\"\ndisplay_name = \"Extra2\"\ndescription = \"更新\"\n"
        ));
        let delta = classify_points_delta(&objects, &renamed).expect("对象元数据应可增量");
        assert_eq!(delta.objects_updated.len(), 1);
        assert_eq!(delta.objects_updated[0].display_name, "Extra2");
        assert_eq!(
            delta.objects_updated[0].description.as_deref(),
            Some("更新")
        );

        let rebrowsed = parse(&format!(
            "{BASE}\n[[objects]]\nid = \"Extra\"\nbrowse_name = \"Extra2\"\ndisplay_name = \"Extra\"\n"
        ));
        let delta =
            classify_points_delta(&objects, &rebrowsed).expect("对象 BrowseName 变更应可增量");
        assert_eq!(delta.objects_updated.len(), 1);
        assert_eq!(delta.objects_updated[0].browse_name, "Extra2");

        let event_rule = "[[events]]\nid = \"High\"\ndisplay_name = \"High\"\nsource = \"Process\"\npoint = \"Temperature\"\ncondition = \"above\"\nthreshold = 50.0\nseverity = 600\nmessage = \"hot\"\n";
        let event_source = parse(&format!("{BASE}\n{event_rule}"));
        let renamed_event_source = parse(&format!(
            "{}\n{event_rule}",
            BASE.replace(
                "browse_name = \"Process\"",
                "browse_name = \"ProcessRenamed\""
            )
        ));
        let event_delta = classify_points_delta(&event_source, &renamed_event_source)
            .expect("事件源对象 BrowseName 变更应可增量");
        assert_eq!(event_delta.objects_updated.len(), 1);
        assert_eq!(event_delta.objects_updated[0].browse_name, "ProcessRenamed");

        let enums = parse(&BASE.replace(
            r#"variants = [ { name = "Idle", value = 0 }, { name = "Run", value = 1 } ]"#,
            r#"variants = [ { name = "Idle", value = 0 }, { name = "Run", value = 1 }, { name = "Fault", value = 2 } ]"#,
        ));
        let enum_delta =
            classify_points_delta(&current, &enums).expect("枚举变体变更应走增量热更新");
        assert_eq!(enum_delta.enums_updated.len(), 1);
        assert_eq!(enum_delta.enums_updated[0].variants.len(), 3);

        let events = parse(&format!(
            "{BASE}\n[[events]]\nid = \"High\"\ndisplay_name = \"High\"\nsource = \"Process\"\npoint = \"Temperature\"\ncondition = \"above\"\nthreshold = 50.0\nseverity = 600\nmessage = \"hot\"\n"
        ));
        classify_points_delta(&current, &events).expect("新增 Events 规则应走增量热更新");

        let history = parse(&format!("{BASE}\n[history]\ncapacity = 16\n"));
        let delta = classify_points_delta(&current, &history).expect("history 容量变化应可增量");
        assert!(delta.is_empty());
        let history_toggle = parse(&format!("{BASE}\n[history]\nenabled = false\n"));
        classify_points_delta(&current, &history_toggle)
            .expect("history enabled 开关应走增量热更新");
    }

    #[test]
    fn classifies_method_add_update_and_remove() {
        let base = parse(&format!(
            "{BASE}\n[[methods]]\nid = \"Reset\"\ndisplay_name = \"Reset\"\nparent = \"Process\"\nrole = \"operator\"\ntarget = \"Temperature\"\nvalue = 0\n"
        ));
        let with_second = parse(&format!(
            "{BASE}\n[[methods]]\nid = \"Reset\"\ndisplay_name = \"Reset\"\nparent = \"Process\"\nrole = \"operator\"\ntarget = \"Temperature\"\nvalue = 0\n\n[[methods]]\nid = \"SetPressure\"\ndisplay_name = \"Set Pressure\"\nparent = \"Process\"\nrole = \"operator\"\ntarget = \"Pressure\"\ninput_args = [{{ name = \"Value\", type = \"double\" }}]\n"
        ));
        let delta = classify_points_delta(&base, &with_second).expect("新增方法应可增量应用");
        assert!(delta.added.is_empty() && delta.removed.is_empty() && delta.updated.is_empty());
        assert_eq!(delta.methods_added.len(), 1);
        assert_eq!(delta.methods_added[0].id, "SetPressure");
        assert!(delta.methods_removed.is_empty());

        let updated = parse(&format!(
            "{BASE}\n[[methods]]\nid = \"Reset\"\ndisplay_name = \"Reset\"\nparent = \"Process\"\nrole = \"operator\"\ntarget = \"Temperature\"\nvalue = 1\n"
        ));
        let delta = classify_points_delta(&base, &updated).expect("修改方法应可增量应用");
        assert_eq!(delta.methods_removed.len(), 1);
        assert_eq!(
            delta.methods_removed[0]
                .value
                .as_ref()
                .and_then(|v| v.as_integer()),
            Some(0)
        );
        assert_eq!(delta.methods_added.len(), 1);
        assert_eq!(
            delta.methods_added[0]
                .value
                .as_ref()
                .and_then(|v| v.as_integer()),
            Some(1)
        );

        let delta = classify_points_delta(&base, &parse(BASE)).expect("删除方法应可增量应用");
        assert_eq!(delta.methods_removed.len(), 1);
        assert_eq!(delta.methods_removed[0].id, "Reset");
        assert!(delta.methods_added.is_empty());
    }

    #[test]
    fn classifies_view_add_update_and_remove() {
        let base = parse(&format!(
            "{BASE}\n[[views]]\nid = \"V\"\ndisplay_name = \"V\"\nnodes = [\"Temperature\"]\n"
        ));
        let with_second = parse(&format!(
            "{BASE}\n[[views]]\nid = \"V\"\ndisplay_name = \"V\"\nnodes = [\"Temperature\"]\n\n[[views]]\nid = \"V2\"\ndisplay_name = \"V2\"\nnodes = [\"Pressure\"]\n"
        ));
        let delta = classify_points_delta(&base, &with_second).expect("新增 View 应可增量应用");
        assert_eq!(delta.views_added.len(), 1);
        assert_eq!(delta.views_added[0].id, "V2");
        assert!(delta.views_removed.is_empty());

        let updated = parse(&format!(
            "{BASE}\n[[views]]\nid = \"V\"\ndisplay_name = \"V\"\nnodes = [\"Temperature\", \"Pressure\"]\n"
        ));
        let delta = classify_points_delta(&base, &updated).expect("修改 View 应可增量应用");
        assert_eq!(delta.views_removed.len(), 1);
        assert_eq!(delta.views_added.len(), 1);
        assert_eq!(delta.views_added[0].nodes.len(), 2);

        let delta = classify_points_delta(&base, &parse(BASE)).expect("删除 View 应可增量应用");
        assert_eq!(delta.views_removed.len(), 1);
        assert_eq!(delta.views_removed[0].id, "V");
        assert!(delta.views_added.is_empty());
    }

    #[test]
    fn classifies_point_reference_and_role_updates() {
        let current = parse(BASE);
        let moved = BASE.replace(
            r#"id = "Pressure"
parent = "Process""#,
            r#"id = "Pressure"
parent = "Other""#,
        );
        let delta =
            classify_points_delta(&current, &parse(&moved)).expect("点位父对象变化应可增量");
        assert_eq!(
            delta
                .updated
                .iter()
                .map(|p| p.id.as_str())
                .collect::<Vec<_>>(),
            vec!["Pressure"]
        );

        let typed = with_pressure_field("type_definition = \"i=63\"");
        let delta = classify_points_delta(&current, &parse(&typed)).expect("点位类型引用应可增量");
        assert_eq!(delta.updated.len(), 1);

        let roles = with_pressure_field("read_roles = [\"operator\"]");
        let delta = classify_points_delta(&current, &parse(&roles)).expect("点位角色变化应可增量");
        assert_eq!(delta.updated.len(), 1);

        let readonly = BASE.replace(
            r#"initial_value = 1.2
access = "read_write""#,
            r#"initial_value = 1.2
access = "read_only""#,
        );
        let delta =
            classify_points_delta(&current, &parse(&readonly)).expect("点位 access 变化应可增量");
        assert_eq!(delta.updated.len(), 1);

        let no_limits = current.clone();
        let text = BASE.replace("limits = { min = 0.0, max = 100.0 }\n", "");
        let delta =
            classify_points_delta(&no_limits, &parse(&text)).expect("点位 limits 有无变化应可增量");
        assert_eq!(delta.updated.len(), 1);

        let renamed = BASE.replace(
            r#"browse_name = "Pressure""#,
            r#"browse_name = "Pressure2""#,
        );
        let delta = classify_points_delta(&current, &parse(&renamed))
            .expect("点位 BrowseName 变化应可增量");
        assert_eq!(delta.updated.len(), 1);
        assert_eq!(delta.updated[0].browse_name, "Pressure2");
    }

    #[test]
    fn rejects_incompatible_existing_point_changes() {
        let current = parse(BASE);
        let cases: Vec<(&str, String)> = vec![(
            "unexpanded struct data_type",
            BASE.replace(
                r#"browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 1.2"#,
                r#"browse_name = "Pressure"
display_name = "Pressure"
data_type = "struct"
initial_value = 1.2"#,
            ),
        )];
        for (name, text) in cases {
            let next = parse(&text);
            assert!(
                classify_points_delta(&current, &next).is_err(),
                "点位 {name} 变化不应被判定为可增量"
            );
        }

        let scalar_changed = parse(&BASE.replace(
            r#"browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 1.2"#,
            r#"browse_name = "Pressure"
display_name = "Pressure"
data_type = "int32"
initial_value = 1"#,
        ));
        let delta =
            classify_points_delta(&current, &scalar_changed).expect("标量数据类型切换应可增量");
        assert_eq!(delta.updated.len(), 1);
        assert_eq!(delta.updated[0].id, "Pressure");
        assert_eq!(
            delta.updated[0].data_type,
            comm_points::PointDataType::Int32
        );
    }

    #[test]
    fn classifies_type_browse_name_and_struct_super_type_updates() {
        const TYPES: &str = r#"
[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[enums]]
id = "Mode"
browse_name = "Mode"
display_name = "模式"
variants = [ { name = "Idle", value = 0 }, { name = "Run", value = 1 } ]

[[struct_types]]
id = "Pid"
browse_name = "Pid"
display_name = "PID"
super_type = "i=22"
fields = [ { name = "Kp", data_type = "double" } ]

[[object_types]]
id = "TankType"
browse_name = "TankType"
display_name = "储罐"

[[variable_types]]
id = "TempType"
browse_name = "TempType"
display_name = "温度类型"
data_type = "double"

[[event_types]]
id = "High"
browse_name = "High"
display_name = "高温"
fields = [ { name = "Value", data_type = "double" } ]

[[points]]
id = "TypedTemp"
parent = "Process"
browse_name = "TypedTemp"
display_name = "类型化温度"
data_type = "double"
access = "read_only"
type_definition = "TempType"
"#;
        let current = parse(TYPES);
        let renamed = parse(
            &TYPES
                .replace(r#"browse_name = "Mode""#, r#"browse_name = "ModeV2""#)
                .replace(r#"browse_name = "Pid""#, r#"browse_name = "PidV2""#)
                .replace(r#"super_type = "i=22""#, r#"super_type = "i=887""#)
                .replace(
                    r#"browse_name = "TankType""#,
                    r#"browse_name = "TankTypeV2""#,
                )
                .replace(
                    r#"browse_name = "TempType""#,
                    r#"browse_name = "TempTypeV2""#,
                )
                .replace(r#"browse_name = "High""#, r#"browse_name = "HighV2""#),
        );
        let delta = classify_points_delta(&current, &renamed)
            .expect("类型 BrowseName 与结构父类型应可增量");
        assert_eq!(delta.enums_updated.len(), 1);
        assert_eq!(delta.structs_updated.len(), 1);
        assert_eq!(delta.object_types_updated.len(), 1);
        assert_eq!(delta.variable_types_updated.len(), 1);
        assert_eq!(delta.event_types_updated.len(), 1);

        let enum_namespace = parse(&TYPES.replace(
            r#"browse_name = "Mode""#,
            "browse_name = \"Mode\"\nnamespace = \"urn:other\"",
        ));
        let delta = classify_points_delta(&current, &enum_namespace)
            .expect("自定义类型 namespace 变更应走增量迁移");
        assert_eq!(delta.enums_updated.len(), 1);
        let struct_namespace = parse(&TYPES.replace(
            r#"browse_name = "Pid""#,
            "browse_name = \"Pid\"\nnamespace = \"urn:other\"",
        ));
        let delta = classify_points_delta(&current, &struct_namespace)
            .expect("结构 namespace 变更应走增量迁移");
        assert_eq!(delta.structs_updated.len(), 1);
        let object_type_namespace = parse(&TYPES.replace(
            r#"browse_name = "TankType""#,
            "browse_name = \"TankType\"\nnamespace = \"urn:other\"",
        ));
        let delta = classify_points_delta(&current, &object_type_namespace)
            .expect("ObjectType namespace 变更应走增量迁移");
        assert_eq!(delta.object_types_updated.len(), 1);
        let variable_type_namespace = parse(&TYPES.replace(
            r#"browse_name = "TempType""#,
            "browse_name = \"TempType\"\nnamespace = \"urn:other\"",
        ));
        let delta = classify_points_delta(&current, &variable_type_namespace)
            .expect("VariableType namespace 变更应走增量迁移");
        assert_eq!(delta.variable_types_updated.len(), 1);
        let event_type_namespace = parse(&TYPES.replace(
            r#"browse_name = "High""#,
            "browse_name = \"High\"\nnamespace = \"urn:other\"",
        ));
        let delta = classify_points_delta(&current, &event_type_namespace)
            .expect("EventType namespace 变更应走增量迁移");
        assert_eq!(delta.event_types_updated.len(), 1);

        let changed_fields = parse(&TYPES.replace(
            r#"fields = [ { name = "Kp", data_type = "double" } ]"#,
            r#"fields = [ { name = "Kp", data_type = "double" }, { name = "Ki", data_type = "double" } ]"#,
        ));
        let delta =
            classify_points_delta(&current, &changed_fields).expect("结构字段变更应走增量热更新");
        assert_eq!(delta.structs_updated.len(), 1);
        assert_eq!(delta.structs_updated[0].fields.len(), 2);

        let compatible_type_changed = parse(&TYPES.replace(
            r#"[[variable_types]]
id = "TempType"
browse_name = "TempType"
display_name = "温度类型"
data_type = "double"

[[event_types]]"#,
            r#"[[variable_types]]
id = "TempType"
browse_name = "TempType"
display_name = "温度类型"

[[event_types]]"#,
        ));
        let delta = classify_points_delta(&current, &compatible_type_changed)
            .expect("现有实例数据类型兼容的 VariableType data_type 变更应可增量");
        assert_eq!(delta.variable_types_updated.len(), 1);
        assert_eq!(delta.variable_types_updated[0].id, "TempType");

        let referenced_type_changed = parse(&TYPES.replace(
            r#"data_type = "double"

[[event_types]]"#,
            r#"data_type = "int32"

[[event_types]]"#,
        ));
        assert!(err(&current, &referenced_type_changed).contains("实例或子类型"));

        let node_id_reference = parse(&TYPES.replace(
            r#"type_definition = "TempType""#,
            r#"type_definition = "ns=1;s=TempType""#,
        ));
        assert!(err(&node_id_reference, &referenced_type_changed).contains("实例或子类型"));
    }

    #[test]
    fn variable_type_subtype_data_type_changes_are_classified() {
        let typed = |base_type: &str, child_type: &str| {
            format!(
                r#"
[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[variable_types]]
id = "BaseTempType"
browse_name = "BaseTempType"
display_name = "基础温度类型"
{base_type}
[[variable_types]]
id = "ChildTempType"
browse_name = "ChildTempType"
display_name = "子温度类型"
super_type = "BaseTempType"
{child_type}
[[points]]
id = "TypedTemp"
parent = "Process"
browse_name = "TypedTemp"
display_name = "类型化温度"
data_type = "double"
initial_value = 1.5
access = "read_only"
type_definition = "ChildTempType"
"#
            )
        };
        let base = parse(&typed("", ""));
        let parent_changed = parse(&typed("data_type = \"double\"\n", ""));
        assert!(err(&base, &parent_changed).contains("实例或子类型"));

        let compatible = parse(&typed(
            "data_type = \"double\"\n",
            "data_type = \"double\"\n",
        ));
        let delta = classify_points_delta(&base, &compatible)
            .expect("父类型与子类型同步切换到兼容 DataType 应可增量");
        assert_eq!(delta.variable_types_updated.len(), 2);

        let child_mismatch = parse(&typed(
            "data_type = \"double\"\n",
            "data_type = \"int32\"\n",
        ));
        assert!(err(&base, &child_mismatch).contains("实例或子类型"));

        let broadened = parse(&typed("", "data_type = \"double\"\n"));
        let delta = classify_points_delta(&compatible, &broadened)
            .expect("父类型放宽到 BaseDataType 时已有 Double 子类型应兼容");
        assert_eq!(delta.variable_types_updated.len(), 1);
        assert_eq!(delta.variable_types_updated[0].id, "BaseTempType");
    }

    #[test]
    fn classifies_point_enum_and_struct_reference_switches() {
        const SWITCH: &str = r#"
[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[enums]]
id = "ModeA"
browse_name = "ModeA"
display_name = "模式 A"
variants = [ { name = "Idle", value = 0 }, { name = "Run", value = 1 } ]

[[enums]]
id = "ModeB"
browse_name = "ModeB"
display_name = "模式 B"
variants = [ { name = "Idle", value = 0 }, { name = "Run", value = 1 } ]

[[struct_types]]
id = "PidA"
browse_name = "PidA"
display_name = "PID A"
fields = [ { name = "Kp", data_type = "double" } ]

[[struct_types]]
id = "PidB"
browse_name = "PidB"
display_name = "PID B"
fields = [ { name = "Kp", data_type = "double" } ]

[[points]]
id = "Mode"
parent = "Process"
browse_name = "Mode"
display_name = "模式"
data_type = "enum"
enum_type = "ModeA"
initial_value = "Run"
access = "read_write"

[[points]]
id = "Pid"
parent = "Process"
browse_name = "Pid"
display_name = "PID"
data_type = "structure"
struct_type = "PidA"
initial_value = { Kp = 1.0 }
access = "read_only"
"#;
        let current = parse(SWITCH);
        let switched = parse(
            &SWITCH
                .replace(r#"enum_type = "ModeA""#, r#"enum_type = "ModeB""#)
                .replace(r#"struct_type = "PidA""#, r#"struct_type = "PidB""#),
        );
        let delta =
            classify_points_delta(&current, &switched).expect("点位枚举/结构类型引用切换应可增量");
        assert_eq!(delta.updated.len(), 2);
        assert!(delta.added.is_empty() && delta.removed.is_empty());
    }

    #[test]
    fn point_type_change_checks_explicit_type_definition_constraint() {
        let typed = |point_type: &str, type_definition: &str| {
            format!(
                r#"
[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[variable_types]]
id = "TempType"
browse_name = "TempType"
display_name = "温度类型"
data_type = "double"

[[points]]
id = "TypedTemp"
parent = "Process"
browse_name = "TypedTemp"
display_name = "类型化温度"
data_type = "{point_type}"
access = "read_only"
type_definition = "{type_definition}"
"#
            )
        };
        let current = parse(&typed("double", "TempType"));
        let point_changed = parse(&typed("int32", "TempType"));
        assert!(err(&current, &point_changed).contains("类型定义"));

        let node_id_reference = parse(&typed("double", "ns=1;s=TempType"));
        let node_id_point_changed = parse(&typed("int32", "ns=1;s=TempType"));
        assert!(err(&node_id_reference, &node_id_point_changed).contains("类型定义"));

        let both_changed = parse(&typed("int32", "TempType").replace(
            r#"display_name = "温度类型"
data_type = "double""#,
            r#"display_name = "温度类型"
data_type = "int32""#,
        ));
        let delta = classify_points_delta(&current, &both_changed)
            .expect("点位与 VariableType 同步切换到兼容类型应可增量");
        assert_eq!(delta.variable_types_updated.len(), 1);
        assert_eq!(delta.updated.len(), 1);
    }

    fn err(current: &PointsConfig, next: &PointsConfig) -> String {
        format!("{:#}", classify_points_delta(current, next).unwrap_err())
    }
}
