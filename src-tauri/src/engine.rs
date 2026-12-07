//! موتور دانلود پرسرعت DownBolt v2 (مطابق docs/engine-spec.md و بهینه برای اینترنت ایران):
//! - ران‌تایم async روی tokio + reqwest (HTTP/2 + rustls + SOCKS5/HTTP proxy + DoH/Multi-IP)
//! - پیشرفت بایت‌به‌بایت اتمیک + EMA نرم و پنجره‌ی لغزان ۱۰ ثانیه
//! - بخش‌بندی پویا (۲۵۶KiB تا ۳۲MiB با هدف ۳ ثانیه) + Work-Stealing از وسط بزرگ‌ترین بازه
//! - Watchdog اتصال کند (<۱۰٪ میانگین بقیه و <۱۶KiB/s در ۸ ثانیه) بدون هدررفت بایت
//! - تعداد اتصال تطبیقی (شروع با ۴، افزایش +۱/+۲ تا وقتی رشد سرعت ≥۱۰٪ است، کاهش در ۴۲۹)
//! - Resume مقاوم مستقل از تعداد اتصال (بازه‌های پیوسته‌ی کامل‌شده در سایدکار + اعتبارسنجی نرم CDN)
//! - مدیریت خطای کامل: Backoff با full jitter، احترام به Retry-After، یک retry تأخیری برای ۴۰۳،
//!   Circuit Breaker به تفکیک هاست، و fallback خودکار به تک‌جریان هنگام پاسخ ۲۰۰ به Range.

use crate::disk_writer::AsyncDiskWriter;
use crate::model::NetworkSettings;
use crate::net::{
    build_custom_headers, build_http_client, host_key, parse_content_disposition_filename,
    parse_retry_after, HostCircuitBreaker, ProbeCache, ProbeInfo,
};
use futures_util::StreamExt;
use reqwest::header::{
    HeaderMap, ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, ETAG, LAST_MODIFIED, RANGE,
};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;

const WRITE_FLUSH_THRESHOLD: usize = 256 * 1024;
const MIN_CHUNK: u64 = 256 * 1024;
const START_CHUNK: u64 = 2 * 1024 * 1024;
const MAX_CHUNK: u64 = 32 * 1024 * 1024;
const STALL_TIMEOUT: Duration = Duration::from_secs(15);
const SLOW_WATCHDOG_WINDOW: Duration = Duration::from_secs(8);
const SLOW_ABS_THRESHOLD_BPS: f64 = 16.0 * 1024.0;
const MAX_SPAN_RETRIES: u32 = 10;

/// کاری که هسته برای شروع/ادامه‌ی یک دانلود به موتور می‌دهد.
#[derive(Debug, Clone)]
pub struct EngineTask {
    pub id: String,
    pub generation: u64,
    pub url: String,
    pub dest_path: PathBuf,
    pub connections: u32,
    #[allow(dead_code)]
    pub resume_from: u64,
    pub speed_limit_bps: Option<u64>,
    pub headers: HashMap<String, String>,
    pub network: NetworkSettings,
}

/// رویدادهای موتور به هسته.
#[derive(Debug, Clone)]
pub enum EngineEvent {
    Progress {
        id: String,
        generation: u64,
        downloaded: u64,
        total: Option<u64>,
        speed_bps: u64,
        active_connections: u32,
        peak_speed: u64,
        efficiency_pct: u8,
    },
    Completed {
        id: String,
        generation: u64,
        total: u64,
    },
    Failed {
        id: String,
        generation: u64,
        error: String,
    },
}

pub trait DownloadEngine: Send + Sync {
    fn start(&self, task: EngineTask, events: Sender<EngineEvent>) -> Result<(), String>;
    fn pause(&self, id: &str) -> Result<(), String>;
    fn cancel(&self, id: &str) -> Result<(), String>;
    fn set_speed_limit(&self, _limit_bps: Option<u64>) {}
    /// پروب یک‌باره برای دیالوگ تأیید؛ نتیجه کش می‌شود تا شروع دانلود دوباره پروب نزند.
    fn probe_preview(
        &self,
        _url: &str,
        _settings: &NetworkSettings,
        _headers: &HashMap<String, String>,
    ) -> Option<ProbeInfo> {
        None
    }
}

pub fn sidecar_path(dest: &Path) -> PathBuf {
    let mut p = dest.as_os_str().to_owned();
    p.push(".dm.json");
    PathBuf::from(p)
}

pub fn sidecar_files(dest: &Path) -> Vec<PathBuf> {
    let sc = sidecar_path(dest);
    let mut tmp = sc.as_os_str().to_owned();
    tmp.push(".tmp");
    vec![sc, PathBuf::from(tmp)]
}

/// سطل توکن async با یک Mutex واحد (بدون بلوکه‌کردن نخ‌های OS).
struct AsyncTokenBucket {
    state: Mutex<BucketState>,
}

struct BucketState {
    rate_bps: Option<u64>,
    tokens: f64,
    last: Instant,
}

impl AsyncTokenBucket {
    fn new() -> Self {
        Self {
            state: Mutex::new(BucketState {
                rate_bps: None,
                tokens: 0.0,
                last: Instant::now(),
            }),
        }
    }

    fn set_rate(&self, rate: Option<u64>) {
        let mut st = self.state.lock().unwrap();
        st.rate_bps = rate;
        st.tokens = 0.0;
        st.last = Instant::now();
    }

    async fn take(&self, n: u64, stop: &AtomicBool) {
        loop {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let wait_opt = {
                let mut st = self.state.lock().unwrap();
                let Some(rate) = st.rate_bps else { return };
                let rate = rate.max(1024) as f64;
                let elapsed = st.last.elapsed().as_secs_f64();
                st.tokens = (st.tokens + elapsed * rate).min(rate * 1.5);
                st.last = Instant::now();
                if st.tokens >= n as f64 {
                    st.tokens -= n as f64;
                    None
                } else {
                    let deficit = n as f64 - st.tokens;
                    Some(Duration::from_secs_f64((deficit / rate).clamp(0.005, 0.15)))
                }
            };
            match wait_opt {
                None => return,
                Some(d) => tokio::time::sleep(d).await,
            }
        }
    }
}

/// فرمت سایدکار نسخه‌ی ۲: بازه‌های کامل‌شده (ادغام‌شده و فشرده، مستقل از تعداد اتصال).
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone)]
struct SidecarV2 {
    version: u32,
    url: String,
    total: u64,
    etag: Option<String>,
    last_modified: Option<String>,
    completed: Vec<(u64, u64)>,
}

