//! 不受信对端证书落盘（rejected 目录）。
//!
//! open62541 的 filestore 证书组自带 `rejected/` 目录，本工程用的是 mbedtls
//! memory store：校验失败只返回状态码，对端证书不留痕。这里在
//! `UA_CertificateGroup::verifyCertificate` 外面包一层——先交给原实现校验，
//! 失败时把对端证书 DER 按 `CN[指纹].der` 写进 rejected 目录，运维核对后
//! 再人工移入 `security.trust_list`，流程与商用栈一致。
//!
//! 只在启用安全策略且配置了 `security.rejected_dir` 时安装，默认不落盘。

use std::{
    collections::HashSet,
    ffi::CStr,
    fs,
    path::{Path, PathBuf},
    ptr,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use open62541::{DataType as _, ua};
use open62541_sys::{
    UA_Boolean, UA_ByteString, UA_CertificateGroup, UA_CertificateUtils_getSubjectName,
    UA_CertificateUtils_getThumbprint, UA_STATUSCODE_BADINTERNALERROR, UA_STATUSCODE_GOOD,
    UA_StatusCode, UA_StatusCode_name, UA_String, UA_String_clear, UA_TrustListDataType,
};

/// 单张对端证书落盘上限。超过视为异常输入，只记日志不落盘。
const MAX_CERTIFICATE_BYTES: usize = 64 * 1024;
/// rejected 目录默认保留的文件数；超出后按修改时间删最旧的。
pub(crate) const DEFAULT_MAX_REJECTED: usize = 100;
/// 文件名里 CN 的最大字符数，避免超出文件系统限制。
const MAX_CN_CHARS: usize = 48;

/// rejected 目录与写盘状态。
pub(crate) struct RejectedStore {
    dir: PathBuf,
    max_files: usize,
    /// 已经写过的文件名；同一张证书反复被拒时不再重复写盘和刷日志。
    written: Mutex<HashSet<String>>,
}

impl RejectedStore {
    pub(crate) fn new(dir: PathBuf, max_files: usize) -> Self {
        Self {
            dir,
            max_files: max_files.max(1),
            written: Mutex::new(HashSet::new()),
        }
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(crate) fn max_files(&self) -> usize {
        self.max_files
    }

    /// 落盘一张被拒绝的证书；成功写入返回文件路径。
    ///
    /// 同步写盘：只在校验失败时发生，一次握手一张证书，大小受限，不引入额外线程。
    fn record(&self, certificate: &[u8], source: &str, status: UA_StatusCode) -> Option<PathBuf> {
        if certificate.len() < 64 || certificate.len() > MAX_CERTIFICATE_BYTES {
            comm_core::log_err!(
                "[CertRejected] 证书长度异常（{} 字节），不落盘 source={source}",
                certificate.len()
            );
            return None;
        }

        let Some((subject, thumbprint)) = certificate_identity(certificate) else {
            comm_core::log_err!("[CertRejected] 无法解析对端证书指纹，不落盘 source={source}");
            return None;
        };

        let file_name = rejected_file_name(&subject, &thumbprint);
        let path = self.dir.join(&file_name);
        if let Ok(written) = self.written.lock()
            && written.contains(&file_name)
            && path.is_file()
        {
            return None;
        }

        if let Err(err) = fs::create_dir_all(&self.dir) {
            comm_core::log_err!("[CertRejected] 创建目录 {} 失败: {err}", self.dir.display());
            return None;
        }
        if let Err(err) = fs::write(&path, certificate) {
            comm_core::log_err!("[CertRejected] 写入 {} 失败: {err}", path.display());
            return None;
        }
        if let Ok(mut written) = self.written.lock() {
            written.insert(file_name);
        }
        if let Err(err) = self.prune() {
            comm_core::log_err!("[CertRejected] 清理目录 {} 失败: {err}", self.dir.display());
        }

        comm_core::log_out!(
            "[CertRejected] ts={} source={} status={} subject={} file={}",
            unix_ms(),
            source,
            status_name(status),
            if subject.is_empty() { "-" } else { &subject },
            path.display()
        );
        Some(path)
    }

    /// 只保留最新的 `max_files` 个 DER，按修改时间从旧到新删；其他文件不碰。
    fn prune(&self) -> std::io::Result<()> {
        let mut files = fs::read_dir(&self.dir)?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "der"))
            .map(|path| {
                let modified = fs::metadata(&path)
                    .and_then(|metadata| metadata.modified())
                    .unwrap_or(UNIX_EPOCH);
                (modified, path)
            })
            .collect::<Vec<_>>();
        if files.len() <= self.max_files {
            return Ok(());
        }

        files.sort_by_key(|(modified, _)| *modified);
        let excess = files.len() - self.max_files;
        for (_, path) in files.into_iter().take(excess) {
            fs::remove_file(path)?;
        }
        Ok(())
    }
}

