//! مدل داده‌ی دانلودمنیجر — دقیقاً مطابق قرارداد فرانت (src/lib/api.ts).
//! DownloadItem همان چیزی است که روی IPC ردوبدل و در رویداد download-progress
//! منتشر می‌شود؛ DownloadRecord رکورد داخلیِ ذخیره‌شده است (با مسیر مقصد).

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// وضعیت یک دانلود — مقادیر سیم‌کشی‌شده با فرانت یکی است.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadStatus {
    Queued,
    Downloading,
    Paused,
    Completed,
    Error,
}

/// آیتم دانلود همان‌طور که فرانت می‌بیند (قرارداد src/lib/api.ts).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadItem {
    pub id: String,
    pub url: String,
    pub file_name: String,
    /// حجم کل به بایت؛ None یعنی هنوز/اصلاً مشخص نیست
    pub size: Option<u64>,
    /// بایت دانلودشده تا الان
    pub downloaded: u64,
    /// سرعت لحظه‌ای به بایت‌برثانیه
    pub speed: u64,
    pub status: DownloadStatus,
    pub error: Option<String>,
    /// URI ورودیِ منتشرشده در Downloads عمومی اندروید (فقط موبایل).
    pub public_uri: Option<String>,
    /// زمان ساخت به ISO-8601 (UTC)
    pub created_at: String,
    /// تعداد اتصال‌های فعال فعلی (تطبیقی)
    #[serde(default)]
    pub active_connections: u32,
    /// بیشترین سرعت مشاهده‌شده برای این دانلود (بایت‌برثانیه)
    #[serde(default)]
    pub peak_speed: u64,
    /// بازده لحظه‌ای نسبت به بیشینه‌ی سرعت (۰ تا ۱۰۰ درصد)
    #[serde(default)]
    pub efficiency_pct: u8,
}

/// کاری که بعد از تمام‌شدن همه‌ی دانلودها انجام می‌شود (۰٫۶٫۳).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PostDownloadAction {
    #[default]
    None,
    Shutdown,
    Sleep,
    Restart,
}

/// تنظیمات شبکه‌ی پیشرفته (پروکسی سیستم/SOCKS5/HTTP، DoH، UA و سقف‌ها).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkSettings {
    /// استفاده از پروکسی سیستم‌عامل (پیش‌فرض: روشن)
    #[serde(default = "default_true")]
    pub use_system_proxy: bool,
    /// پروکسی دستی (مثل "socks5h://127.0.0.1:10808" یا "http://127.0.0.1:8080")
    #[serde(default)]
    pub proxy_url: Option<String>,
    /// فعال‌سازی DNS-over-HTTPS برای دور زدن DNS مسموم
    #[serde(default)]
    pub doh_enabled: bool,
    /// نشانی سرور DoH (پیش‌فرض Cloudflare)
    #[serde(default = "default_doh_url")]
    pub doh_url: String,
    /// چرخش اتصال‌ها روی چند IP مختلف یک دامنه برای دور زدن محدودیت per-IP
    #[serde(default = "default_true")]
    pub multi_ip_rotation: bool,
    /// User-Agent شبیه مرورگر برای سرورهای حساس به UA
    #[serde(default = "default_user_agent")]
    pub user_agent: String,
    /// سقف کل اتصال‌های هم‌زمان در کل برنامه (۱ تا ۶۴، پیش‌فرض ۳۲)
    #[serde(default = "default_global_connections")]
    pub max_global_connections: u32,
}

fn default_true() -> bool {
    true
}
fn default_doh_url() -> String {
    "https://cloudflare-dns.com/dns-query".to_string()
}
fn default_user_agent() -> String {
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".to_string()
}
fn default_global_connections() -> u32 {
    32
}

impl Default for NetworkSettings {
    fn default() -> Self {
        Self {
            use_system_proxy: true,
            proxy_url: None,
            doh_enabled: false,
            doh_url: default_doh_url(),
            multi_ip_rotation: true,
            user_agent: default_user_agent(),
            max_global_connections: default_global_connections(),
        }
    }
}