/// اعتبارسنجی نرم برای CDNهای چندنودی:
/// اندازه باید دقیقاً یکی باشد؛ ETag ضعیف (`W/...`) یا نبود ETag باعث ابطال نمی‌شود.
fn is_resume_compatible(sc: &SidecarV2, pr: &ProbeInfo, total: u64) -> bool {
    if sc.total != total {
        return false;
    }
    if let (Some(old_e), Some(new_e)) = (&sc.etag, &pr.etag) {
        let old_strong = !old_e.trim_start().starts_with("W/");
        let new_strong = !new_e.trim_start().starts_with("W/");
        if old_strong && new_strong && old_e != new_e {
            if let (Some(old_lm), Some(new_lm)) = (&sc.last_modified, &pr.last_modified) {
                if old_lm != new_lm {
                    return false;
                }
            }
        }
    }
    true
}

fn merge_spans(mut spans: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    spans.retain(|&(a, b)| a < b);
    if spans.is_empty() {
        return spans;
    }
    spans.sort_unstable_by_key(|&(a, _)| a);
    let mut out = Vec::with_capacity(spans.len());
    let mut cur = spans[0];
    for &(a, b) in &spans[1..] {
        if a <= cur.1 {
            cur.1 = cur.1.max(b);
        } else {
            out.push(cur);
            cur = (a, b);
        }
    }
    out.push(cur);
    out
}

fn remaining_spans(total: u64, completed: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let merged = merge_spans(completed.to_vec());
    let mut rem = Vec::new();
    let mut cursor = 0u64;
    for (a, b) in merged {
        if cursor < a {
            rem.push((cursor, a));
        }
        cursor = cursor.max(b);
    }
    if cursor < total {
        rem.push((cursor, total));
    }
    rem
}

fn adaptive_chunk_size(speed_bps: f64, total: u64) -> u64 {
    let raw = if speed_bps <= 1.0 {
        START_CHUNK
    } else {
        (speed_bps * 3.0) as u64
    };
    let clamped = raw.clamp(MIN_CHUNK, MAX_CHUNK);
    let pow2 = clamped.next_power_of_two().clamp(MIN_CHUNK, MAX_CHUNK);
    if total < 4 * 1024 * 1024 {
        (total / 4).max(MIN_CHUNK).min(pow2)
    } else {
        pow2
    }
}

struct ActiveSpan {
    id: u64,
    start: u64,
    cursor: AtomicU64,
    end: AtomicU64,
    kill_slow: AtomicBool,
    last_bytes: AtomicU64,
    started_at: Instant,
    last_sample_at: Mutex<Instant>,
    speed_bps: AtomicU64,
}

struct SpanScheduler {
    total: u64,
    inner: Mutex<SchedulerInner>,
}

struct SchedulerInner {
    pending: VecDeque<(u64, u64)>,
    completed: Vec<(u64, u64)>,
    active: HashMap<u64, Arc<ActiveSpan>>,
    next_span_id: u64,
}

impl SpanScheduler {
    fn new(total: u64, completed: Vec<(u64, u64)>) -> Self {
        let completed = merge_spans(completed);
        let pending: VecDeque<(u64, u64)> =
            remaining_spans(total, &completed).into_iter().collect();
        Self {
            total,
            inner: Mutex::new(SchedulerInner {
                pending,
                completed,
                active: HashMap::new(),
                next_span_id: 1,
            }),
        }
    }

    fn acquire(&self, chunk_size: u64) -> Option<Arc<ActiveSpan>> {
        let mut st = self.inner.lock().unwrap();
        while let Some((a, b)) = st.pending.pop_front() {
            if a >= b {
                continue;
            }
            let take_end = (a + chunk_size).min(b);
            if take_end < b {
                st.pending.push_front((take_end, b));
            }
            return Some(Self::register_active(&mut st, a, take_end));
        }

        // Work-Stealing: نصف‌کردن بزرگ‌ترین بازه‌ی فعال که حداقل ۵۱۲KiB مانده دارد
        let mut best_id: Option<u64> = None;
        let mut best_rem: u64 = 0;
        let mut best_split: (u64, u64) = (0, 0);

        for (id, sp) in &st.active {
            if sp.kill_slow.load(Ordering::Relaxed) {
                continue;
            }
            let cur = sp.cursor.load(Ordering::Acquire);
            let end = sp.end.load(Ordering::Acquire);
            if end > cur {
                let rem = end - cur;
                if rem >= MIN_CHUNK * 2 && rem > best_rem {
                    let mid = cur + rem / 2;
                    best_rem = rem;
                    best_id = Some(*id);
                    best_split = (mid, end);
                }
            }
        }

        if let Some(victim_id) = best_id {
            if let Some(victim) = st.active.get(&victim_id) {
                let (mid, old_end) = best_split;
                if victim
                    .end
                    .compare_exchange(old_end, mid, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    return Some(Self::register_active(&mut st, mid, old_end));
                }
            }
        }
        None
    }

    fn register_active(st: &mut SchedulerInner, start: u64, end: u64) -> Arc<ActiveSpan> {
        let id = st.next_span_id;
        st.next_span_id += 1;
        let span = Arc::new(ActiveSpan {
            id,
            start,
            cursor: AtomicU64::new(start),
            end: AtomicU64::new(end),
            kill_slow: AtomicBool::new(false),
            last_bytes: AtomicU64::new(0),
            started_at: Instant::now(),
            last_sample_at: Mutex::new(Instant::now()),
            speed_bps: AtomicU64::new(0),
        });
        st.active.insert(id, span.clone());
        span
    }

    fn release(&self, span_id: u64) {
        let mut st = self.inner.lock().unwrap();
        if let Some(sp) = st.active.remove(&span_id) {
            let cur = sp.cursor.load(Ordering::Acquire);
            let end = sp.end.load(Ordering::Acquire);
            if cur > sp.start {
                st.completed.push((sp.start, cur.min(end)));
                st.completed = merge_spans(std::mem::take(&mut st.completed));
            }
            if cur < end {
                st.pending.push_front((cur, end));
            }
        }
    }

    fn snapshot_completed(&self) -> Vec<(u64, u64)> {
        let st = self.inner.lock().unwrap();
        let mut all = st.completed.clone();
        for sp in st.active.values() {
            let cur = sp.cursor.load(Ordering::Acquire);
            let end = sp.end.load(Ordering::Acquire);
            if cur > sp.start {
                all.push((sp.start, cur.min(end)));
            }
        }
        merge_spans(all)
    }

    fn is_all_done(&self) -> bool {
        let st = self.inner.lock().unwrap();
        st.pending.is_empty() && st.active.is_empty() && {
            let done_bytes: u64 = st.completed.iter().map(|(a, b)| b - a).sum();
            done_bytes >= self.total
        }
    }

