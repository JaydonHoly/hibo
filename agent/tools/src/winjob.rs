//! Windows Job Object。app 进程无论怎样退出，内核都会终止加入该 job 的子进程。

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

pub struct JobObject {
    handle: HANDLE,
}

// 句柄只在创建它的进程内使用，内核句柄本身可跨线程传递。
unsafe impl Send for JobObject {}
unsafe impl Sync for JobObject {}

impl JobObject {
    pub fn new() -> std::io::Result<Self> {
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                let error = std::io::Error::last_os_error();
                CloseHandle(handle);
                return Err(error);
            }
            Ok(Self { handle })
        }
    }

    /// 把已经启动的子进程加入 job。加入失败不影响 job 本身，调用方降级为显式杀树。
    pub fn assign(&self, child: &tokio::process::Child) -> std::io::Result<()> {
        let Some(process) = child.raw_handle() else {
            return Err(std::io::Error::other("child has no process handle"));
        };
        let ok = unsafe { AssignProcessToJobObject(self.handle, process as HANDLE) };
        if ok == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

impl Drop for JobObject {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::{shell_argv, spawn};
    use std::time::Duration;

    #[tokio::test]
    async fn closing_the_job_kills_the_child_tree() {
        let job = JobObject::new().unwrap();
        let (program, args) = shell_argv("ping -n 30 127.0.0.1");
        let mut child = spawn(&program, &args, &std::env::temp_dir()).unwrap();
        job.assign(&child).expect("assign child to job");
        drop(job);

        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            child.try_wait().unwrap().is_some(),
            "the child must die when the job handle closes"
        );
    }
}