/// 用 open62541 自带的解析取 Subject DN 与 SHA1 指纹（大写十六进制，40 字符）。
fn certificate_identity(der: &[u8]) -> Option<(String, String)> {
    let mut certificate = ua::ByteString::new(der);

    let mut thumbprint_bytes = [0u8; 40];
    let mut thumbprint = UA_String {
        length: thumbprint_bytes.len(),
        data: thumbprint_bytes.as_mut_ptr(),
    };
    // SAFETY: 证书是合法 ByteString；指纹缓冲区长度正好 40，函数按此长度写满。
    let status =
        unsafe { UA_CertificateUtils_getThumbprint(certificate.as_mut_ptr(), &mut thumbprint) };
    if status != UA_STATUSCODE_GOOD {
        return None;
    }

    let mut subject_name = UA_String {
        length: 0,
        data: ptr::null_mut(),
    };
    // SAFETY: 失败时函数不分配；成功时分配的内存由 UA_String_clear 释放。
    let status =
        unsafe { UA_CertificateUtils_getSubjectName(certificate.as_mut_ptr(), &mut subject_name) };
    let subject = if status == UA_STATUSCODE_GOOD
        && !subject_name.data.is_null()
        && subject_name.length > 0
    {
        // SAFETY: 成功时 data/length 指向函数分配的有效缓冲区。
        let bytes = unsafe { std::slice::from_raw_parts(subject_name.data, subject_name.length) };
        String::from_utf8_lossy(bytes).into_owned()
    } else {
        String::new()
    };
    // SAFETY: 无论成功失败，clear 都接受可能为空的 UA_String。
    unsafe { UA_String_clear(&mut subject_name) };

    Some((
        subject,
        String::from_utf8_lossy(&thumbprint_bytes).into_owned(),
    ))
}

/// 与 open62541 filestore 保持一致：`CN[指纹].der`。
fn rejected_file_name(subject: &str, thumbprint: &str) -> String {
    let common_name = subject
        .split(',')
        .find_map(|part| part.trim().strip_prefix("CN="))
        .map(sanitize_file_stem)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "certificate".to_string());
    format!("{common_name}[{thumbprint}].der")
}

/// 去掉路径分隔符等对文件名有特殊含义的字符。
pub(crate) fn sanitize_file_stem(name: &str) -> String {
    name.chars()
        .take(MAX_CN_CHARS)
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '@' | ' ') {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim()
        .trim_matches('.')
        .to_string()
}

fn status_name(status: UA_StatusCode) -> String {
    // SAFETY: open62541 对未知状态码也返回静态字符串。
    let name = unsafe { CStr::from_ptr(UA_StatusCode_name(status)) };
    name.to_string_lossy().into_owned()
}

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(0)
}

/// 包装后的证书组：保留原结构（含 context 与全部函数指针），只替换校验与清理。
struct WrappedGroup {
    inner: UA_CertificateGroup,
    store: Arc<RejectedStore>,
    source: &'static str,
}