    fn check_slow_connections(&self) {
        let st = self.inner.lock().unwrap();
        if st.active.len() < 2 {
            return;
        }
        let mut speeds: Vec<(u64, f64, bool)> = Vec::with_capacity(st.active.len());
        for (&id, sp) in &st.active {
            let mature = sp.started_at.elapsed() >= SLOW_WATCHDOG_WINDOW;
            let spd = sp.speed_bps.load(Ordering::Relaxed) as f64;
            speeds.push((id, spd, mature));
        }
        let sum: f64 = speeds.iter().map(|(_, s, _)| *s).sum();
        let n = speeds.len() as f64;
        for (id, spd, mature) in speeds {
            if !mature {
                continue;
            }
            let others_avg = (sum - spd) / (n - 1.0).max(1.0);
            if spd < SLOW_ABS_THRESHOLD_BPS
                && others_avg > SLOW_ABS_THRESHOLD_BPS * 2.0
                && spd < others_avg * 0.10
            {
                if let Some(sp) = st.active.get(&id) {
                    sp.kill_slow.store(true, Ordering::SeqCst);
                }
            }
        }
    }
}

struct SpeedMeter {
    samples: VecDeque<(Instant, u64)>,
    ema: f64,
    peak: u64,
}

impl SpeedMeter {
    fn new(initial_bytes: u64) -> Self {
        let mut samples = VecDeque::new();
        samples.push_back((Instant::now(), initial_bytes));
        Self {
            samples,
            ema: 0.0,
            peak: 0,
        }
    }

    fn update(&mut self, cur_bytes: u64) -> (u64, u64, u8) {
        let now = Instant::now();
        let prev = self.samples.back().copied().unwrap_or((now, cur_bytes));
        let dt = now.duration_since(prev.0).as_secs_f64().max(0.05);
        let inst = cur_bytes.saturating_sub(prev.1) as f64 / dt;
        self.ema = if self.ema == 0.0 {
            inst
        } else {
            self.ema * 0.8 + inst * 0.2
        };

        self.samples.push_back((now, cur_bytes));
        while let Some(&(t, _)) = self.samples.front() {
            if now.duration_since(t) > Duration::from_secs(10) && self.samples.len() > 2 {
                self.samples.pop_front();
            } else {
                break;
            }
        }
        let window_spd = if let Some(&(t0, b0)) = self.samples.front() {
            let wdt = now.duration_since(t0).as_secs_f64().max(0.25);
            cur_bytes.saturating_sub(b0) as f64 / wdt
        } else {
            self.ema
        };
        let smooth = (self.ema * 0.7 + window_spd * 0.3).max(0.0) as u64;
        if smooth > self.peak {
            self.peak = smooth;
        }
        let eff = if self.peak > 0 {
            ((smooth as f64 / self.peak as f64) * 100.0)
                .round()
                .clamp(0.0, 100.0) as u8
        } else {
            0
        };
        (smooth, self.peak, eff)
    }
}

struct RunControl {
    stop: AtomicBool,
    fatal: Mutex<Option<String>>,
    dead: AtomicBool,
    abort_handle: Mutex<Option<tokio::task::AbortHandle>>,
}

impl RunControl {
    fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.abort_handle.lock().unwrap().as_ref() {
            h.abort();
        }
    }
}

/// موتور واقعی دانلود v2.
pub struct RealEngine {
    rt: tokio::runtime::Runtime,
    runs: Arc<Mutex<HashMap<String, Arc<RunControl>>>>,
    bucket: Arc<AsyncTokenBucket>,
    probe_cache: Arc<ProbeCache>,
    breaker: Arc<HostCircuitBreaker>,
    global_sem: Arc<Semaphore>,
    host_sems: Arc<Mutex<HashMap<String, Arc<Semaphore>>>>,
}

impl RealEngine {
    pub fn new() -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .thread_name("downbolt-tokio")
            .build()
            .expect("ساخت ران‌تایم tokio ناموفق بود");
        Self {
            rt,
            runs: Arc::new(Mutex::new(HashMap::new())),
            bucket: Arc::new(AsyncTokenBucket::new()),
            probe_cache: Arc::new(ProbeCache::new()),
            breaker: Arc::new(HostCircuitBreaker::new()),
            global_sem: Arc::new(Semaphore::new(32)),
            host_sems: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl Default for RealEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl DownloadEngine for RealEngine {
    fn start(&self, task: EngineTask, events: Sender<EngineEvent>) -> Result<(), String> {
        let predecessor = self.runs.lock().unwrap().remove(&task.id);
        if let Some(old) = &predecessor {
            old.stop();
        }
        self.bucket.set_rate(task.speed_limit_bps);

        let ctl = Arc::new(RunControl {
            stop: AtomicBool::new(false),
            fatal: Mutex::new(None),
            dead: AtomicBool::new(false),
            abort_handle: Mutex::new(None),
        });
        let id = task.id.clone();
        self.runs.lock().unwrap().insert(id.clone(), ctl.clone());

        let runs = self.runs.clone();
        let bucket = self.bucket.clone();
        let probe_cache = self.probe_cache.clone();
        let breaker = self.breaker.clone();
        let global_sem = self.global_sem.clone();
        let host_sems = self.host_sems.clone();
        let ctl2 = ctl.clone();

        let join = self.rt.spawn(async move {
            if let Some(prev) = predecessor {
                while !prev.dead.load(Ordering::SeqCst) {
                    if ctl2.stop.load(Ordering::SeqCst) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
            if !ctl2.stop.load(Ordering::SeqCst) {
                let res = run_task_async(
                    &task,
                    &events,
                    &ctl2,
                    &bucket,
                    &probe_cache,
                    &breaker,
                    &global_sem,
                    &host_sems,
                )
                .await;
                match res {
                    Ok(total) => {
                        let _ = events.send(EngineEvent::Completed {
                            id: task.id.clone(),
                            generation: task.generation,
                            total,
                        });
                    }
                    Err(e) => {
                        if !ctl2.stop.load(Ordering::SeqCst) {
                            let _ = events.send(EngineEvent::Failed {
                                id: task.id.clone(),
                                generation: task.generation,
                                error: e,
                            });
                        }
                    }
                }
            }
            ctl2.dead.store(true, Ordering::SeqCst);
            let mut map = runs.lock().unwrap();
            if map.get(&id).map(|c| Arc::ptr_eq(c, &ctl2)).unwrap_or(false) {
                map.remove(&id);
            }
        });
        *ctl.abort_handle.lock().unwrap() = Some(join.abort_handle());
        Ok(())
    }

    fn pause(&self, id: &str) -> Result<(), String> {
        if let Some(ctl) = self.runs.lock().unwrap().get(id).cloned() {
            ctl.stop.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    fn cancel(&self, id: &str) -> Result<(), String> {
        if let Some(ctl) = self.runs.lock().unwrap().remove(id) {
            ctl.stop();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !ctl.dead.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(15));
            }
        }
        Ok(())
    }

    fn set_speed_limit(&self, limit_bps: Option<u64>) {
        self.bucket.set_rate(limit_bps);
    }

    fn probe_preview(
        &self,
        url: &str,
        settings: &NetworkSettings,
        headers: &HashMap<String, String>,
    ) -> Option<ProbeInfo> {
        if let Some(cached) = self.probe_cache.get(url) {
            return Some(cached);
        }
        let client = build_http_client(settings, 2).ok()?;
        let hmap = build_custom_headers(headers);
        let url_owned = url.to_string();
        let cache = self.probe_cache.clone();
        self.rt.block_on(async move {
            let info = probe_async(&client, &url_owned, &hmap).await.ok()?;
            cache.insert(url_owned, info.clone());
            Some(info)
        })
    }
}

fn parse_content_range(cr: &str) -> Option<(u64, u64, Option<u64>)> {
    let cr = cr.trim().strip_prefix("bytes ")?;
    let (range, total) = cr.split_once('/')?;
    let (a, b) = range.split_once('-')?;
    Some((
        a.trim().parse().ok()?,
        b.trim().parse().ok()?,
        total.trim().parse().ok(),
    ))
}

async fn probe_async(
    client: &reqwest::Client,
    url: &str,
    headers: &HeaderMap,
) -> Result<ProbeInfo, String> {
    let resp = client
        .get(url)
        .headers(headers.clone())
        .header(RANGE, "bytes=0-0")
        .send()
        .await
        .map_err(|e| format!("خطای شبکه در پروب اولیه: {e}"))?;

    let final_url = resp.url().to_string();
    let status = resp.status().as_u16();
    let etag = resp
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let last_modified = resp
        .headers()
        .get(LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let suggested_name = parse_content_disposition_filename(resp.headers());

    match status {
        206 => {
            let total = resp
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range)
                .and_then(|(_, _, t)| t);
            Ok(ProbeInfo {
                final_url,
                total,
                ranges: total.is_some(),
                etag,
                last_modified,
                suggested_name,
                probed_at: Instant::now(),
            })
        }
        200 => {
            let total = resp
                .headers()
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok());
            let _accepts = resp
                .headers()
                .get(ACCEPT_RANGES)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.eq_ignore_ascii_case("bytes"))
                .unwrap_or(false);
            Ok(ProbeInfo {
                final_url,
                total,
                ranges: false,
                etag,
                last_modified,
                suggested_name,
                probed_at: Instant::now(),
            })
        }
        s => Err(format!("پاسخ غیرمنتظره‌ی سرور در پروب: HTTP {s}")),
    }
}

fn jitter_delay(attempt: u32) -> Duration {
    let cap_ms = (1000u64 << attempt.min(5)).min(30_000);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(17);
    let ms = (nanos % cap_ms.max(1)).max(150);
    Duration::from_millis(ms)
}

async fn sleep_interruptible(dur: Duration, stop: &AtomicBool) {
    let start = Instant::now();
    while start.elapsed() < dur {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50).min(dur.saturating_sub(start.elapsed())))
            .await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_task_async(
    task: &EngineTask,
    events: &Sender<EngineEvent>,
    ctl: &Arc<RunControl>,
    bucket: &Arc<AsyncTokenBucket>,
    probe_cache: &Arc<ProbeCache>,
    breaker: &Arc<HostCircuitBreaker>,
    global_sem: &Arc<Semaphore>,
    host_sems: &Arc<Mutex<HashMap<String, Arc<Semaphore>>>>,
) -> Result<u64, String> {
    if let Some(dir) = task.dest_path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("ساخت پوشه‌ی مقصد ناموفق بود: {e}"))?;
    }
    let max_conns = task.connections.clamp(1, 16) as usize;
    let client = build_http_client(&task.network, max_conns)?;
    let custom_headers = build_custom_headers(&task.headers);

