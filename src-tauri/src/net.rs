//! لایه‌ی شبکه‌ی موتور DownBolt (P1):
//! - ساخت کلاینت reqwest (rustls، HTTP/2، keep-alive، پروکسی سیستم/SOCKS5/HTTP)
//! - حل‌کننده‌ی DNS با پشتیبانی DoH (DNS-over-HTTPS) + کش TTL ۵ دقیقه‌ای + چرخش چند IP
//! - Circuit Breaker به تفکیک هاست (۱۰ خطای گذرا در ۶۰ ثانیه → ۳۰ ثانیه توقف)
//! - کش نتایج پروب (حذف پروب تکراری بین دیالوگ و شروع + کش URL نهایی پس از ریدایرکت)
//! - پارس نام فایل از هدر Content-Disposition (RFC 5987 و RFC 6266)

use crate::model::NetworkSettings;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_DISPOSITION};
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// اطلاعات استخراج‌شده از پروب اولیه (کش‌شده بین دیالوگ تأیید و شروع دانلود).
#[derive(Debug, Clone)]
pub struct ProbeInfo {
    /// نشانی نهایی پس از دنبال‌کردن همه‌ی redirectها
    pub final_url: String,
    pub total: Option<u64>,
    pub ranges: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub suggested_name: Option<String>,
    pub probed_at: Instant,
}

/// کش کوتاه‌مدت پروب (۳ دقیقه) تا پروبِ دیالوگ تأیید دوباره موقع شروع تکرار نشود.
pub struct ProbeCache {
    entries: Mutex<HashMap<String, ProbeInfo>>,
}

impl ProbeCache {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub fn get(&self, original_url: &str) -> Option<ProbeInfo> {
        let mut map = self.entries.lock().unwrap();
        if let Some(info) = map.get(original_url) {
            if info.probed_at.elapsed() < Duration::from_secs(180) {
                return Some(info.clone());
            }
            map.remove(original_url);
        }
        None
    }

    pub fn insert(&self, original_url: String, info: ProbeInfo) {
        let mut map = self.entries.lock().unwrap();
        map.retain(|_, v| v.probed_at.elapsed() < Duration::from_secs(180));
        map.insert(original_url, info);
    }
}

/// Circuit Breaker به تفکیک هاست (بخش ۶٫۲ اسپک):
/// بیش از ۱۰ خطای گذرا در ۶۰ ثانیه → ۳۰ ثانیه هیچ اتصال تازه‌ای به آن هاست باز نمی‌شود.
pub struct HostCircuitBreaker {
    state: Mutex<HashMap<String, HostBreakerState>>,
}

struct HostBreakerState {
    failures: VecDeque<Instant>,
    open_until: Option<Instant>,
}

impl HostCircuitBreaker {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(HashMap::new()),
        }
    }

    pub fn wait_duration(&self, host: &str) -> Option<Duration> {
        let map = self.state.lock().unwrap();
        let entry = map.get(host)?;
        let until = entry.open_until?;
        let now = Instant::now();
        if until > now {
            Some(until - now)
        } else {
            None
        }
    }

    pub fn record_failure(&self, host: &str) {
        let mut map = self.state.lock().unwrap();
        let now = Instant::now();
        let entry = map
            .entry(host.to_string())
            .or_insert_with(|| HostBreakerState {
                failures: VecDeque::new(),
                open_until: None,
            });
        while let Some(&front) = entry.failures.front() {
            if now.duration_since(front) > Duration::from_secs(60) {
                entry.failures.pop_front();
            } else {
                break;
            }
        }
        entry.failures.push_back(now);
        if entry.failures.len() > 10 {
            entry.open_until = Some(now + Duration::from_secs(30));
            entry.failures.clear();
        }
    }

    pub fn record_success(&self, host: &str) {
        let mut map = self.state.lock().unwrap();
        if let Some(entry) = map.get_mut(host) {
            entry.open_until = None;
            entry.failures.clear();
        }
    }
}

/// حل‌کننده‌ی DNS با کش TTL ۵ دقیقه‌ای، پشتیبانی اختیاری از DoH و چرخش چند IP.
pub struct DohMultiIpResolver {
    doh_enabled: bool,
    doh_url: String,
    multi_ip: bool,
    doh_client: reqwest::Client,
    cache: Arc<Mutex<HashMap<String, (Vec<IpAddr>, Instant)>>>,
    rr: AtomicUsize,
}

impl DohMultiIpResolver {
    pub fn new(settings: &NetworkSettings) -> Self {
        let doh_client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(6))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            doh_enabled: settings.doh_enabled,
            doh_url: settings.doh_url.clone(),
            multi_ip: settings.multi_ip_rotation,
            doh_client,
            cache: Arc::new(Mutex::new(HashMap::new())),
            rr: AtomicUsize::new(0),
        }
    }

    fn rotated_addrs(&self, mut ips: Vec<IpAddr>) -> Addrs {
        if self.multi_ip && ips.len() > 1 {
            let shift = self.rr.fetch_add(1, Ordering::Relaxed) % ips.len();
            ips.rotate_left(shift);
        }
        let addrs: Vec<SocketAddr> = ips.into_iter().map(|ip| SocketAddr::new(ip, 0)).collect();
        Box::new(addrs.into_iter())
    }
}

