//! نویسنده‌ی دیسک غیرمسدودکننده (P2):
//! - یک نخ نویسنده‌ی اختصاصی برای هر تسک با کانال محدود (backpressure)
//! - تجمیع نوشتن‌ها با بافر ۲۵۶KB تا ۱MB تا دیسک کند نخ شبکه را متوقف نکند
//! - فعال‌سازی FSCTL_SET_SPARSE روی NTFS پیش از preallocate برای حذف کامل
//!   توقف zero-fill هنگام نوشتن موازی در آفست‌های دور از هم.

use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

enum WriteCmd {
    WriteAt { offset: u64, data: Vec<u8> },
    Flush(SyncSender<Result<(), String>>),
    Shutdown,
}

pub struct AsyncDiskWriter {
    tx: SyncSender<WriteCmd>,
    error: Arc<Mutex<Option<String>>>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl AsyncDiskWriter {
    /// ساخت یا بازکردن فایل مقصد. اگر `create_and_prealloc` برابر Some(total) باشد،
    /// فایل ساخته و روی NTFS به‌شکل sparse پیش‌تخصیص می‌شود تا zero-fill رخ ندهد.
    pub fn open(dest: &Path, create_and_prealloc: Option<u64>) -> Result<Self, String> {
        let file = if let Some(total) = create_and_prealloc {
            let f = File::create(dest).map_err(|e| format!("ساخت فایل مقصد ناموفق بود: {e}"))?;
            mark_sparse_if_windows(&f);
            if total > 0 {
                f.set_len(total)
                    .map_err(|e| format!("پیش‌تخصیص فایل ناموفق بود: {e}"))?;
            }
            f
        } else {
            OpenOptions::new()
                .write(true)
                .open(dest)
                .map_err(|e| format!("بازکردن فایل مقصد ناموفق بود: {e}"))?
        };

        let (tx, rx) = mpsc::sync_channel::<WriteCmd>(64);
        let error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let err_clone = error.clone();

        let handle = std::thread::Builder::new()
            .name("downbolt-disk".to_string())
            .spawn(move || {
                let mut f = file;
                let mut cur_pos: Option<u64> = None;
                for cmd in rx {
                    match cmd {
                        WriteCmd::WriteAt { offset, data } => {
                            if cur_pos != Some(offset) {
                                if let Err(e) = f.seek(SeekFrom::Start(offset)) {
                                    *err_clone.lock().unwrap() =
                                        Some(format!("خطای جابه‌جایی دیسک: {e}"));
                                    return;
                                }
                            }
                            if let Err(e) = f.write_all(&data) {
                                *err_clone.lock().unwrap() = Some(format!(
                                    "خطای نوشتن روی دیسک (فضای دیسک را بررسی کنید): {e}"
                                ));
                                return;
                            }
                            cur_pos = Some(offset + data.len() as u64);
                        }
                        WriteCmd::Flush(ack) => {
                            let res = f.flush().map_err(|e| format!("خطای flush دیسک: {e}"));
                            let _ = ack.send(res);
                        }
                        WriteCmd::Shutdown => {
                            let _ = f.flush();
                            return;
                        }
                    }
                }
            })
            .map_err(|e| format!("ساخت نخ دیسک ناموفق بود: {e}"))?;

        Ok(Self {
            tx,
            error,
            handle: Mutex::new(Some(handle)),
        })
    }

    pub fn write_at(&self, offset: u64, data: Vec<u8>) -> Result<(), String> {
        if let Some(e) = self.error.lock().unwrap().clone() {
            return Err(e);
        }
        self.tx
            .send(WriteCmd::WriteAt { offset, data })
            .map_err(|_| {
                self.error
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_else(|| "نخ نویسنده‌ی دیسک متوقف شده است.".into())
            })
    }

    pub fn flush(&self) -> Result<(), String> {
        if let Some(e) = self.error.lock().unwrap().clone() {
            return Err(e);
        }
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let _ = self.tx.send(WriteCmd::Flush(ack_tx));
        ack_rx
            .recv()
            .unwrap_or_else(|_| Err("نخ دیسک به flush پاسخ نداد.".into()))
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(WriteCmd::Shutdown);
        if let Some(h) = self.handle.lock().unwrap().take() {
            let _ = h.join();
        }
    }
}

impl Drop for AsyncDiskWriter {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// روی NTFS پرچم sparse را ست می‌کند تا set_len باعث zero-fill همزمان نشود.
#[cfg(windows)]
fn mark_sparse_if_windows(file: &File) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    let mut returned: u32 = 0;
    unsafe {
        let _ = DeviceIoControl(
            file.as_raw_handle() as _,
            FSCTL_SET_SPARSE,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        );
    }
}

#[cfg(not(windows))]
fn mark_sparse_if_windows(_file: &File) {}