/// تنظیمات برنامه (قرارداد DmSettings در فرانت).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DmSettings {
    pub download_dir: String,
    /// سقف دانلودهای هم‌زمان
    #[serde(default = "default_max_parallel")]
    pub max_parallel: u32,
    /// سقف اتصال موازی برای هر دانلود (۱ تا ۱۶)
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,
    /// سقف سرعت کلی به کیلوبایت‌برثانیه؛ ۰ = نامحدود
    pub speed_limit_kbps: u32,
    #[serde(default)]
    pub post_download_action: PostDownloadAction,
    #[serde(default)]
    pub android_folder_uri: Option<String>,
    #[serde(default)]
    pub android_folder_name: Option<String>,
    #[serde(default = "default_dropbox_enabled")]
    pub dropbox_enabled: bool,
    #[serde(default)]
    pub network: NetworkSettings,
}

fn default_max_connections() -> u32 {
    8
}

fn default_max_parallel() -> u32 {
    3
}

fn default_dropbox_enabled() -> bool {
    false
}

impl DmSettings {
    pub fn new(default_dir: String) -> Self {
        Self {
            download_dir: default_dir,
            max_parallel: 3,
            max_connections: default_max_connections(),
            speed_limit_kbps: 0,
            post_download_action: PostDownloadAction::None,
            android_folder_uri: None,
            android_folder_name: None,
            dropbox_enabled: false,
            network: NetworkSettings::default(),
        }
    }

    /// سقف سرعت به بایت‌برثانیه برای موتور؛ None یعنی نامحدود.
    pub fn speed_limit_bps(&self) -> Option<u64> {
        if self.speed_limit_kbps == 0 {
            None
        } else {
            Some(self.speed_limit_kbps as u64 * 1024)
        }
    }
}

/// رکورد داخلی دانلود — همان فیلدهای آیتم + مسیر مقصد روی دیسک.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadRecord {
    pub id: String,
    pub url: String,
    pub file_name: String,
    pub dest_path: String,
    #[serde(default)]
    pub public_uri: Option<String>,
    #[serde(default)]
    pub saf_folder_uri: Option<String>,
    #[serde(default)]
    pub saf_uri: Option<String>,
    pub size: Option<u64>,
    pub downloaded: u64,
    pub speed: u64,
    pub status: DownloadStatus,
    pub error: Option<String>,
    pub created_at: String,
    /// هدرهای سفارشی هر دانلود (Referer / Cookie / Authorization)
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub active_connections: u32,
    #[serde(default)]
    pub peak_speed: u64,
    #[serde(default)]
    pub efficiency_pct: u8,
}

impl DownloadRecord {
    pub fn to_item(&self) -> DownloadItem {
        DownloadItem {
            id: self.id.clone(),
            url: self.url.clone(),
            file_name: self.file_name.clone(),
            size: self.size,
            downloaded: self.downloaded,
            speed: self.speed,
            status: self.status,
            error: self.error.clone(),
            public_uri: self.public_uri.clone(),
            created_at: self.created_at.clone(),
            active_connections: self.active_connections,
            peak_speed: self.peak_speed,
            efficiency_pct: self.efficiency_pct,
        }
    }
}

/// زمان فعلی به‌صورت ISO-8601 در UTC.
pub fn now_iso() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    iso_from_unix(secs)
}

/// تبدیل ثانیه‌ی یونیکس به رشته‌ی ISO-8601 (UTC).
pub fn iso_from_unix(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (h, mi, s) = (tod / 3600, (tod % 3600) / 60, tod % 60);

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_epoch() {
        assert_eq!(iso_from_unix(0), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn iso_known_date() {
        assert_eq!(iso_from_unix(1_792_719_644), "2026-10-23T01:40:44Z");
    }

    #[test]
    fn settings_without_max_parallel_defaults_to_3() {
        let s: DmSettings = serde_json::from_str(
            r#"{"download_dir":"/tmp/dl","max_connections":8,"speed_limit_kbps":0}"#,
        )
        .unwrap();
        assert_eq!(s.max_parallel, 3);
        assert_eq!(s.max_connections, 8);
        assert_eq!(s.speed_limit_kbps, 0);
        assert_eq!(s.post_download_action, PostDownloadAction::None);
        assert!(s.network.use_system_proxy);
        assert_eq!(s.network.max_global_connections, 32);
    }

    #[test]
    fn post_download_action_roundtrips() {
        let s: DmSettings = serde_json::from_str(
            r#"{"download_dir":"/tmp/dl","max_parallel":3,"max_connections":8,"speed_limit_kbps":0,"post_download_action":"sleep"}"#,
        )
        .unwrap();
        assert_eq!(s.post_download_action, PostDownloadAction::Sleep);
        let back = serde_json::to_string(&s).unwrap();
        assert!(back.contains("\"post_download_action\":\"sleep\""));
    }
}