    let pr = if let Some(cached) = probe_cache.get(&task.url) {
        cached
    } else {
        let p = probe_async(&client, &task.url, &custom_headers).await?;
        probe_cache.insert(task.url.clone(), p.clone());
        p
    };

    if ctl.stop.load(Ordering::SeqCst) {
        return Err("stopped".into());
    }

    match (pr.total, pr.ranges) {
        (Some(total), true) if total > 0 => {
            match ranged_download_async(
                task,
                events,
                ctl,
                bucket,
                &client,
                &custom_headers,
                &pr,
                total,
                breaker,
                global_sem,
                host_sems,
            )
            .await
            {
                Ok(n) => Ok(n),
                Err(RangedOutcome::FallbackToStream) => {
                    let _ = std::fs::remove_file(sidecar_path(&task.dest_path));
                    stream_download_async(
                        task,
                        events,
                        ctl,
                        bucket,
                        &client,
                        &custom_headers,
                        &pr.final_url,
                        pr.total,
                    )
                    .await
                }
                Err(RangedOutcome::Error(e)) => Err(e),
            }
        }
        _ => {
            stream_download_async(
                task,
                events,
                ctl,
                bucket,
                &client,
                &custom_headers,
                &pr.final_url,
                pr.total,
            )
            .await
        }
    }
}

enum RangedOutcome {
    FallbackToStream,
    Error(String),
}

