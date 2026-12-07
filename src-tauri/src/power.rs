//! مدیریت توان سیستم:
//! ۱) اکشن پس از پایان همه‌ی دانلودها (خاموش / خواب / ری‌استارت)
//! ۲) جلوگیری از خواب رفتن لپ‌تاپ در حین دانلود فعال با SetThreadExecutionState
//!    (و آزادسازی خودکار بلافاصله پس از اتمام یا مکث همه‌ی دانلودها).

use crate::model::PostDownloadAction;
use std::sync::atomic::{AtomicBool, Ordering};

static AWAKE_ACTIVE: AtomicBool = AtomicBool::new(false);

/// هم‌گام‌سازی وضعیت بیدارنگه‌داشتن سیستم با وجود دانلود فعال.
/// `active == true` → جلوگیری از sleep؛ `false` → آزادسازی کامل.
pub fn set_keep_awake(active: bool) {
    let prev = AWAKE_ACTIVE.swap(active, Ordering::SeqCst);
    if prev == active {
        return;
    }
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::System::Power::{
            SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED,
        };
        let flags = if active {
            ES_CONTINUOUS | ES_SYSTEM_REQUIRED
        } else {
            ES_CONTINUOUS
        };
        unsafe {
            let _ = SetThreadExecutionState(flags);
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = active;
    }
}

#[cfg(target_os = "windows")]
fn run(prog: &str, args: &[&str]) -> Result<(), String> {
    let out = std::process::Command::new(prog)
        .args(args)
        .output()
        .map_err(|e| format!("اجرای «{prog}» ناموفق بود: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "«{prog}» با خطا برگشت: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// اجرای اکشن پس از دانلود. None یعنی «هیچ‌کاری نکن» (همیشه Ok).
pub fn execute(action: PostDownloadAction) -> Result<(), String> {
    set_keep_awake(false);
    match action {
        PostDownloadAction::None => Ok(()),
        #[cfg(target_os = "windows")]
        PostDownloadAction::Shutdown => run("shutdown.exe", &["/s", "/t", "0"]),
        #[cfg(target_os = "windows")]
        PostDownloadAction::Restart => run("shutdown.exe", &["/r", "/t", "0"]),
        #[cfg(target_os = "windows")]
        PostDownloadAction::Sleep => {
            run("rundll32.exe", &["powrprof.dll,SetSuspendState", "0,1,0"])
        }
        #[cfg(not(target_os = "windows"))]
        _ => Err("حالت پس از دانلود فقط روی ویندوز پشتیبانی می‌شود.".into()),
    }
}