impl Resolve for DohMultiIpResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        if let Ok(ip) = host.parse::<IpAddr>() {
            let addrs: Addrs = Box::new(std::iter::once(SocketAddr::new(ip, 0)));
            return Box::pin(async move { Ok(addrs) });
        }
        if let Ok(map) = self.cache.lock() {
            if let Some((ips, at)) = map.get(&host) {
                if at.elapsed() < Duration::from_secs(300) && !ips.is_empty() {
                    let addrs = self.rotated_addrs(ips.clone());
                    return Box::pin(async move { Ok(addrs) });
                }
            }
        }
        let doh_enabled = self.doh_enabled;
        let doh_url = self.doh_url.clone();
        let doh_client = self.doh_client.clone();
        let multi_ip = self.multi_ip;
        let rr_val = self.rr.fetch_add(1, Ordering::Relaxed);
        let cache = self.cache.clone();

        Box::pin(async move {
            let mut ips: Vec<IpAddr> = Vec::new();
            if doh_enabled {
                let url = format!("{doh_url}?name={host}&type=A");
                if let Ok(resp) = doh_client
                    .get(&url)
                    .header("Accept", "application/dns-json")
                    .send()
                    .await
                {
                    if let Ok(text) = resp.text().await {
                        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                            if let Some(answers) = json.get("Answer").and_then(|a| a.as_array()) {
                                for ans in answers {
                                    if let Some(ip) = ans
                                        .get("data")
                                        .and_then(|d| d.as_str())
                                        .and_then(|s| s.parse::<IpAddr>().ok())
                                    {
                                        ips.push(ip);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if ips.is_empty() {
                let resolved = tokio::net::lookup_host((host.as_str(), 0)).await?;
                ips = resolved.map(|sa| sa.ip()).collect();
            }
            if !ips.is_empty() {
                if let Ok(mut map) = cache.lock() {
                    map.insert(host, (ips.clone(), Instant::now()));
                }
            }
            if multi_ip && ips.len() > 1 {
                let shift = rr_val % ips.len();
                ips.rotate_left(shift);
            }
            let addrs: Vec<SocketAddr> = ips.into_iter().map(|ip| SocketAddr::new(ip, 0)).collect();
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// ساخت کلاینت HTTP پرسرعت برای موتور دانلود (طبق بخش ۹ اسپک).
pub fn build_http_client(
    settings: &NetworkSettings,
    pool_per_host: usize,
) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .user_agent(&settings.user_agent)
        .connect_timeout(Duration::from_secs(10))
        .tcp_keepalive(Duration::from_secs(30))
        .tcp_nodelay(true)
        .pool_max_idle_per_host(pool_per_host.max(4))
        .pool_idle_timeout(Duration::from_secs(90))
        .http2_adaptive_window(true)
        .redirect(reqwest::redirect::Policy::limited(8));

    if let Some(proxy_str) = settings
        .proxy_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let proxy =
            reqwest::Proxy::all(proxy_str).map_err(|e| format!("نشانی پروکسی نامعتبر است: {e}"))?;
        builder = builder.proxy(proxy);
    } else if !settings.use_system_proxy {
        builder = builder.no_proxy();
    }

    if settings
        .proxy_url
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .is_empty()
        && (settings.doh_enabled || settings.multi_ip_rotation)
    {
        builder = builder.dns_resolver(Arc::new(DohMultiIpResolver::new(settings)));
    }

    builder
        .build()
        .map_err(|e| format!("ساخت کلاینت شبکه ناموفق بود: {e}"))
}

/// تبدیل هدرهای سفارشی تسک به HeaderMap امن.
pub fn build_custom_headers(headers: &HashMap<String, String>) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (k, v) in headers {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.trim().as_bytes()),
            HeaderValue::from_str(v.trim()),
        ) {
            map.insert(name, val);
        }
    }
    map
}

/// استخراج هاست نهایی از URL (برای سقف اتصال per-host و circuit breaker).
pub fn host_key(raw_url: &str) -> String {
    url::Url::parse(raw_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_else(|| "unknown".to_string())
}

/// استخراج نام فایل از هدر Content-Disposition (RFC 5987 و RFC 6266).
pub fn parse_content_disposition_filename(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(CONTENT_DISPOSITION)?.to_str().ok()?;
    for part in raw.split(';') {
        let p = part.trim();
        if let Some(rest) = p
            .strip_prefix("filename*=")
            .or_else(|| p.strip_prefix("FILENAME*="))
        {
            let val = rest.trim().trim_matches('"');
            let encoded = val.split("''").nth(1).unwrap_or(val);
            let decoded = percent_decode_utf8(encoded);
            let clean = sanitize_filename(&decoded);
            if !clean.is_empty() {
                return Some(clean);
            }
        }
    }
    for part in raw.split(';') {
        let p = part.trim();
        if let Some(rest) = p
            .strip_prefix("filename=")
            .or_else(|| p.strip_prefix("FILENAME="))
        {
            let val = rest.trim().trim_matches('"');
            let clean = sanitize_filename(val);
            if !clean.is_empty() {
                return Some(clean);
            }
        }
    }
    None
}

fn sanitize_filename(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("").trim();
    base.chars()
        .filter(|&c| !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
        .collect::<String>()
        .trim()
        .to_string()
}

fn percent_decode_utf8(s: &str) -> String {
    fn hex(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// پارس هدر Retry-After (ثانیه؛ سقف ۱۲۰ ثانیه).
pub fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let raw = headers.get("retry-after")?.to_str().ok()?.trim();
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(Duration::from_secs(secs.clamp(1, 120)));
    }
    None
}
