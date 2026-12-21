//! Browse / BrowseNext 响应中的受限节点引用过滤。
//!
//! open62541 的 `allowBrowseNode` 只检查被浏览的起始节点，父对象 `Process` 的
//! 引用列表仍会直接返回无读权限的子节点。这里在服务层包装 Browse/BrowseNext
//! 回调：先交给 open62541 生成原始响应（保留其分页与 ContinuationPoint 语义），
//! 再按当前会话的 `allowBrowseNode` 逐条过滤 References。每一页响应独立过滤，
//! 因此 BrowseNext 续页同样不会泄露受限节点。
//!
//! 兼容性约束：该实现依赖 open62541-sys 0.6.5 的内部服务描述表布局、`UA_Session`
//! 前缀布局与 DefaultBinary 二进制服务 ID。升级 open62541 时必须重新核对布局并
//! 运行 `apps/opcua-server/tests/auth.rs` 的分页裁剪用例；若布局变化，安装钩子会
//! 失败并拒绝启用角色授权，而不是静默退化为泄露引用。

use std::{
    ffi::c_void,
    ptr,
    sync::{
        Once,
        atomic::{AtomicBool, AtomicPtr, Ordering},
    },
};

use open62541_sys::{
    self as sys, UA_NS0ID_BROWSENEXTREQUEST_ENCODING_DEFAULTBINARY,
    UA_NS0ID_BROWSEREQUEST_ENCODING_DEFAULTBINARY,
};

use super::service_hook::{ServiceCallback, replace_service_callback};

static PATCH_BROWSE: Once = Once::new();
static PATCHED: AtomicBool = AtomicBool::new(false);
static ORIGINAL_BROWSE: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static ORIGINAL_BROWSE_NEXT: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());

/// 安装进程级 Browse/BrowseNext 过滤钩子；保证只安装一次。
pub(crate) fn ensure_browse_filter_patch() -> bool {
    PATCH_BROWSE.call_once(|| unsafe {
        let Some(original_browse) = replace_service_callback(
            UA_NS0ID_BROWSEREQUEST_ENCODING_DEFAULTBINARY,
            filtered_browse,
        ) else {
            return;
        };
        ORIGINAL_BROWSE.store(original_browse as *mut c_void, Ordering::Release);

        let Some(original_browse_next) = replace_service_callback(
            UA_NS0ID_BROWSENEXTREQUEST_ENCODING_DEFAULTBINARY,
            filtered_browse_next,
        ) else {
            return;
        };
        ORIGINAL_BROWSE_NEXT.store(original_browse_next as *mut c_void, Ordering::Release);
        PATCHED.store(true, Ordering::Release);
    });
    PATCHED.load(Ordering::Acquire)
}

/// open62541 内部 `UA_Session` 前缀（字段顺序取自 `ua_session.h`）。
///
/// 只读取 `session_id` 与 `context` 透传给 `AccessControl.allowBrowseNode`，
/// 不解释 `context` 的具体类型，因此对其他访问控制实现同样保持通用。
#[repr(C)]
struct RawSessionPrefix {
    next: *mut c_void,
    channel: *mut c_void,
    session_id: sys::UA_NodeId,
    authentication_token: sys::UA_NodeId,
    session_name: sys::UA_String,
    activated: sys::UA_Boolean,
    session_sp: *mut c_void,
    session_sp_context: *mut c_void,
    context: *mut c_void,
}

/// `UA_BrowseResponse` 与 `UA_BrowseNextResponse` 共享的结果数组前缀。
#[repr(C)]
struct BrowseResponsePrefix {
    response_header: sys::UA_ResponseHeader,
    results_size: usize,
    results: *mut sys::UA_BrowseResult,
}

unsafe extern "C" fn filtered_browse(
    server: *mut c_void,
    session: *mut c_void,
    request: *const c_void,
    response: *mut c_void,
) -> bool {
    unsafe {
        call_and_filter(
            ORIGINAL_BROWSE.load(Ordering::Acquire),
            server,
            session,
            request,
            response,
        )
    }
}

unsafe extern "C" fn filtered_browse_next(
    server: *mut c_void,
    session: *mut c_void,
    request: *const c_void,
    response: *mut c_void,
) -> bool {
    unsafe {
        call_and_filter(
            ORIGINAL_BROWSE_NEXT.load(Ordering::Acquire),
            server,
            session,
            request,
            response,
        )
    }
}

unsafe fn call_and_filter(
    original_ptr: *mut c_void,
    server: *mut c_void,
    session: *mut c_void,
    request: *const c_void,
    response: *mut c_void,
) -> bool {
    if original_ptr.is_null() {
        return false;
    }
    let original: ServiceCallback = unsafe { std::mem::transmute(original_ptr) };
    let done = unsafe { original(server, session, request, response) };
    if done && !server.is_null() && !session.is_null() && !response.is_null() {
        unsafe { filter_response(server, session, response) };
    }
    done
}

/// 逐页按目标节点权限过滤响应 References。
///
/// 无会话上下文（管理会话、未启用节点级授权的默认服务）直接跳过；有会话上下文
/// 则调用服务端配置的 `allowBrowseNode`，保持与直接 Browse/属性读取判定一致。
unsafe fn filter_response(server: *mut c_void, session: *mut c_void, response: *mut c_void) {
    let session = unsafe { &*(session.cast::<RawSessionPrefix>()) };
    if session.context.is_null() {
        return;
    }
    let config = unsafe { sys::UA_Server_getConfig(server.cast::<sys::UA_Server>()) };
    if config.is_null() {
        return;
    }
    let Some(allow_browse_node) = (unsafe { (*config).accessControl.allowBrowseNode }) else {
        return;
    };
    let response = unsafe { &mut *(response.cast::<BrowseResponsePrefix>()) };
    if response.results.is_null() || response.results_size == 0 {
        return;
    }
    let results =
        unsafe { std::slice::from_raw_parts_mut(response.results, response.results_size) };
    for result in results {
        if result.references.is_null() || result.referencesSize == 0 {
            continue;
        }
        let references =
            unsafe { std::slice::from_raw_parts_mut(result.references, result.referencesSize) };
        let mut write = 0;
        for read in 0..references.len() {
            let allowed = unsafe {
                allow_browse_node(
                    server.cast(),
                    &mut (*config).accessControl,
                    &session.session_id,
                    session.context,
                    &references[read].nodeId.nodeId,
                    ptr::null_mut(),
                )
            };
            if allowed {
                if write != read {
                    unsafe {
                        ptr::copy_nonoverlapping(
                            references.as_ptr().add(read),
                            references.as_mut_ptr().add(write),
                            1,
                        );
                    }
                }
                write += 1;
            } else {
                // 被过滤项不再位于新的 referencesSize 范围内，必须立即清理其深拷贝字段。
                unsafe { sys::UA_ReferenceDescription_clear(&mut references[read]) };
            }
        }
        result.referencesSize = write;
    }
}
