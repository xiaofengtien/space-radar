use chrono::Utc;
use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter};

pub const AUTH_API_BASE: &str = "https://auth.aaron2025.xyz";
pub const CARD_PREFIX: &str = "PRSM-";
pub const PRODUCT_ID: &str = "prism";
pub const APP_VER: &str = "3.3.3";
const OFFLINE_GRACE_SEC: i64 = 24 * 3600;
const HEARTBEAT_SEC: u64 = 300;
const B32_ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

// 允许匹配的产品标识（在 auth.aaron2025.xyz/adming 创建产品时任选其一即可）
const ALLOWED_PRODUCTS: &[&str] = &[
    "prism",
    "modelprism",
    "model_prism",
    "lingjing",
    "prsm",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LicenseRecord {
    pub card: String,
    pub machine: String,
    pub product: String,
    pub product_name: String,
    pub expires: String,
    pub days_left: Option<i64>,
    pub trial: bool,
    pub serial: Option<Value>,
    pub last_ok_at: i64,
    pub activated_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct LicenseStatus {
    pub authorized: bool,
    pub offline_grace: bool,
    pub machine: String,
    pub api_base: &'static str,
    pub card_prefix: &'static str,
    pub product_id: &'static str,
    pub msg: String,
    pub state: Option<LicenseRecord>,
}

fn b32_encode(buf: &[u8]) -> String {
    let mut bits = String::with_capacity(buf.len() * 8 + 4);
    for &b in buf {
        bits.push_str(&format!("{b:08b}"));
    }
    let rem = bits.len() % 5;
    if rem > 0 {
        for _ in 0..(5 - rem) {
            bits.push('0');
        }
    }
    let mut out = String::new();
    for chunk in bits.as_bytes().chunks(5) {
        let s = std::str::from_utf8(chunk).unwrap_or("00000");
        let idx = usize::from_str_radix(s, 2).unwrap_or(0);
        out.push(B32_ALPHABET[idx] as char);
    }
    out
}

pub fn machine_code_from_seed(guid: &str, vol_serial: u32) -> String {
    let mut hasher = Sha256::new();
    hasher.update(guid.trim().to_lowercase().as_bytes());
    hasher.update(vol_serial.to_le_bytes());
    let digest = hasher.finalize();
    let encoded = b32_encode(&digest[0..5]);
    format!("{}-{}", &encoded[0..4], &encoded[4..8])
}

static CACHED_MACHINE: Lazy<String> = Lazy::new(compute_machine_code);

fn compute_machine_code() -> String {
    let mut guid = String::new();
    #[allow(unused_mut)]
    let mut vol: u32 = 0x12345678;

    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = Command::new("ioreg")
            .args(["-rd1", "-c", "IOPlatformExpertDevice"])
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Ok(re) = Regex::new(r#""IOPlatformUUID"\s*=\s*"([^"]+)""#) {
                if let Some(cap) = re.captures(&text) {
                    if let Some(m) = cap.get(1) {
                        guid = m.as_str().to_string();
                    }
                }
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        if let Ok(out) = Command::new("reg")
            .args(["query", r"HKLM\SOFTWARE\Microsoft\Cryptography", "/v", "MachineGuid"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                if line.contains("MachineGuid") {
                    if let Some(last) = line.split_whitespace().last() {
                        guid = last.to_string();
                        break;
                    }
                }
            }
        }
        if let Ok(out) = Command::new("cmd")
            .args(["/c", "vol", "C:"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Ok(re) = Regex::new(r"([0-9A-Fa-f]{4})-([0-9A-Fa-f]{4})") {
                if let Some(cap) = re.captures(&text) {
                    let hex = format!("{}{}", &cap[1], &cap[2]);
                    if let Ok(v) = u32::from_str_radix(&hex, 16) {
                        vol = v;
                    }
                }
            }
        }
    }

    if guid.is_empty() {
        let host = hostname_str();
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_default();
        guid = format!("{host}|{}|{}|{home}", std::env::consts::OS, std::env::consts::ARCH);
    }
    machine_code_from_seed(&guid, vol)
}

pub fn get_machine_code() -> String {
    CACHED_MACHINE.clone()
}

fn hostname_str() -> String {
    if let Ok(env_host) = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")) {
        let s = env_host.trim().to_string();
        if !s.is_empty() {
            return s.chars().take(60).collect();
        }
    }
    let mut cmd = Command::new("hostname");
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    if let Ok(out) = cmd.output() {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !s.is_empty() {
            return s.chars().take(60).collect();
        }
    }
    "unknown-host".into()
}

static PREFIX_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^[A-Z]{2,8}-").unwrap());

pub fn normalize_card(raw: &str) -> String {
    let mut s = raw
        .trim()
        .to_uppercase()
        .replace([' ', '\t', '\r', '\n', '_'], "")
        .replace(['－', '—', '–'], "-");
    if s.is_empty() {
        return s;
    }
    if !PREFIX_RE.is_match(&s) {
        if let Some(rest) = s.strip_prefix("PRSM") {
            s = format!("PRSM-{rest}");
        } else {
            s = format!("{CARD_PREFIX}{s}");
        }
    }
    s
}

fn auth_dir() -> Option<PathBuf> {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()?;
    let dir = PathBuf::from(home).join(".modelprism").join("auth");
    let _ = std::fs::create_dir_all(&dir);
    Some(dir)
}

fn card_path() -> Option<PathBuf> {
    auth_dir().map(|d| d.join("card.json"))
}

fn revoked_path() -> Option<PathBuf> {
    auth_dir().map(|d| d.join("revoked.flag"))
}

fn load_cache() -> Option<LicenseRecord> {
    let p = card_path()?;
    let raw = std::fs::read_to_string(p).ok()?;
    serde_json::from_str(&raw).ok()
}

fn save_cache(rec: &LicenseRecord) {
    if let Some(p) = card_path() {
        if let Ok(s) = serde_json::to_string_pretty(rec) {
            let tmp = p.with_extension("json.tmp");
            if !(std::fs::write(&tmp, &s).is_ok() && std::fs::rename(&tmp, &p).is_ok()) {
                let _ = std::fs::remove_file(&tmp);
                let _ = std::fs::write(&p, &s);
            }
        }
    }
    if let Some(rp) = revoked_path() {
        let _ = std::fs::remove_file(rp);
    }
}

fn mark_revoked(reason: &str) {
    if let Some(rp) = revoked_path() {
        let payload = json!({ "revoked_at": Utc::now().timestamp(), "reason": reason });
        let _ = std::fs::write(rp, payload.to_string());
    }
    if let Some(cp) = card_path() {
        let _ = std::fs::remove_file(cp);
    }
}

fn clear_local_auth() {
    if let Some(cp) = card_path() {
        let _ = std::fs::remove_file(cp);
    }
    if let Some(rp) = revoked_path() {
        let _ = std::fs::remove_file(rp);
    }
}

fn is_revoked_flag() -> bool {
    revoked_path().map(|p| p.exists()).unwrap_or(false)
}

fn within_offline_grace(last_ok_at: i64, now: i64) -> bool {
    // 防止用户把系统时钟往回拨以永久绕过 24h 离线宽限（允许最多 5 分钟 NTP 偏差）
    last_ok_at > 0 && now >= last_ok_at - 300 && (now - last_ok_at) <= OFFLINE_GRACE_SEC
}

fn check_product_allowed(card: &str, server_data: &Value) -> Result<(), String> {
    if !card.starts_with(CARD_PREFIX) {
        return Err(format!("仅支持 {CARD_PREFIX} 开头的 棱镜 ModelPrism 卡密，其他产品卡密不通用"));
    }
    let pid = server_data
        .get("product")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if pid.is_empty() || !ALLOWED_PRODUCTS.contains(&pid.as_str()) {
        let pname = server_data
            .get("product_name")
            .and_then(|x| x.as_str())
            .unwrap_or(if pid.is_empty() { "未知产品" } else { &pid });
        return Err(format!("该卡密属于「{pname}」，不能用于 棱镜 ModelPrism"));
    }
    Ok(())
}

pub struct LicenseManager {
    http: reqwest::Client,
    inner: Mutex<LicenseStatus>,
}

impl LicenseManager {
    pub fn new() -> Arc<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(12))
            .user_agent(format!("ModelPrism/{APP_VER}"))
            .build()
            .expect("init auth client");

        let machine = get_machine_code();
        let now = Utc::now().timestamp();
        // 严格校验本地缓存：必须机器码一致、未被收回、前缀匹配且在 24h 离线宽限期内（防回拨时钟）
        let valid_cache = load_cache().filter(|rec| {
            !is_revoked_flag()
                && rec.machine == machine
                && rec.card.starts_with(CARD_PREFIX)
                && within_offline_grace(rec.last_ok_at, now)
        });
        let initial_ok = valid_cache.is_some();
        Arc::new(Self {
            http,
            inner: Mutex::new(LicenseStatus {
                authorized: initial_ok,
                offline_grace: false,
                machine,
                api_base: AUTH_API_BASE,
                card_prefix: CARD_PREFIX,
                product_id: PRODUCT_ID,
                msg: if initial_ok { "正在校验授权…".into() } else { "请输入卡密激活".into() },
                state: valid_cache,
            }),
        })
    }

    pub fn status(&self) -> LicenseStatus {
        self.inner.lock().unwrap().clone()
    }

    pub fn ensure_authorized(&self) -> Result<(), String> {
        if self.inner.lock().unwrap().authorized {
            Ok(())
        } else {
            Err("尚未激活授权，请先输入有效卡密激活".into())
        }
    }

    async fn post_auth(&self, endpoint: &str, card: &str) -> Result<Value, String> {
        let url = format!("{AUTH_API_BASE}{endpoint}");
        let payload = json!({
            "card": card,
            "machine": get_machine_code(),
            "host": hostname_str(),
            "ver": APP_VER,
        });
        let resp = self
            .http
            .post(&url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    "连接授权服务器超时".to_string()
                } else {
                    format!("无法连接授权服务器: {e}")
                }
            })?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        serde_json::from_str::<Value>(&text)
            .map_err(|_| format!("授权服务器响应异常 (HTTP {status}): {}", text.chars().take(100).collect::<String>()))
    }

    pub async fn activate(&self, raw_card: &str) -> Result<LicenseStatus, String> {
        let card = normalize_card(raw_card);
        if card.is_empty() {
            return Err(self.record_activate_error("请输入卡密（PRSM- 开头）".into()));
        }
        if !card.starts_with(CARD_PREFIX) {
            return Err(self.record_activate_error(format!("卡密格式不对：请使用 {CARD_PREFIX} 开头的 棱镜 ModelPrism 卡密")));
        }
        match self.post_auth("/api/activate", &card).await {
            Ok(data) => {
                let ok_flag = data.get("ok").and_then(|x| x.as_bool()) == Some(true);
                let code_ok = data.get("code").and_then(|x| x.as_i64()) == Some(0);
                if !ok_flag || !code_ok {
                    let msg = data
                        .get("msg")
                        .and_then(|x| x.as_str())
                        .unwrap_or("卡密校验失败")
                        .to_string();
                    return Err(self.record_activate_error(msg));
                }
                if let Err(prod_err) = check_product_allowed(&card, &data) {
                    return Err(self.record_activate_error(prod_err));
                }
                let now = Utc::now().timestamp();
                let rec = LicenseRecord {
                    card,
                    machine: get_machine_code(),
                    product: data.get("product").and_then(|x| x.as_str()).unwrap_or(PRODUCT_ID).to_string(),
                    product_name: data.get("product_name").and_then(|x| x.as_str()).unwrap_or("棱镜 ModelPrism").to_string(),
                    expires: data.get("expires").and_then(|x| x.as_str()).unwrap_or("永久有效").to_string(),
                    days_left: data.get("days_left").and_then(|x| x.as_i64()),
                    trial: data.get("trial").and_then(|x| x.as_bool()).unwrap_or(false),
                    serial: data.get("serial").cloned(),
                    last_ok_at: now,
                    activated_at: now,
                };
                save_cache(&rec);
                let msg = data.get("msg").and_then(|x| x.as_str()).unwrap_or("激活成功").to_string();
                Ok(self.update_state(true, false, msg, Some(rec)))
            }
            Err(e) => Err(self.record_activate_error(format!("联网激活失败：{e}"))),
        }
    }

    fn record_activate_error(&self, err_msg: String) -> String {
        let mut guard = self.inner.lock().unwrap();
        // 已激活状态下换卡失败：保留原有效授权，仅返回错误给前端弹窗
        if !guard.authorized {
            guard.authorized = false;
            guard.offline_grace = false;
            guard.msg = err_msg.clone();
            guard.state = None;
        }
        err_msg
    }

    pub async fn recheck(&self, app: Option<&AppHandle>) -> LicenseStatus {
        let cache = load_cache();
        if is_revoked_flag() {
            let st = self.update_state(false, false, "授权已失效或被收回，请重新激活".into(), None);
            if let Some(a) = app {
                let _ = a.emit("probe:license", st.clone());
            }
            return st;
        }
        let Some(rec) = cache else {
            let st = self.update_state(false, false, "请输入卡密激活".into(), None);
            if let Some(a) = app {
                let _ = a.emit("probe:license", st.clone());
            }
            return st;
        };
        if rec.machine != get_machine_code() {
            clear_local_auth();
            let st = self.update_state(false, false, "授权文件与当前机器码不匹配，请重新激活".into(), None);
            if let Some(a) = app {
                let _ = a.emit("probe:license", st.clone());
            }
            return st;
        }

        match self.post_auth("/api/recheck", &rec.card).await {
            Ok(data) => {
                let ok_flag = data.get("ok").and_then(|x| x.as_bool()) == Some(true);
                let code_ok = data.get("code").and_then(|x| x.as_i64()) == Some(0);
                if ok_flag && code_ok {
                    if let Err(prod_err) = check_product_allowed(&rec.card, &data) {
                        mark_revoked(&prod_err);
                        let st = self.update_state(false, false, prod_err, None);
                        if let Some(a) = app {
                            let _ = a.emit("probe:license", st.clone());
                        }
                        return st;
                    }
                    let next = LicenseRecord {
                        card: rec.card,
                        machine: get_machine_code(),
                        product: data.get("product").and_then(|x| x.as_str()).unwrap_or(&rec.product).to_string(),
                        product_name: data.get("product_name").and_then(|x| x.as_str()).unwrap_or(&rec.product_name).to_string(),
                        expires: data.get("expires").and_then(|x| x.as_str()).unwrap_or(&rec.expires).to_string(),
                        days_left: data.get("days_left").and_then(|x| x.as_i64()).or(rec.days_left),
                        trial: data.get("trial").and_then(|x| x.as_bool()).unwrap_or(rec.trial),
                        serial: rec.serial,
                        last_ok_at: Utc::now().timestamp(),
                        activated_at: rec.activated_at,
                    };
                    save_cache(&next);
                    let st = self.update_state(true, false, "授权有效".into(), Some(next));
                    if let Some(a) = app {
                        let _ = a.emit("probe:license", st.clone());
                    }
                    return st;
                }

                let code = data.get("code").and_then(|x| x.as_i64()).unwrap_or(3);
                let msg = data
                    .get("msg")
                    .and_then(|x| x.as_str())
                    .unwrap_or("卡密已失效或被收回")
                    .to_string();
                let revoked = matches!(code, 2 | 3 | 5 | 6 | 7)
                    || data.get("banned").and_then(|x| x.as_bool()).unwrap_or(false)
                    || data.get("revoked").and_then(|x| x.as_bool()).unwrap_or(false);
                if revoked {
                    mark_revoked(&msg);
                }
                let st = self.update_state(false, false, msg, None);
                if let Some(a) = app {
                    let _ = a.emit("probe:license", st.clone());
                }
                st
            }
            Err(e) => {
                let now = Utc::now().timestamp();
                if within_offline_grace(rec.last_ok_at, now) {
                    let remain_h = ((OFFLINE_GRACE_SEC - (now - rec.last_ok_at).max(0)) / 3600).max(1);
                    let st = self.update_state(
                        true,
                        true,
                        format!("离线宽限模式（剩余约 {remain_h} 小时）"),
                        Some(rec),
                    );
                    if let Some(a) = app {
                        let _ = a.emit("probe:license", st.clone());
                    }
                    return st;
                }
                let st = self.update_state(false, false, format!("无法连接授权服务器且超出离线宽限：{e}"), None);
                if let Some(a) = app {
                    let _ = a.emit("probe:license", st.clone());
                }
                st
            }
        }
    }

    pub fn logout(&self, app: &AppHandle) -> LicenseStatus {
        clear_local_auth();
        let st = self.update_state(false, false, "已退出授权，请重新输入卡密".into(), None);
        let _ = app.emit("probe:license", st.clone());
        st
    }

    pub fn start_background_heartbeat<F>(self: &Arc<Self>, app: AppHandle, on_revoked: F)
    where
        F: Fn(&AppHandle) + Send + Sync + 'static,
    {
        let me = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            // 启动立即静默校验一次
            let st0 = me.recheck(Some(&app)).await;
            if !st0.authorized {
                on_revoked(&app);
            }
            let mut interval = tokio::time::interval(Duration::from_secs(HEARTBEAT_SEC));
            interval.tick().await;
            loop {
                interval.tick().await;
                if me.status().authorized {
                    let st = me.recheck(Some(&app)).await;
                    if !st.authorized {
                        on_revoked(&app);
                    }
                }
            }
        });
    }

    fn update_state(&self, authorized: bool, offline_grace: bool, msg: String, state: Option<LicenseRecord>) -> LicenseStatus {
        let mut guard = self.inner.lock().unwrap();
        guard.authorized = authorized;
        guard.offline_grace = offline_grace;
        guard.msg = msg;
        guard.state = state;
        guard.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_machine_code_format() {
        let mc = machine_code_from_seed("550e8400-e29b-41d4-a716-446655440000", 0x12345678);
        assert_eq!(mc.len(), 9);
        assert_eq!(&mc[4..5], "-");
        // Verify deterministic
        assert_eq!(mc, machine_code_from_seed("550E8400-E29B-41D4-A716-446655440000", 0x12345678));
    }

    #[test]
    fn test_normalize_card() {
        assert_eq!(normalize_card(" prsm-abcd-1234 "), "PRSM-ABCD-1234");
        assert_eq!(normalize_card("prsmabcd1234"), "PRSM-ABCD1234");
        assert_eq!(normalize_card("ABCD-1234"), "ABCD-1234");
        assert_eq!(normalize_card("12345678"), "PRSM-12345678");
    }

    #[test]
    fn test_offline_grace_clock_rollback() {
        let base = 1_800_000_000i64;
        assert!(within_offline_grace(base, base + 3600));
        assert!(within_offline_grace(base, base - 60)); // 允许小幅 NTP 偏差
        assert!(!within_offline_grace(base, base + OFFLINE_GRACE_SEC + 10)); // 超出 24h
        assert!(!within_offline_grace(base, base - 3600)); // 拦截系统时钟回拨 1 小时
    }
}
