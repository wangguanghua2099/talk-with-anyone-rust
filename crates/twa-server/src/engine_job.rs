//! 服务以任何方式退出，它起的引擎都得跟着没。
//!
//! 监管层正常关停时是自己杀孩子的，但"正常关停"不是进程唯一的结束方式：
//! 任务管理器、`taskkill /F`、崩溃、证书坏了那条 `panic!`（实测存在这条路）都不跑
//! 析构。留下的 `breeze-server` 会一直占着 2.5GB 显存并占住 8137，而这张卡只有 8GB。
//!
//! Windows 只有一个诚实的答案：带 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 的 job object。
//! 每个塞进来的进程都跟着**最后一个 job 句柄**的关闭而死，而那由系统在我们进程结束时做。
//!
//! 形态抄自另一套同型实现（axum 编排 + 引擎子进程）的 `process.rs`。
//! 差别只有一处：这里的孩子是 `tokio::process::Child`，它不暴露原始句柄，
//! 所以按 pid `OpenProcess` 拿句柄——`AssignProcessToJobObject` 要的是
//! `PROCESS_SET_QUOTA | PROCESS_TERMINATE` 这两个权限。

/// 把这个刚起的孩子绑进本进程的 job，让它活不过我们。
///
/// 失败不致命：孩子仍然由监管层正常关停，所以这里不回错误、尽力而为。
#[cfg(windows)]
pub fn adopt(pid: u32) {
    use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE};

    let job = job();
    if job == 0 {
        return;
    }
    unsafe {
        let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
        if process.is_null() {
            return;
        }
        AssignProcessToJobObject(job as _, process as _);
        // 关掉进程句柄不影响归属：job 自己握着它。
        windows_sys::Win32::Foundation::CloseHandle(process);
    }
}

#[cfg(not(windows))]
pub fn adopt(_pid: u32) {}

/// 整个进程共用一个 job，第一次需要时建。
#[cfg(windows)]
fn job() -> isize {
    use std::sync::OnceLock;
    use windows_sys::Win32::System::JobObjects::{
        CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    static JOB: OnceLock<isize> = OnceLock::new();
    *JOB.get_or_init(|| unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return 0;
        }
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &limits as *const _ as *const std::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        // 句柄**故意不关**：它必须在整个进程生命周期里活着，进程结束时由系统关它，
        // 那一刻 job 里的引擎一起消失。
        job as isize
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只验"绑一个真实孩子不会炸、孩子仍然可等"。kill-on-close 那半是系统的行为，
    /// 在这个进程里没法测——真关一次 job 会把测试运行器一起带走。
    /// 真机验收做的是另一件事：起服务 → `taskkill /F` → 看 8137 和显存有没有跟着没（见 README）。
    #[test]
    #[cfg(windows)]
    fn adopting_a_real_child_is_accepted() {
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "exit"])
            .spawn()
            .expect("spawn a trivial child");
        adopt(child.id());
        let status = child.wait().expect("wait for the adopted child");
        assert!(status.success(), "cmd /c exit 应当回成功，实际 {status}");
    }

    #[test]
    #[cfg(windows)]
    fn adopt_tolerates_a_pid_that_is_not_there() {
        // 崩溃重启的间隙里 pid 可能已经没了，这条路径必须不回 panic、不返回错误。
        adopt(u32::MAX);
    }
}