/// 就地包装证书组的 `verifyCertificate`：校验失败时把对端证书写入 rejected 目录。
///
/// # Safety
///
/// `group` 必须指向已初始化的 `UA_CertificateGroup`，且其 `clear` 之后不再被使用。
pub(crate) unsafe fn wrap_certificate_group(
    group: *mut UA_CertificateGroup,
    store: Arc<RejectedStore>,
    source: &'static str,
) {
    if group.is_null() {
        return;
    }

    // 复制原结构：包装体持有它，外层只保留指向包装体的 context。
    let inner = unsafe { ptr::read(group) };
    let wrapped = Box::into_raw(Box::new(WrappedGroup {
        inner,
        store,
        source,
    }));

    // SAFETY: group 非空且已初始化，这里只替换字段。
    unsafe {
        (*group).context = wrapped.cast();
        (*group).getTrustList = Some(get_trust_list);
        (*group).setTrustList = Some(set_trust_list);
        (*group).addToTrustList = Some(add_to_trust_list);
        (*group).removeFromTrustList = Some(remove_from_trust_list);
        (*group).getRejectedList = Some(get_rejected_list);
        (*group).getCertificateCrls = Some(get_certificate_crls);
        (*group).verifyCertificate = Some(verify_certificate);
        (*group).clear = Some(clear_group);
    }
}

unsafe fn wrapped_mut<'a>(group: *mut UA_CertificateGroup) -> Option<&'a mut WrappedGroup> {
    if group.is_null() {
        return None;
    }
    // SAFETY: 包装后 context 一定由 wrap_certificate_group 写入。
    let context = unsafe { (*group).context };
    if context.is_null() {
        return None;
    }
    Some(unsafe { &mut *context.cast::<WrappedGroup>() })
}

unsafe extern "C" fn verify_certificate(
    group: *mut UA_CertificateGroup,
    certificate: *const UA_ByteString,
) -> UA_StatusCode {
    let Some(wrapped) = (unsafe { wrapped_mut(group) }) else {
        return UA_STATUSCODE_BADINTERNALERROR;
    };
    let Some(inner) = wrapped.inner.verifyCertificate else {
        return UA_STATUSCODE_BADINTERNALERROR;
    };

    // SAFETY: 转交给原实现校验，语义与未包装时一致。
    let status = unsafe { inner(&raw mut wrapped.inner, certificate) };
    if status != UA_STATUSCODE_GOOD
        && let Some(bytes) = (unsafe { certificate_bytes(certificate) })
    {
        let _ = wrapped.store.record(bytes, wrapped.source, status);
    }
    status
}

unsafe fn certificate_bytes<'a>(certificate: *const UA_ByteString) -> Option<&'a [u8]> {
    // SAFETY: 调用方传入的是 open62541 持有的有效指针。
    let certificate = unsafe { certificate.as_ref() }?;
    if certificate.data.is_null() || certificate.length == 0 {
        return None;
    }
    // SAFETY: data/length 描述的是握手阶段有效的证书缓冲区。
    Some(unsafe { std::slice::from_raw_parts(certificate.data, certificate.length) })
}

unsafe extern "C" fn clear_group(group: *mut UA_CertificateGroup) {
    if group.is_null() {
        return;
    }
    // SAFETY: 包装后 context 指向 Box<WrappedGroup>，由这里负责释放。
    let context = unsafe { (*group).context.cast::<WrappedGroup>() };
    if context.is_null() {
        return;
    }
    unsafe { (*group).context = ptr::null_mut() };

    let mut wrapped = unsafe { Box::from_raw(context) };
    if let Some(inner) = wrapped.inner.clear {
        // SAFETY: inner 是原证书组，clear 由它自己的实现负责释放内部资源。
        unsafe { inner(&raw mut wrapped.inner) };
    }
}

unsafe extern "C" fn get_trust_list(
    group: *mut UA_CertificateGroup,
    trust_list: *mut UA_TrustListDataType,
) -> UA_StatusCode {
    let Some(wrapped) = (unsafe { wrapped_mut(group) }) else {
        return UA_STATUSCODE_BADINTERNALERROR;
    };
    let Some(inner) = wrapped.inner.getTrustList else {
        return UA_STATUSCODE_BADINTERNALERROR;
    };
    unsafe { inner(&raw mut wrapped.inner, trust_list) }
}

unsafe extern "C" fn set_trust_list(
    group: *mut UA_CertificateGroup,
    trust_list: *const UA_TrustListDataType,
) -> UA_StatusCode {
    let Some(wrapped) = (unsafe { wrapped_mut(group) }) else {
        return UA_STATUSCODE_BADINTERNALERROR;
    };
    let Some(inner) = wrapped.inner.setTrustList else {
        return UA_STATUSCODE_BADINTERNALERROR;
    };
    unsafe { inner(&raw mut wrapped.inner, trust_list) }
}

