//! 当前 TUI 进程的 CPU / 常驻内存采样。
//!
//! 只用于本机可观测性：CPU 是进程累计用户态 + 内核态时间的增量占比，
//! 多线程时可能超过 100%；RSS 是采样时刻的常驻集大小。

use std::time::Instant;

/// 一次进程采样。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProcessSample {
    pub cpu_percent: f32,
    pub rss_bytes: u64,
}

/// 有状态的采样器：第一次采样只建立 CPU 时间基线，之后按墙钟增量计算百分比。
#[derive(Debug, Default, Clone)]
pub struct ProcessSampler {
    last: Option<(Instant, f64)>,
}

impl ProcessSampler {
    #[must_use]
    pub fn sample(&mut self) -> Option<ProcessSample> {
        let cpu_seconds = cpu_time_seconds()?;
        let now = Instant::now();
        let cpu_percent = self
            .last
            .map(|(last_at, last_cpu)| {
                let elapsed = now.duration_since(last_at).as_secs_f64();
                if elapsed <= f64::EPSILON {
                    0.0
                } else {
                    ((cpu_seconds - last_cpu).max(0.0) / elapsed * 100.0) as f32
                }
            })
            .unwrap_or(0.0);
        self.last = Some((now, cpu_seconds));

        Some(ProcessSample {
            cpu_percent,
            rss_bytes: resident_bytes().unwrap_or(0),
        })
    }
}

#[cfg(unix)]
fn cpu_time_seconds() -> Option<f64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage 只写入传入的 rusage，指针来自有效的 MaybeUninit。
    let result = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    if result != 0 {
        return None;
    }
    // SAFETY: 返回 0 表示 rusage 已完整初始化。
    let usage = unsafe { usage.assume_init() };
    Some(
        usage.ru_utime.tv_sec as f64
            + usage.ru_utime.tv_usec as f64 / 1_000_000.0
            + usage.ru_stime.tv_sec as f64
            + usage.ru_stime.tv_usec as f64 / 1_000_000.0,
    )
}

#[cfg(not(unix))]
fn cpu_time_seconds() -> Option<f64> {
    None
}

#[cfg(target_os = "macos")]
fn resident_bytes() -> Option<u64> {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    let pid = std::process::id() as libc::c_int;
    // SAFETY: buffer 指向足够大的 proc_taskinfo，返回值为写入字节数。
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    // SAFETY: 完整写入后 proc_taskinfo 已初始化。
    Some(unsafe { info.assume_init() }.pti_resident_size)
}

#[cfg(target_os = "linux")]
fn resident_bytes() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    // SAFETY: sysconf 无副作用；失败返回 -1。
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page_size <= 0 {
        return None;
    }
    Some(pages * page_size as u64)
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn resident_bytes() -> Option<u64> {
    None
}

#[cfg(not(unix))]
fn resident_bytes() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn sampler_reports_memory_and_finite_cpu() {
        let mut sampler = ProcessSampler::default();
        let first = sampler.sample().expect("unix 上应能读取进程指标");
        assert!(first.rss_bytes > 0);
        std::thread::sleep(std::time::Duration::from_millis(20));
        let second = sampler.sample().expect("第二次采样应成功");
        assert!(second.cpu_percent.is_finite());
        assert!(second.cpu_percent >= 0.0);
    }
}
