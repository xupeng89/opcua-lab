//! 信号自检：不依赖 tokio，直接用 sigaction 装 SIGTERM/SIGHUP，验证信号能否送达。
//!
//! 用途：排查「kill -TERM 后进程不退」到底是信号没到、还是 handler 被别的库覆盖。
//! 用法：`cargo run -p comm-opcua --example signal_check`，然后 `kill -TERM <pid>`。
//! 仅支持 Unix；Windows 没有 SIGTERM/SIGHUP 语义，使用 Ctrl-C。

#[cfg(unix)]
mod unix {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    static LAST_SIGNAL: AtomicU32 = AtomicU32::new(0);

    extern "C" fn on_signal(signal: libc::c_int) {
        LAST_SIGNAL.store(signal as u32, Ordering::Relaxed);
    }

    fn install(signal: libc::c_int) {
        // Safety: 只设置内核信号处置，回调只写原子量（async-signal-safe）。
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as *const () as libc::sighandler_t;
            libc::sigemptyset(&mut action.sa_mask);
            action.sa_flags = 0;
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }

    pub fn run() {
        install(libc::SIGTERM);
        install(libc::SIGHUP);

        // 诊断：信号若是被 mask 屏蔽，装了 handler 也收不到。
        // Safety: 只读取当前线程的信号掩码，不改动它。
        unsafe {
            let mut mask: libc::sigset_t = std::mem::zeroed();
            libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), &mut mask);
            println!(
                "mask: SIGTERM blocked={} SIGHUP blocked={} SIGINT blocked={}",
                libc::sigismember(&mask, libc::SIGTERM),
                libc::sigismember(&mask, libc::SIGHUP),
                libc::sigismember(&mask, libc::SIGINT),
            );
        }
        println!(
            "pid={} 已注册 SIGTERM/SIGHUP，等待 10 秒…",
            std::process::id()
        );

        for tick in 0..100 {
            let signal = LAST_SIGNAL.load(Ordering::Relaxed);
            if signal != 0 {
                println!(
                    "tick {tick}: 收到信号 {signal}（SIGTERM={}）",
                    libc::SIGTERM
                );
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        println!("tick 100: 10 秒内未收到任何信号");
    }
}

#[cfg(unix)]
fn main() {
    unix::run();
}

#[cfg(not(unix))]
fn main() {
    eprintln!("signal_check 仅支持 Unix 平台（SIGTERM/SIGHUP）；Windows 请使用 Ctrl-C。");
}