unsafe extern "C" fn add_to_trust_list(
    group: *mut UA_CertificateGroup,
    trust_list: *const UA_TrustListDataType,
) -> UA_StatusCode {
    let Some(wrapped) = (unsafe { wrapped_mut(group) }) else {
        return UA_STATUSCODE_BADINTERNALERROR;
    };
    let Some(inner) = wrapped.inner.addToTrustList else {
        return UA_STATUSCODE_BADINTERNALERROR;
    };
    unsafe { inner(&raw mut wrapped.inner, trust_list) }
}

unsafe extern "C" fn remove_from_trust_list(
    group: *mut UA_CertificateGroup,
    trust_list: *const UA_TrustListDataType,
) -> UA_StatusCode {
    let Some(wrapped) = (unsafe { wrapped_mut(group) }) else {
        return UA_STATUSCODE_BADINTERNALERROR;
    };
    let Some(inner) = wrapped.inner.removeFromTrustList else {
        return UA_STATUSCODE_BADINTERNALERROR;
    };
    unsafe { inner(&raw mut wrapped.inner, trust_list) }
}

unsafe extern "C" fn get_rejected_list(
    group: *mut UA_CertificateGroup,
    rejected_list: *mut *mut UA_ByteString,
    rejected_list_size: *mut usize,
) -> UA_StatusCode {
    let Some(wrapped) = (unsafe { wrapped_mut(group) }) else {
        return UA_STATUSCODE_BADINTERNALERROR;
    };
    let Some(inner) = wrapped.inner.getRejectedList else {
        return UA_STATUSCODE_BADINTERNALERROR;
    };
    unsafe { inner(&raw mut wrapped.inner, rejected_list, rejected_list_size) }
}

unsafe extern "C" fn get_certificate_crls(
    group: *mut UA_CertificateGroup,
    certificate: *const UA_ByteString,
    is_trusted: UA_Boolean,
    crls: *mut *mut UA_ByteString,
    crls_size: *mut usize,
) -> UA_StatusCode {
    let Some(wrapped) = (unsafe { wrapped_mut(group) }) else {
        return UA_STATUSCODE_BADINTERNALERROR;
    };
    let Some(inner) = wrapped.inner.getCertificateCrls else {
        return UA_STATUSCODE_BADINTERNALERROR;
    };
    unsafe {
        inner(
            &raw mut wrapped.inner,
            certificate,
            is_trusted,
            crls,
            crls_size,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_name_uses_common_name_and_thumbprint() {
        let name = rejected_file_name("CN=UaExpert@lab,O=DTSP,C=CN", "AABB");
        assert_eq!(name, "UaExpert@lab[AABB].der");

        let name = rejected_file_name("O=DTSP,C=CN", "AABB");
        assert_eq!(name, "certificate[AABB].der");
    }

    #[test]
    fn file_name_strips_path_separators() {
        let name = rejected_file_name("CN=../../evil/x,C=CN", "AABB");
        assert!(!name.contains('/'), "{name}");
        assert!(!name.starts_with('.'), "{name}");
        assert!(name.ends_with("[AABB].der"), "{name}");
    }

    #[test]
    fn prune_keeps_newest_files() {
        let dir =
            std::env::temp_dir().join(format!("opcua-lab-rejected-prune-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        for index in 0..3u8 {
            let path = dir.join(format!("{index}.der"));
            fs::write(&path, [index; 8]).unwrap();
            // 拉开修改时间，避免同一时间戳导致排序不稳定。
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        let store = RejectedStore::new(dir.clone(), 2);
        store.prune().unwrap();

        let mut remaining = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        remaining.sort();
        assert_eq!(remaining, vec!["1.der", "2.der"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_certificate_is_not_written() {
        let dir =
            std::env::temp_dir().join(format!("opcua-lab-rejected-size-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let store = RejectedStore::new(dir.clone(), 10);
        let result = store.record(
            &vec![0u8; MAX_CERTIFICATE_BYTES + 1],
            "test",
            UA_STATUSCODE_GOOD,
        );
        assert!(result.is_none());
        assert!(!dir.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
