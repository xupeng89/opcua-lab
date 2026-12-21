//! open62541 内部服务描述表的受控补丁入口。
//!
//! open62541 未提供公开的服务级拦截 API，但内部 `serviceDescriptions` 表可通过
//! `getServiceDescription(requestTypeId)` 取得；项目已有 LDS 补丁 FindServers 的先例。
//! 这里统一封装表布局与替换函数，避免多个服务钩子各自复制内部结构定义。

use std::ffi::c_void;

pub(crate) type ServiceCallback =
    unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_void, *mut c_void) -> bool;

/// open62541 内部 `UA_ServiceDescription` 的内存布局（`UA_ENABLE_DIAGNOSTICS=ON`）。
#[repr(C)]
struct ServiceDescription {
    request_type_id: u32,
    counter_offset: u16,
    session_required: bool,
    service_callback: Option<ServiceCallback>,
    request_type: *const c_void,
    response_type: *const c_void,
}

unsafe extern "C" {
    fn getServiceDescription(request_type_id: u32) -> *mut ServiceDescription;
}

/// 替换指定服务的全局回调，返回被替换的原回调；服务不存在时返回 `None`。
pub(crate) unsafe fn replace_service_callback(
    request_type_id: u32,
    replacement: ServiceCallback,
) -> Option<ServiceCallback> {
    let description = unsafe { getServiceDescription(request_type_id) };
    if description.is_null() {
        return None;
    }
    let slot = unsafe { &mut (*description).service_callback };
    let original = (*slot)?;
    *slot = Some(replacement);
    Some(original)
}
