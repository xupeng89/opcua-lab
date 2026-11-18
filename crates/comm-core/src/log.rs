//! 容错日志：stdout/stderr 写失败（EPIPE）时静默丢弃，不 panic。
//!
//! `println!` / `eprintln!` 在写失败时会 panic。TUI 被强杀后，子进程的 stdout
//! 管道读端已经关闭，数据源线程与诊断线程再写日志就会炸掉——表现为「端口已经
//! 释放了，进程还要拖好几秒才退」。这里把写失败降级为丢弃。

/// 写 stdout；失败（管道断开、`/dev/full` 等）直接丢弃。
#[macro_export]
macro_rules! log_out {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stdout(), $($arg)*);
    }};
}

/// 写 stderr；失败直接丢弃。
#[macro_export]
macro_rules! log_err {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stderr(), $($arg)*);
    }};
}

#[cfg(test)]
mod tests {
    #[test]
    fn macros_accept_format_arguments() {
        // 只验证展开形态正确（真实输出不进断言，避免干扰测试）。
        let value = 42;
        crate::log_out!("value={value}");
        crate::log_err!("value={value:?}");
    }
}
