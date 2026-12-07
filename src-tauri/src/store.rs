//! ذخیره‌ی اتمیک و فشرده‌ی وضعیت دانلودها و تنظیمات روی دیسک (state.json).

use crate::model::{DmSettings, DownloadRecord};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const STORE_VERSION: u32 = 1;
pub const STORE_FILE_NAME: &str = "state.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoreData {
    pub version: u32,
    pub next_seq: u64,
    pub settings: DmSettings,
    pub records: Vec<DownloadRecord>,
}

impl StoreData {
    pub fn new(default_download_dir: String) -> Self {
        Self {
            version: STORE_VERSION,
            next_seq: 1,
            settings: DmSettings::new(default_download_dir),
            records: Vec::new(),
        }
    }
}

pub fn load(path: &Path) -> Option<StoreData> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// ذخیره‌ی اتمیک و فشرده (to_string به‌جای pretty) با retry کوتاه برای قفل آنتی‌ویروس ویندوز.
pub fn save(path: &Path, data: &StoreData) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("ساخت پوشه‌ی داده ناموفق بود: {e}"))?;
    }
    let text = serde_json::to_string(data).map_err(|e| e.to_string())?;
    let tmp: PathBuf = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("نوشتن وضعیت ناموفق بود: {e}"))?;
    for attempt in 0..4 {
        match std::fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(_) if attempt < 3 => std::thread::sleep(Duration::from_millis(25 * (attempt + 1))),
            Err(e) => return Err(format!("جایگزینی فایل وضعیت ناموفق بود: {e}")),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::DownloadStatus;
    use std::collections::HashMap;

    fn sample() -> StoreData {
        let mut d = StoreData::new("/tmp/dl".into());
        d.next_seq = 7;
        d.records.push(DownloadRecord {
            id: "dl-1".into(),
            url: "https://example.com/f.zip".into(),
            file_name: "f.zip".into(),
            dest_path: "/tmp/dl/f.zip".into(),
            size: Some(100),
            downloaded: 40,
            speed: 0,
            status: DownloadStatus::Paused,
            error: None,
            public_uri: None,
            saf_folder_uri: None,
            saf_uri: None,
            created_at: "2026-10-23T01:40:44Z".into(),
            headers: HashMap::new(),
            active_connections: 0,
            peak_speed: 0,
            efficiency_pct: 0,
        });
        d
    }

    #[test]
    fn roundtrip() {
        let dir = std::env::temp_dir().join(format!("dm-store-test-{}", std::process::id()));
        let path = dir.join(STORE_FILE_NAME);
        let data = sample();
        save(&path, &data).unwrap();
        let back = load(&path).expect("باید خوانده شود");
        assert_eq!(back.next_seq, 7);
        assert_eq!(back.records.len(), 1);
        assert_eq!(back.records[0].downloaded, 40);
        assert_eq!(back.records[0].status, DownloadStatus::Paused);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_missing_is_none() {
        assert!(load(Path::new("/nonexistent-dir-xyz/state.json")).is_none());
    }
}