fn save_sidecar_atomic(sc_path: &Path, sc: &SidecarV2) {
    if let Ok(text) = serde_json::to_string(sc) {
        let mut tmp = sc_path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        if std::fs::write(&tmp, text).is_ok() {
            for attempt in 0..4 {
                if std::fs::rename(&tmp, sc_path).is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20 * (attempt + 1)));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn ranged_download_async(
    task: &EngineTask,
    events: &Sender<EngineEvent>,
    ctl: &Arc<RunControl>,
    bucket: &Arc<AsyncTokenBucket>,
    client: &reqwest::Client,
    custom_headers: &HeaderMap,
    pr: &ProbeInfo,
    total: u64,
    breaker: &Arc<HostCircuitBreaker>,
    global_sem: &Arc<Semaphore>,
    host_sems: &Arc<Mutex<HashMap<String, Arc<Semaphore>>>>,
) -> Result<u64, RangedOutcome> {
    let sc_path = sidecar_path(&task.dest_path);
    let mut completed: Vec<(u64, u64)> = Vec::new();
    let mut resumed = false;

    if let Ok(text) = std::fs::read_to_string(&sc_path) {
        if let Ok(sc) = serde_json::from_str::<SidecarV2>(&text) {
            let file_ok = std::fs::metadata(&task.dest_path)
                .map(|m| m.len() == total)
                .unwrap_or(false);
            if file_ok && is_resume_compatible(&sc, pr, total) {
                completed = merge_spans(sc.completed);
                resumed = true;
            }
        }
    }

    let initial_bytes: u64 = completed.iter().map(|(a, b)| b - a).sum();
    let disk = Arc::new(
        AsyncDiskWriter::open(&task.dest_path, if resumed { None } else { Some(total) })
            .map_err(RangedOutcome::Error)?,
    );

    let scheduler = Arc::new(SpanScheduler::new(total, completed));
    let downloaded = Arc::new(AtomicU64::new(initial_bytes));
    let active_workers = Arc::new(AtomicUsize::new(0));
    let fallback_stream = Arc::new(AtomicBool::new(false));
    let rate_limited_flag = Arc::new(AtomicBool::new(false));
    let current_chunk_size = Arc::new(AtomicU64::new(START_CHUNK));

    let max_conns = task.connections.clamp(1, 16) as usize;
    let initial_conns = max_conns.min(4);
    let target_conns = Arc::new(AtomicUsize::new(initial_conns));
    let host = host_key(&pr.final_url);
    let host_sem = {
        let mut map = host_sems.lock().unwrap();
        map.entry(host.clone())
            .or_insert_with(|| Arc::new(Semaphore::new(max_conns)))
            .clone()
    };

    let spawn_worker = |worker_idx: usize, handles: &mut Vec<tokio::task::JoinHandle<()>>| {
        let client = client.clone();
        let url = pr.final_url.clone();
        let headers = custom_headers.clone();
        let ctl = ctl.clone();
        let bucket = bucket.clone();
        let disk = disk.clone();
        let scheduler = scheduler.clone();
        let downloaded = downloaded.clone();
        let active_workers = active_workers.clone();
        let fallback_stream = fallback_stream.clone();
        let rate_limited_flag = rate_limited_flag.clone();
        let current_chunk_size = current_chunk_size.clone();
        let target_conns = target_conns.clone();
        let breaker = breaker.clone();
        let global_sem = global_sem.clone();
        let host_sem = host_sem.clone();
        let host = host.clone();

        handles.push(tokio::spawn(async move {
            loop {
                if ctl.stop.load(Ordering::SeqCst)
                    || ctl.fatal.lock().unwrap().is_some()
                    || fallback_stream.load(Ordering::SeqCst)
                {
                    return;
                }
                if worker_idx >= target_conns.load(Ordering::Relaxed) {
                    return;
                }
                if let Some(wait) = breaker.wait_duration(&host) {
                    sleep_interruptible(wait, &ctl.stop).await;
                    continue;
                }

                let chunk_sz = current_chunk_size.load(Ordering::Relaxed);
                let Some(span) = scheduler.acquire(chunk_sz) else {
                    return;
                };

                let _g_permit = match global_sem.acquire().await {
                    Ok(p) => p,
                    Err(_) => {
                        scheduler.release(span.id);
                        return;
                    }
                };
                let _h_permit = match host_sem.acquire().await {
                    Ok(p) => p,
                    Err(_) => {
                        scheduler.release(span.id);
                        return;
                    }
                };

                active_workers.fetch_add(1, Ordering::Relaxed);
                let outcome = download_span_with_retries(
                    &client,
                    &url,
                    &headers,
                    &span,
                    &disk,
                    &ctl,
                    &bucket,
                    &downloaded,
                    &breaker,
                    &host,
                    &rate_limited_flag,
                )
                .await;
                active_workers.fetch_sub(1, Ordering::Relaxed);
                scheduler.release(span.id);

                match outcome {
                    SpanResult::Done | SpanResult::KilledSlow => continue,
                    SpanResult::Stopped => return,
                    SpanResult::ServerIgnoredRange => {
                        fallback_stream.store(true, Ordering::SeqCst);
                        return;
                    }
                    SpanResult::Fatal(e) => {
                        let mut f = ctl.fatal.lock().unwrap();
                        if f.is_none() {
                            *f = Some(e);
                        }
                        return;
                    }
                }
            }
        }));
    };

    let mut handles = Vec::new();
    for idx in 0..initial_conns {
        spawn_worker(idx, &mut handles);
    }

    let mut meter = SpeedMeter::new(initial_bytes);
    let mut last_sc_save = Instant::now();
    let mut last_sc_bytes = initial_bytes;
    let mut last_adapt = Instant::now();
    let mut prev_adapt_speed: f64 = 0.0;
    let mut spawned_count = initial_conns;

    loop {
        if ctl.stop.load(Ordering::SeqCst)
            || ctl.fatal.lock().unwrap().is_some()
            || fallback_stream.load(Ordering::SeqCst)
            || scheduler.is_all_done()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;

        let cur = downloaded.load(Ordering::Relaxed);
        let (speed_bps, peak_speed, eff_pct) = meter.update(cur);
        let conns_now = active_workers.load(Ordering::Relaxed) as u32;

        current_chunk_size.store(
            adaptive_chunk_size(speed_bps as f64, total),
            Ordering::Relaxed,
        );
        scheduler.check_slow_connections();

        if last_adapt.elapsed() >= Duration::from_secs(5) {
            last_adapt = Instant::now();
            let cur_target = target_conns.load(Ordering::Relaxed);
            if rate_limited_flag.swap(false, Ordering::SeqCst) {
                let lowered = (cur_target.saturating_sub(2)).max(2);
                target_conns.store(lowered, Ordering::Relaxed);
            } else if cur_target < max_conns {
                let improved =
                    prev_adapt_speed <= 1.0 || (speed_bps as f64) >= prev_adapt_speed * 1.10;
                if improved {
                    let step = if speed_bps > 5 * 1024 * 1024 { 2 } else { 1 };
                    let next_target = (cur_target + step).min(max_conns);
                    target_conns.store(next_target, Ordering::Relaxed);
                    while spawned_count < next_target {
                        spawn_worker(spawned_count, &mut handles);
                        spawned_count += 1;
                    }
                }
            }
            prev_adapt_speed = speed_bps as f64;
        }

        if last_sc_save.elapsed() >= Duration::from_secs(1)
            || cur.saturating_sub(last_sc_bytes) >= 4 * 1024 * 1024
        {
            let sc = SidecarV2 {
                version: 2,
                url: task.url.clone(),
                total,
                etag: pr.etag.clone(),
                last_modified: pr.last_modified.clone(),
                completed: scheduler.snapshot_completed(),
            };
            save_sidecar_atomic(&sc_path, &sc);
            last_sc_save = Instant::now();
            last_sc_bytes = cur;
        }

        let _ = events.send(EngineEvent::Progress {
            id: task.id.clone(),
            generation: task.generation,
            downloaded: cur,
            total: Some(total),
            speed_bps,
            active_connections: conns_now,
            peak_speed,
            efficiency_pct: eff_pct,
        });
    }

    for h in handles {
        let _ = h.await;
    }

    let _ = disk.flush();
    disk.shutdown();

    if fallback_stream.load(Ordering::SeqCst) {
        return Err(RangedOutcome::FallbackToStream);
    }

    let persist_now = || {
        let sc = SidecarV2 {
            version: 2,
            url: task.url.clone(),
            total,
            etag: pr.etag.clone(),
            last_modified: pr.last_modified.clone(),
            completed: scheduler.snapshot_completed(),
        };
        save_sidecar_atomic(&sc_path, &sc);
    };

    if let Some(e) = ctl.fatal.lock().unwrap().take() {
        persist_now();
        return Err(RangedOutcome::Error(e));
    }
    if ctl.stop.load(Ordering::SeqCst) {
        persist_now();
        return Err(RangedOutcome::Error("stopped".into()));
    }

    let final_len = std::fs::metadata(&task.dest_path)
        .map(|m| m.len())
        .unwrap_or(0);
    if final_len != total {
        return Err(RangedOutcome::Error(
            "اندازه‌ی فایل نهایی با اندازه‌ی سرور یکی نیست.".into(),
        ));
    }
    let _ = std::fs::remove_file(&sc_path);
    Ok(total)
}

enum SpanResult {
    Done,
    KilledSlow,
    Stopped,
    ServerIgnoredRange,
    Fatal(String),
}

#[allow(clippy::too_many_arguments)]
async fn download_span_with_retries(
    client: &reqwest::Client,
    url: &str,
    custom_headers: &HeaderMap,
    span: &Arc<ActiveSpan>,
    disk: &Arc<AsyncDiskWriter>,
    ctl: &Arc<RunControl>,
    bucket: &Arc<AsyncTokenBucket>,
    downloaded: &Arc<AtomicU64>,
    breaker: &Arc<HostCircuitBreaker>,
    host: &str,
    rate_limited_flag: &Arc<AtomicBool>,
) -> SpanResult {
    let mut attempt: u32 = 0;
    let mut retried_403 = false;

    loop {
        if ctl.stop.load(Ordering::SeqCst) {
            return SpanResult::Stopped;
        }
        if span.kill_slow.load(Ordering::SeqCst) {
            return SpanResult::KilledSlow;
        }
        let cur = span.cursor.load(Ordering::Acquire);
        let end = span.end.load(Ordering::Acquire);
        if cur >= end {
            return SpanResult::Done;
        }
        let req_end = end - 1;

        let resp_res = client
            .get(url)
            .headers(custom_headers.clone())
            .header(RANGE, format!("bytes={cur}-{req_end}"))
            .send()
            .await;

        let resp = match resp_res {
            Ok(r) => r,
            Err(e) => {
                breaker.record_failure(host);
                attempt += 1;
                if attempt > MAX_SPAN_RETRIES {
                    return SpanResult::Fatal(format!(
                        "خطای شبکه پس از {MAX_SPAN_RETRIES} تلاش: {e}"
                    ));
                }
                sleep_interruptible(jitter_delay(attempt), &ctl.stop).await;
                continue;
            }
        };

        let status = resp.status().as_u16();
        match status {
            206 => {
                let cr_ok = resp
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_content_range)
                    .map(|(cs, _, _)| cs == cur)
                    .unwrap_or(false);
                if !cr_ok {
                    return SpanResult::ServerIgnoredRange;
                }
                breaker.record_success(host);
            }
            200 => return SpanResult::ServerIgnoredRange,
            429 => {
                rate_limited_flag.store(true, Ordering::SeqCst);
                breaker.record_failure(host);
                let wait =
                    parse_retry_after(resp.headers()).unwrap_or_else(|| jitter_delay(attempt + 2));
                attempt += 1;
                if attempt > MAX_SPAN_RETRIES {
                    return SpanResult::Fatal("محدودیت نرخ سرور (HTTP 429) برطرف نشد.".into());
                }
                sleep_interruptible(wait, &ctl.stop).await;
                continue;
            }
            403 if !retried_403 => {
                retried_403 = true;
                sleep_interruptible(Duration::from_secs(60), &ctl.stop).await;
                continue;
            }
            400 | 401 | 403 | 404 | 410 => {
                return SpanResult::Fatal(format!("پاسخ دائمی سرور: HTTP {status}"));
            }
            416 => return SpanResult::ServerIgnoredRange,
            _ => {
                breaker.record_failure(host);
                attempt += 1;
                if attempt > MAX_SPAN_RETRIES {
                    return SpanResult::Fatal(format!("پاسخ خطای سرور: HTTP {status}"));
                }
                let wait =
                    parse_retry_after(resp.headers()).unwrap_or_else(|| jitter_delay(attempt));
                sleep_interruptible(wait, &ctl.stop).await;
                continue;
            }
        }

        let mut stream = resp.bytes_stream();
        let mut buf: Vec<u8> = Vec::with_capacity(WRITE_FLUSH_THRESHOLD);
        let mut buf_offset = cur;
        let mut local_cursor = cur;

        loop {
            if ctl.stop.load(Ordering::SeqCst) {
                if !buf.is_empty() {
                    let _ = disk.write_at(buf_offset, std::mem::take(&mut buf));
                    span.cursor.store(local_cursor, Ordering::Release);
                }
                return SpanResult::Stopped;
            }
            if span.kill_slow.load(Ordering::SeqCst) {
                if !buf.is_empty() {
                    let _ = disk.write_at(buf_offset, std::mem::take(&mut buf));
                    span.cursor.store(local_cursor, Ordering::Release);
                }
                return SpanResult::KilledSlow;
            }

            let cur_end = span.end.load(Ordering::Acquire);
            if local_cursor >= cur_end {
                break;
            }

            let next_chunk = tokio::time::timeout(STALL_TIMEOUT, stream.next()).await;
            match next_chunk {
                Ok(Some(Ok(bytes))) => {
                    let remaining = (cur_end - local_cursor) as usize;
                    let take = bytes.len().min(remaining);
                    if take == 0 {
                        break;
                    }
                    bucket.take(take as u64, &ctl.stop).await;
                    if buf.is_empty() {
                        buf_offset = local_cursor;
                    }
                    buf.extend_from_slice(&bytes[..take]);
                    local_cursor += take as u64;
                    downloaded.fetch_add(take as u64, Ordering::Relaxed);
                    span.cursor.store(local_cursor, Ordering::Release);

                    let acc =
                        span.last_bytes.fetch_add(take as u64, Ordering::Relaxed) + take as u64;
                    if let Ok(mut ts) = span.last_sample_at.try_lock() {
                        let dt = ts.elapsed().as_secs_f64();
                        if dt >= 1.0 {
                            span.speed_bps
                                .store((acc as f64 / dt) as u64, Ordering::Relaxed);
                            span.last_bytes.store(0, Ordering::Relaxed);
                            *ts = Instant::now();
                        }
                    }

                    if buf.len() >= WRITE_FLUSH_THRESHOLD {
                        let to_write =
                            std::mem::replace(&mut buf, Vec::with_capacity(WRITE_FLUSH_THRESHOLD));
                        if let Err(e) = disk.write_at(buf_offset, to_write) {
                            return SpanResult::Fatal(e);
                        }
                        buf_offset = local_cursor;
                    }
                    if local_cursor >= cur_end {
                        break;
                    }
                }
                Ok(Some(Err(_))) => {
                    if !buf.is_empty() {
                        if let Err(e) = disk.write_at(buf_offset, std::mem::take(&mut buf)) {
                            return SpanResult::Fatal(e);
                        }
                    }
                    breaker.record_failure(host);
                    attempt += 1;
                    if attempt > MAX_SPAN_RETRIES {
                        return SpanResult::Fatal("قطع مکرر اتصال وسط دریافت داده.".into());
                    }
                    sleep_interruptible(jitter_delay(attempt), &ctl.stop).await;
                    break;
                }
                Ok(None) => {
                    break;
                }
                Err(_) => {
                    if !buf.is_empty() {
                        if let Err(e) = disk.write_at(buf_offset, std::mem::take(&mut buf)) {
                            return SpanResult::Fatal(e);
                        }
                    }
                    return SpanResult::KilledSlow;
                }
            }
        }

        if !buf.is_empty() {
            if let Err(e) = disk.write_at(buf_offset, buf) {
                return SpanResult::Fatal(e);
            }
        }
        if local_cursor >= span.end.load(Ordering::Acquire) {
            return SpanResult::Done;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_download_async(
    task: &EngineTask,
    events: &Sender<EngineEvent>,
    ctl: &Arc<RunControl>,
    bucket: &Arc<AsyncTokenBucket>,
    client: &reqwest::Client,
    custom_headers: &HeaderMap,
    final_url: &str,
    total: Option<u64>,
) -> Result<u64, String> {
    let mut attempt: u32 = 0;
    loop {
        if ctl.stop.load(Ordering::SeqCst) {
            return Err("stopped".into());
        }
        let disk = AsyncDiskWriter::open(&task.dest_path, Some(0))?;
        let resp = match client
            .get(final_url)
            .headers(custom_headers.clone())
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                attempt += 1;
                if attempt > 6 {
                    return Err(format!("خطای شبکه در حالت تک‌جریان: {e}"));
                }
                sleep_interruptible(jitter_delay(attempt), &ctl.stop).await;
                continue;
            }
        };
        let status = resp.status().as_u16();
        if status != 200 && status != 206 {
            return Err(format!("پاسخ غیرمنتظره‌ی سرور: HTTP {status}"));
        }
        let mut stream = resp.bytes_stream();
        let mut pos: u64 = 0;
        let mut buf = Vec::with_capacity(WRITE_FLUSH_THRESHOLD);
        let mut buf_offset = 0u64;
        let mut meter = SpeedMeter::new(0);
        let mut last_emit = Instant::now() - Duration::from_millis(300);
        let mut failed_mid = false;

        loop {
            if ctl.stop.load(Ordering::SeqCst) {
                disk.shutdown();
                return Err("stopped".into());
            }
            match tokio::time::timeout(STALL_TIMEOUT, stream.next()).await {
                Ok(Some(Ok(bytes))) => {
                    bucket.take(bytes.len() as u64, &ctl.stop).await;
                    if buf.is_empty() {
                        buf_offset = pos;
                    }
                    buf.extend_from_slice(&bytes);
                    pos += bytes.len() as u64;
                    if buf.len() >= WRITE_FLUSH_THRESHOLD {
                        let out =
                            std::mem::replace(&mut buf, Vec::with_capacity(WRITE_FLUSH_THRESHOLD));
                        disk.write_at(buf_offset, out)?;
                        buf_offset = pos;
                    }
                    if last_emit.elapsed() >= Duration::from_millis(250) {
                        let (spd, peak, eff) = meter.update(pos);
                        last_emit = Instant::now();
                        let _ = events.send(EngineEvent::Progress {
                            id: task.id.clone(),
                            generation: task.generation,
                            downloaded: pos,
                            total,
                            speed_bps: spd,
                            active_connections: 1,
                            peak_speed: peak,
                            efficiency_pct: eff,
                        });
                    }
                }
                Ok(Some(Err(_))) | Err(_) => {
                    failed_mid = true;
                    break;
                }
                Ok(None) => break,
            }
        }
        if !buf.is_empty() {
            disk.write_at(buf_offset, buf)?;
        }
        let _ = disk.flush();
        disk.shutdown();

        if !failed_mid {
            if let Some(t) = total {
                if pos == t {
                    return Ok(pos);
                }
            } else {
                return Ok(pos);
            }
        }
        attempt += 1;
        if attempt > 5 {
            return Err("دانلود تک‌جریان پیش از تکمیل قطع شد.".into());
        }
        sleep_interruptible(jitter_delay(attempt), &ctl.stop).await;
    }
}

#[cfg(test)]
mod engine_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::channel;

    #[derive(Clone)]
    struct SimConfig {
        data: Arc<Vec<u8>>,
        no_range: bool,
        ignore_range_with_200: bool,
        latency_ms: u64,
        per_conn_bps: Option<u64>,
        drop_after_bytes: Option<usize>,
        return_429_times: Arc<AtomicUsize>,
        rotate_etag: bool,
        req_counter: Arc<AtomicUsize>,
        bytes_sent: Arc<AtomicU64>,
    }

    fn start_sim_server(cfg: SimConfig) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                let cfg = cfg.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(s.try_clone().unwrap());
                    let mut range: Option<(u64, u64)> = None;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        let t = line.trim();
                        if t.is_empty() {
                            break;
                        }
                        if let Some(v) = t.to_ascii_lowercase().strip_prefix("range: bytes=") {
                            if let Some((a, b)) = v.split_once('-') {
                                let a: u64 = a.parse().unwrap_or(0);
                                let b: u64 = if b.is_empty() {
                                    cfg.data.len() as u64 - 1
                                } else {
                                    b.parse().unwrap_or(0)
                                };
                                range = Some((a, b));
                            }
                        }
                    }
                    let req_no = cfg.req_counter.fetch_add(1, Ordering::SeqCst);
                    if cfg.latency_ms > 0 {
                        std::thread::sleep(Duration::from_millis(cfg.latency_ms));
                    }
                    if req_no > 0 {
                        let rem_429 = cfg.return_429_times.load(Ordering::SeqCst);
                        if rem_429 > 0 && cfg.return_429_times.fetch_sub(1, Ordering::SeqCst) > 0 {
                            let resp = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = s.write_all(resp.as_bytes());
                            return;
                        }
                    }

                    let total = cfg.data.len() as u64;
                    let etag = if cfg.rotate_etag {
                        format!("W/\"node-{}\"", req_no % 3)
                    } else {
                        "\"v1\"".to_string()
                    };
                    let (status, slice, extra) =
                        if cfg.no_range || (cfg.ignore_range_with_200 && req_no > 0) {
                            ("200 OK", &cfg.data[..], String::new())
                        } else if let Some((a, b)) = range {
                            let b = b.min(total - 1);
                            (
                                "206 Partial Content",
                                &cfg.data[a as usize..=b as usize],
                                format!("Content-Range: bytes {a}-{b}/{total}\r\n"),
                            )
                        } else {
                            ("200 OK", &cfg.data[..], String::new())
                        };

                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nETag: {etag}\r\nAccept-Ranges: bytes\r\n{extra}Connection: close\r\n\r\n",
                        slice.len()
                    );
                    let _ = s.write_all(head.as_bytes());

                    let mut sent = 0usize;
                    let step = 32 * 1024;
                    while sent < slice.len() {
                        if let Some(drop_at) = cfg.drop_after_bytes {
                            if req_no == 1 && sent >= drop_at {
                                return;
                            }
                        }
                        let end = (sent + step).min(slice.len());
                        if s.write_all(&slice[sent..end]).is_err() {
                            return;
                        }
                        let n = end - sent;
                        sent += n;
                        cfg.bytes_sent.fetch_add(n as u64, Ordering::Relaxed);
                        if let Some(bps) = cfg.per_conn_bps {
                            let ms = (n as u64 * 1000) / bps.max(1024);
                            if ms > 0 {
                                std::thread::sleep(Duration::from_millis(ms));
                            }
                        }
                    }
                    let _ = s.flush();
                });
            }
        });
        port
    }

    fn payload(n: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(n);
        let mut x: u32 = 0x1234_5678;
        for _ in 0..n {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            v.push((x >> 24) as u8);
        }
        v
    }

    fn run_engine(url: &str, dest: &Path, conns: u32) -> Result<u64, String> {
        let engine = RealEngine::new();
        let (tx, rx) = channel::<EngineEvent>();
        engine.start(
            EngineTask {
                id: "t1".into(),
                generation: 1,
                url: url.into(),
                dest_path: dest.to_path_buf(),
                connections: conns,
                resume_from: 0,
                speed_limit_bps: None,
                headers: HashMap::new(),
                network: NetworkSettings::default(),
            },
            tx,
        )?;
        loop {
            match rx.recv_timeout(Duration::from_secs(60)) {
                Ok(EngineEvent::Completed { total, .. }) => return Ok(total),
                Ok(EngineEvent::Failed { error, .. }) => return Err(error),
                Ok(_) => continue,
                Err(e) => return Err(format!("timeout: {e}")),
            }
        }
    }

    fn tmp_dest(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("downbolt-eng-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("file.bin")
    }

    #[test]
    fn ranged_download_matches_payload() {
        let data = Arc::new(payload(1_500_000));
        let port = start_sim_server(SimConfig {
            data: data.clone(),
            no_range: false,
            ignore_range_with_200: false,
            latency_ms: 0,
            per_conn_bps: None,
            drop_after_bytes: None,
            return_429_times: Arc::new(AtomicUsize::new(0)),
            rotate_etag: false,
            req_counter: Arc::new(AtomicUsize::new(0)),
            bytes_sent: Arc::new(AtomicU64::new(0)),
        });
        let dest = tmp_dest("ranged");
        let total = run_engine(&format!("http://127.0.0.1:{port}/f.bin"), &dest, 4)
            .expect("دانلود چندبخشی باید کامل شود");
        assert_eq!(total, 1_500_000);
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
        assert!(!sidecar_path(&dest).exists());
    }

    #[test]
    fn stream_download_matches_payload() {
        let data = Arc::new(payload(700_000));
        let port = start_sim_server(SimConfig {
            data: data.clone(),
            no_range: true,
            ignore_range_with_200: false,
            latency_ms: 0,
            per_conn_bps: None,
            drop_after_bytes: None,
            return_429_times: Arc::new(AtomicUsize::new(0)),
            rotate_etag: false,
            req_counter: Arc::new(AtomicUsize::new(0)),
            bytes_sent: Arc::new(AtomicU64::new(0)),
        });
        let dest = tmp_dest("stream");
        let total = run_engine(&format!("http://127.0.0.1:{port}/f.bin"), &dest, 4)
            .expect("دانلود تکی باید کامل شود");
        assert_eq!(total, 700_000);
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
    }

    #[test]
    fn resume_with_changed_connections_and_rotating_cdn_etag() {
        let data = Arc::new(payload(3 * 1024 * 1024));
        let bytes_sent = Arc::new(AtomicU64::new(0));
        let port = start_sim_server(SimConfig {
            data: data.clone(),
            no_range: false,
            ignore_range_with_200: false,
            latency_ms: 25,
            per_conn_bps: Some(512 * 1024),
            drop_after_bytes: None,
            return_429_times: Arc::new(AtomicUsize::new(0)),
            rotate_etag: true,
            req_counter: Arc::new(AtomicUsize::new(0)),
            bytes_sent: bytes_sent.clone(),
        });
        let dest = tmp_dest("resume-cdn");
        let url = format!("http://127.0.0.1:{port}/f.bin");
        let engine = RealEngine::new();
        let (tx, rx) = channel();
        engine
            .start(
                EngineTask {
                    id: "t1".into(),
                    generation: 1,
                    url: url.clone(),
                    dest_path: dest.clone(),
                    connections: 2,
                    resume_from: 0,
                    speed_limit_bps: None,
                    headers: HashMap::new(),
                    network: NetworkSettings::default(),
                },
                tx,
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if let Ok(EngineEvent::Progress { downloaded, .. }) =
                rx.recv_timeout(Duration::from_millis(200))
            {
                if downloaded >= 512 * 1024 {
                    break;
                }
            }
        }
        engine.pause("t1").unwrap();
        std::thread::sleep(Duration::from_millis(400));
        assert!(sidecar_path(&dest).exists());
        let total = run_engine(&url, &dest, 8).expect("ادامه با تغییر تعداد اتصال باید کامل شود");
        assert_eq!(total, data.len() as u64);
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
        assert!(bytes_sent.load(Ordering::Relaxed) < (data.len() as u64 * 125) / 100);
    }

    #[test]
    fn handles_429_retry_after_and_mid_body_drop() {
        let data = Arc::new(payload(1_200_000));
        let port = start_sim_server(SimConfig {
            data: data.clone(),
            no_range: false,
            ignore_range_with_200: false,
            latency_ms: 20,
            per_conn_bps: None,
            drop_after_bytes: Some(128 * 1024),
            return_429_times: Arc::new(AtomicUsize::new(2)),
            rotate_etag: false,
            req_counter: Arc::new(AtomicUsize::new(0)),
            bytes_sent: Arc::new(AtomicU64::new(0)),
        });
        let dest = tmp_dest("429-drop");
        let total = run_engine(&format!("http://127.0.0.1:{port}/f.bin"), &dest, 4)
            .expect("باید از 429 و قطع وسط بدنه بازیابی شود");
        assert_eq!(total, data.len() as u64);
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
    }

    #[test]
    fn falls_back_to_stream_when_range_returns_200() {
        let data = Arc::new(payload(800_000));
        let port = start_sim_server(SimConfig {
            data: data.clone(),
            no_range: false,
            ignore_range_with_200: true,
            latency_ms: 10,
            per_conn_bps: None,
            drop_after_bytes: None,
            return_429_times: Arc::new(AtomicUsize::new(0)),
            rotate_etag: false,
            req_counter: Arc::new(AtomicUsize::new(0)),
            bytes_sent: Arc::new(AtomicU64::new(0)),
        });
        let dest = tmp_dest("200-fallback");
        let total = run_engine(&format!("http://127.0.0.1:{port}/f.bin"), &dest, 4)
            .expect("باید به حالت تک‌جریان تنزل کند و کامل شود");
        assert_eq!(total, data.len() as u64);
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
    }
}
