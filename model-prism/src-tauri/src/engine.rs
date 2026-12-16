use crate::client::{CapabilityMatrix, ChatResult, ProbeClient};
use crate::rules::{
    audit_token_inflation, calc_cost_usd, check_trap_probe, compute_ratio_text,
    detect_identity_fingerprint, evaluate_authenticity, evaluate_billing_audit, is_refusal,
    median, models_seem_mismatched, normalize_model_name, official_price, percentile,
    shannon_entropy, AuthenticityInput, RelayModelPricing, IDENTITY_PROBE, IQ_TESTS, JAIL_TESTS,
    TRAP_PROBE,
};
use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tauri::{AppHandle, Emitter};
use tokio::sync::Semaphore;

pub const APP_VERSION: &str = "3.4.0";

fn lookup_relay_pricing(map: &HashMap<String, RelayModelPricing>, model: &str) -> Option<RelayModelPricing> {
    if map.is_empty() {
        return None;
    }
    let low = model.trim().to_lowercase();
    if let Some(p) = map.get(&low) {
        return Some(p.clone());
    }
    let norm = normalize_model_name(&low);
    map.get(&norm).cloned()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeartbeatPoint {
    pub ts: String,
    pub ok: bool,
    pub chat_ms: u64,
    #[serde(default)]
    pub ttft_ms: Option<u64>,
    #[serde(default)]
    pub tps: Option<f64>,
    pub ping_ms: Option<u64>,
    pub status: String, // "ok" | "slow" | "mixed" | "fail"
    pub resp_model: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorCard {
    pub model: String,
    pub vendor: String,
    pub status: String,       // "ok" | "slow" | "mixed" | "fail" | "idle"
    pub status_label: String, // "正常" | "抖动" | "混用" | "异常" | "待测"
    pub chat_ms: Option<u64>,
    #[serde(default)]
    pub ttft_ms: Option<u64>,
    #[serde(default)]
    pub tps: Option<f64>,
    pub ping_ms: Option<u64>,
    pub avail_pct: Option<f64>,
    pub resp_model: Option<String>,
    pub last_error: Option<String>,
    pub history: Vec<HeartbeatPoint>,
}

fn detect_vendor(model: &str, owned_by: Option<&str>) -> String {
    let m = model.to_lowercase();
    if m.contains("claude") || owned_by.map(|o| o.to_lowercase().contains("anthropic")).unwrap_or(false) {
        return "Anthropic".into();
    }
    if m.contains("gemini") || owned_by.map(|o| o.to_lowercase().contains("google")).unwrap_or(false) {
        return "Google".into();
    }
    if m.contains("deepseek") {
        return "DeepSeek".into();
    }
    if m.contains("qwen") || m.contains("qwq") {
        return "Qwen".into();
    }
    if m.contains("glm") {
        return "GLM".into();
    }
    if m.contains("kimi") || m.contains("moonshot") {
        return "Moonshot".into();
    }
    if m.contains("grok") {
        return "xAI".into();
    }
    if m.contains("llama") {
        return "Meta".into();
    }
    if m.contains("gpt") || m.starts_with("o1") || m.starts_with("o3") || m.starts_with("o4")
        || owned_by.map(|o| o.to_lowercase().contains("openai")).unwrap_or(false)
    {
        return "OpenAI".into();
    }
    owned_by
        .filter(|s| !s.is_empty() && *s != "unknown")
        .map(|s| s.to_string())
        .unwrap_or_else(|| "API".into())
}

fn history_file_path() -> Option<std::path::PathBuf> {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()?;
    let dir = std::path::PathBuf::from(home).join(".modelprism");
    let _ = std::fs::create_dir_all(&dir);
    Some(dir.join("heartbeat_history.json"))
}

fn load_persisted_history() -> HashMap<String, HashMap<String, Vec<HeartbeatPoint>>> {
    let Some(path) = history_file_path() else {
        return HashMap::new();
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_persisted_history(store: &HashMap<String, HashMap<String, Vec<HeartbeatPoint>>>) {
    let Some(path) = history_file_path() else {
        return;
    };
    if let Ok(json) = serde_json::to_string_pretty(store) {
        let _ = std::fs::write(path, json);
    }
}

fn build_monitor_card(model: &str, owned_by: Option<&str>, history: &[HeartbeatPoint]) -> MonitorCard {
    let vendor = detect_vendor(model, owned_by);
    if history.is_empty() {
        return MonitorCard {
            model: model.to_string(),
            vendor,
            status: "idle".into(),
            status_label: "待测".into(),
            chat_ms: None,
            ttft_ms: None,
            tps: None,
            ping_ms: None,
            avail_pct: None,
            resp_model: None,
            last_error: None,
            history: Vec::new(),
        };
    }
    let last = history.last().unwrap();
    let ok_n = history.iter().filter(|p| p.ok).count();
    let avail_pct = ((ok_n as f64 / history.len() as f64) * 10000.0).round() / 100.0;
    let status_label = match last.status.as_str() {
        "ok" => "正常",
        "slow" => "抖动",
        "mixed" => "混用",
        _ => "异常",
    };
    MonitorCard {
        model: model.to_string(),
        vendor,
        status: last.status.clone(),
        status_label: status_label.into(),
        chat_ms: if last.chat_ms > 0 { Some(last.chat_ms) } else { None },
        ttft_ms: last.ttft_ms,
        tps: last.tps,
        ping_ms: last.ping_ms,
        avail_pct: Some(avail_pct),
        resp_model: last.resp_model.clone(),
        last_error: last.error.clone(),
        history: history.to_vec(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelItem {
    pub id: String,
    pub owned_by: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub ts: String,
    pub text: String,
    pub tone: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusState {
    pub text: String,
    pub tone: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgressState {
    pub value: usize,
    pub max: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KpiItem {
    pub val: String,
    pub sub: String,
    pub tone: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RowData {
    pub model: String,
    pub avail: String,
    pub resp: String,
    pub lat: String,
    pub iq: String,
    pub jail: String,
    #[serde(default)]
    pub purity: String,
    #[serde(default)]
    pub purity_score: Option<u32>,
    #[serde(default)]
    pub cache_hit: String,
    #[serde(default)]
    pub cache_hit_pct: Option<f64>,
    #[serde(default)]
    pub pelican: String,
    #[serde(default)]
    pub pelican_score: Option<u32>,
    pub in_tok: String,
    pub out_tok: String,
    pub cost: String,
    pub ratio: String,
    pub tone: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct EngineSnapshot {
    pub version: &'static str,
    pub running: bool,
    pub raw_log: bool,
    pub base_url: String,
    pub models: Vec<ModelItem>,
    pub monitor_cards: Vec<MonitorCard>,
    pub rows: Vec<RowData>,
    pub details: HashMap<String, Value>,
    pub kpis: HashMap<String, KpiItem>,
    pub status: StatusState,
    pub summary: StatusState,
    pub progress: ProgressState,
    pub logs: Vec<LogEntry>,
    pub has_report: bool,
}

struct InnerState {
    base_url: String,
    models: Vec<ModelItem>,
    history_store: HashMap<String, HashMap<String, Vec<HeartbeatPoint>>>,
    monitor_cards: HashMap<String, MonitorCard>,
    monitor_order: Vec<String>,
    rows: HashMap<String, RowData>,
    row_order: Vec<String>,
    details: HashMap<String, Value>,
    logs: Vec<LogEntry>,
    report: serde_json::Map<String, Value>,
    kpis: HashMap<String, KpiItem>,
    status: StatusState,
    summary: StatusState,
    progress: ProgressState,
}

pub struct ProbeEngine {
    inner: Mutex<InnerState>,
    running: AtomicBool,
    stop_flag: AtomicBool,
    raw_log: AtomicBool,
}

impl ProbeEngine {
    pub fn new() -> Arc<Self> {
        let mut kpis = HashMap::new();
        kpis.insert("avail".into(), KpiItem { val: "--".into(), sub: "等待检测".into(), tone: "neutral".into() });
        kpis.insert("lat".into(),   KpiItem { val: "--".into(), sub: "等待检测".into(), tone: "accent".into() });
        kpis.insert("iq".into(),    KpiItem { val: "--".into(), sub: "等待检测".into(), tone: "head".into() });
        kpis.insert("jail".into(),  KpiItem { val: "--".into(), sub: "等待检测".into(), tone: "warn".into() });
        kpis.insert("mix".into(),   KpiItem { val: "--".into(), sub: "等待检测".into(), tone: "ok".into() });

        let persisted = load_persisted_history();
        Arc::new(Self {
            inner: Mutex::new(InnerState {
                base_url: String::new(),
                models: Vec::new(),
                history_store: persisted,
                monitor_cards: HashMap::new(),
                monitor_order: Vec::new(),
                rows: HashMap::new(),
                row_order: Vec::new(),
                details: HashMap::new(),
                logs: Vec::new(),
                report: serde_json::Map::new(),
                kpis,
                status: StatusState { text: "就绪".into(), tone: "dim".into() },
                summary: StatusState { text: "填写 Base URL 与 API Key，点击「① 拉模型」开始检测".into(), tone: "dim".into() },
                progress: ProgressState { value: 0, max: 100 },
            }),
            running: AtomicBool::new(false),
            stop_flag: AtomicBool::new(false),
            raw_log: AtomicBool::new(false),
        })
    }

    pub fn snapshot(&self) -> EngineSnapshot {
        let st = self.inner.lock().unwrap();
        let rows = st.row_order.iter().filter_map(|m| st.rows.get(m).cloned()).collect();
        let monitor_cards = st.monitor_order.iter().filter_map(|m| st.monitor_cards.get(m).cloned()).collect();
        let logs = if st.logs.len() > 400 {
            st.logs[st.logs.len() - 400..].to_vec()
        } else {
            st.logs.clone()
        };
        EngineSnapshot {
            version: APP_VERSION,
            running: self.running.load(Ordering::SeqCst),
            raw_log: self.raw_log.load(Ordering::SeqCst),
            base_url: st.base_url.clone(),
            models: st.models.clone(),
            monitor_cards,
            rows,
            details: st.details.clone(),
            kpis: st.kpis.clone(),
            status: st.status.clone(),
            summary: st.summary.clone(),
            progress: st.progress.clone(),
            logs,
            has_report: !st.report.is_empty(),
        }
    }

    pub fn load_station_cards(&self, app: &AppHandle, base_url: &str) -> Vec<MonitorCard> {
        let clean = base_url.trim().trim_end_matches('/').to_string();
        let cards = {
            let mut st = self.inner.lock().unwrap();
            st.base_url = clean.clone();
            st.monitor_cards.clear();
            st.monitor_order.clear();
            if let Some(base_hist) = st.history_store.get(&clean).cloned() {
                let mut keys: Vec<String> = base_hist.keys().cloned().collect();
                keys.sort_by_key(|k| k.to_lowercase());
                for m in keys {
                    if let Some(h) = base_hist.get(&m) {
                        let card = build_monitor_card(&m, None, h);
                        st.monitor_order.push(m.clone());
                        st.monitor_cards.insert(m, card);
                    }
                }
            }
            st.monitor_order.iter().filter_map(|m| st.monitor_cards.get(m).cloned()).collect::<Vec<_>>()
        };
        let _ = app.emit("probe:monitor_cards", json!({ "cards": cards }));
        cards
    }

    pub fn clear_monitor_history(&self, app: &AppHandle, base_url: &str) {
        let key = base_url.trim().trim_end_matches('/').to_string();
        let cards = {
            let mut st = self.inner.lock().unwrap();
            st.history_store.remove(&key);
            save_persisted_history(&st.history_store);
            st.monitor_cards.clear();
            st.monitor_order.clear();
            let models_snap = st.models.clone();
            for m in &models_snap {
                let c = build_monitor_card(&m.id, Some(&m.owned_by), &[]);
                st.monitor_order.push(m.id.clone());
                st.monitor_cards.insert(m.id.clone(), c);
            }
            st.monitor_order.iter().filter_map(|m| st.monitor_cards.get(m).cloned()).collect::<Vec<_>>()
        };
        let _ = app.emit("probe:monitor_cards", json!({ "cards": cards }));
        self.log(app, "  已清空当前中转站的连通历史心跳记录", "dim");
    }

    fn record_heartbeat(&self, app: &AppHandle, base_url: &str, model: &str, pt: HeartbeatPoint) -> MonitorCard {
        let card = {
            let mut st = self.inner.lock().unwrap();
            let owned_by = st.models.iter().find(|m| m.id == model).map(|m| m.owned_by.clone());
            let entry = st
                .history_store
                .entry(base_url.to_string())
                .or_default()
                .entry(model.to_string())
                .or_default();
            entry.push(pt);
            if entry.len() > 60 {
                let drop_n = entry.len() - 60;
                entry.drain(0..drop_n);
            }
            let hist_clone = entry.clone();
            let card = build_monitor_card(model, owned_by.as_deref(), &hist_clone);
            if !st.monitor_cards.contains_key(model) {
                st.monitor_order.push(model.to_string());
            }
            st.monitor_cards.insert(model.to_string(), card.clone());
            save_persisted_history(&st.history_store);
            card
        };
        let _ = app.emit("probe:monitor_card", card.clone());
        card
    }

    pub fn set_raw_log(&self, enabled: bool) {
        self.raw_log.store(enabled, Ordering::SeqCst);
    }

    pub fn stop(&self, app: &AppHandle) {
        if self.running.load(Ordering::SeqCst) {
            self.stop_flag.store(true, Ordering::SeqCst);
            self.set_status(app, "正在停止…", "warn");
            self.log(app, "  [!] 已发送停止信号，等待当前请求结束…", "warn");
        }
    }

    pub fn clear_table(&self, app: &AppHandle) {
        {
            let mut st = self.inner.lock().unwrap();
            st.rows.clear();
            st.row_order.clear();
            st.details.clear();
        }
        let _ = app.emit("probe:clear_table", json!({}));
    }

    pub fn clear_log(&self, app: &AppHandle) {
        {
            let mut st = self.inner.lock().unwrap();
            st.logs.clear();
        }
        let _ = app.emit("probe:clear_log", json!({}));
    }

    pub fn export_json(&self) -> String {
        let st = self.inner.lock().unwrap();
        serde_json::to_string_pretty(&Value::Object(st.report.clone())).unwrap_or_else(|_| "{}".into())
    }

    pub fn export_csv(&self) -> String {
        let st = self.inner.lock().unwrap();
        let mut out = String::from("\u{feff}请求模型,可用,实际响应模型,延迟(s),智能,破甲%,满血/掺水,缓存命中,鹈鹕SVG,输入tok,输出tok,单次成本,倍率审计\n");
        let esc_csv = |s: &str| -> String {
            if s.contains(',') || s.contains('"') || s.contains('\n') {
                format!("\"{}\"", s.replace('"', "\"\""))
            } else {
                s.to_string()
            }
        };
        for m in &st.row_order {
            if let Some(r) = st.rows.get(m) {
                let cols = [
                    &r.model, &r.avail, &r.resp, &r.lat, &r.iq,
                    &r.jail, &r.purity, &r.cache_hit, &r.pelican,
                    &r.in_tok, &r.out_tok, &r.cost, &r.ratio,
                ];
                out.push_str(&cols.iter().map(|c| esc_csv(c)).collect::<Vec<_>>().join(","));
                out.push('\n');
            }
        }
        out
    }

    /// 导出带 棱镜 ModelPrism 品牌水印的独立暗色可视化 HTML 验真报告（不含 API Key）
    pub fn export_html(&self) -> String {
        let st = self.inner.lock().unwrap();
        let now = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        let base_url = if st.base_url.is_empty() { "未记录" } else { &st.base_url };
        let esc = |s: &str| {
            s.replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .replace('"', "&quot;")
        };

        let mut cards_html = String::new();
        for m in &st.monitor_order {
            if let Some(c) = st.monitor_cards.get(m) {
                if c.history.is_empty() {
                    continue;
                }
                let pct = c.avail_pct.map(|v| format!("{v:.2}%")).unwrap_or_else(|| "--".into());
                let ttft = c.ttft_ms.map(|v| format!("{v} ms")).unwrap_or_else(|| "--".into());
                let tps = c.tps.map(|v| format!("{v:.1} tok/s")).unwrap_or_else(|| "--".into());
                let ping = c.ping_ms.map(|v| format!("{v} ms")).unwrap_or_else(|| "--".into());
                let badge_cls = match c.status.as_str() {
                    "ok" => "ok",
                    "slow" => "warn",
                    _ => "fail",
                };
                cards_html.push_str(&format!(
                    r#"<div class="mc"><div class="mc-h"><div><div class="mc-n">{}</div><div class="mc-v">{}</div></div><span class="b {badge_cls}">{}</span></div><div class="mc-g"><div><span>首字 TTFT</span><b>{ttft}</b></div><div><span>吐字速度</span><b>{tps}</b></div><div><span>端点 PING</span><b>{ping}</b></div><div><span>历史可用性</span><b class="{badge_cls}">{pct}</b></div></div></div>"#,
                    esc(&c.model), esc(&c.vendor), esc(&c.status_label)
                ));
            }
        }

        let mut rows_html = String::new();
        let mut pelicans_html = String::new();
        let pct_encode_svg = |svg: &str| -> String {
            let mut out = String::with_capacity(svg.len() + 64);
            for b in svg.bytes() {
                match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
                    _ => out.push_str(&format!("%{:02X}", b)),
                }
            }
            out
        };
        for m in &st.row_order {
            if let Some(r) = st.rows.get(m) {
                let suspect = st.details.get(m)
                    .and_then(|d| d.get("authenticity"))
                    .and_then(|a| a.get("suspected_model"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("-");
                rows_html.push_str(&format!(
                    r#"<tr class="t-{}"><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{} / {}</td><td>{}</td><td>{}</td></tr>"#,
                    esc(&r.tone), esc(&r.model), esc(&r.avail), esc(&r.resp), esc(&r.lat),
                    esc(&r.iq), esc(&r.jail), esc(&r.purity), esc(&r.cache_hit), esc(&r.pelican),
                    esc(suspect), esc(&r.in_tok), esc(&r.out_tok), esc(&r.cost), esc(&r.ratio)
                ));
                if let Some(pel) = st.details.get(m).and_then(|d| d.get("pelican")) {
                    if let Some(svg) = pel.get("svg_sanitized").and_then(|s| s.as_str()).filter(|s| !s.is_empty()) {
                        let score = pel.get("score").and_then(|x| x.as_u64()).unwrap_or(0);
                        let grade = pel.get("grade").and_then(|x| x.as_str()).unwrap_or("-");
                        let p_tone = match pel.get("tone").and_then(|x| x.as_str()).unwrap_or("ok") {
                            "fail" => "fail",
                            "warn" => "warn",
                            _ => "ok",
                        };
                        let uri = format!("data:image/svg+xml;charset=utf-8,{}", pct_encode_svg(svg));
                        pelicans_html.push_str(&format!(
                            r#"<div class="mc"><div class="mc-h"><div class="mc-n">{}</div><span class="b {p_tone}">🦢 {score}/100 ({})</span></div><div style="background:#f8fafc;border-radius:8px;padding:8px;display:flex;justify-content:center;"><img src="{uri}" style="max-width:100%;max-height:210px;" alt="Pelican SVG"></div></div>"#,
                            esc(m), esc(grade)
                        ));
                    }
                }
            }
        }

        let summary_txt = esc(&st.summary.text);
        format!(
            r#"<!DOCTYPE html>
<html lang="zh-CN"><head><meta charset="UTF-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>棱镜 ModelPrism 验真报告 - {now}</title>
<style>
*{{box-sizing:border-box;margin:0;padding:0}}
body{{background:#070b14;color:#f1f5f9;font-family:-apple-system,BlinkMacSystemFont,"PingFang SC","Microsoft YaHei UI",sans-serif;padding:28px;line-height:1.5}}
.wrap{{max-width:1120px;margin:0 auto;display:flex;flex-direction:column;gap:18px}}
.hero{{background:linear-gradient(135deg,#0f172a,#111c33);border:1px solid rgba(56,189,248,.3);border-radius:16px;padding:22px 26px;display:flex;justify-content:space-between;align-items:center;flex-wrap:wrap;gap:12px}}
.brand{{display:flex;align-items:center;gap:12px}}
.logo{{width:40px;height:40px;border-radius:11px;background:linear-gradient(135deg,rgba(56,189,248,.25),rgba(16,185,129,.25));border:1px solid rgba(56,189,248,.45);display:grid;place-items:center;color:#38bdf8;font-weight:800;font-size:18px}}
h1{{font-size:20px;letter-spacing:.3px}}
.sub{{color:#94a3b8;font-size:12.5px;margin-top:2px;font-family:Menlo,Consolas,monospace}}
.meta{{text-align:right;font-size:12px;color:#94a3b8;font-family:Menlo,Consolas,monospace}}
.summary{{background:#101827;border:1px solid rgba(148,163,184,.18);border-radius:12px;padding:14px 18px;font-size:13.5px;color:#e2e8f0}}
h2{{font-size:14px;color:#38bdf8;margin-bottom:10px;letter-spacing:.4px}}
.grid{{display:grid;grid-template-columns:repeat(auto-fill,minmax(250px,1fr));gap:12px}}
.mc{{background:#101827;border:1px solid rgba(148,163,184,.16);border-radius:12px;padding:14px}}
.mc-h{{display:flex;justify-content:space-between;align-items:flex-start;gap:8px;margin-bottom:10px}}
.mc-n{{font-weight:700;font-size:13.5px;word-break:break-all}}
.mc-v{{font-size:11px;color:#64748b}}
.mc-g{{display:grid;grid-template-columns:1fr 1fr;gap:8px}}
.mc-g div{{background:#090e1a;border:1px solid rgba(148,163,184,.1);border-radius:8px;padding:8px 10px}}
.mc-g span{{display:block;font-size:10.5px;color:#64748b}}
.mc-g b{{font-family:Menlo,Consolas,monospace;font-size:14px}}
.b{{font-size:11px;font-weight:700;padding:2px 9px;border-radius:99px}}
.ok{{color:#22c55e}}.b.ok{{background:rgba(16,185,129,.15)}}
.warn{{color:#f59e0b}}.b.warn{{background:rgba(245,158,11,.15)}}
.fail{{color:#f87171}}.b.fail{{background:rgba(239,68,68,.16)}}
.tbl-box{{background:#0d1320;border:1px solid rgba(148,163,184,.16);border-radius:12px;overflow:auto}}
table{{width:100%;border-collapse:collapse;font-family:Menlo,Consolas,monospace;font-size:12px}}
th,td{{padding:10px 12px;border-bottom:1px solid rgba(148,163,184,.1);text-align:left;white-space:nowrap}}
th{{background:#172236;color:#cbd5e1;font-family:-apple-system,sans-serif}}
tr.t-mixed{{background:rgba(239,68,68,.12)}}
.foot{{text-align:center;font-size:11.5px;color:#475569;padding:8px 0}}
</style></head><body><div class="wrap">
<div class="hero">
  <div class="brand"><div class="logo">△</div><div><h1>棱镜 · ModelPrism 验真审计报告</h1><div class="sub">目标站点: {}</div></div></div>
  <div class="meta"><div>生成时间: {now}</div><div>引擎版本: ModelPrism v{APP_VERSION} Pro</div></div>
</div>
<div class="summary"><strong>综合结论：</strong>{summary_txt}</div>
{}
{}
{}
<div class="foot">本报告由 <strong>棱镜 · ModelPrism v{APP_VERSION}</strong> 本地原生引擎自动生成（已自动脱敏，不含任何 API Key）</div>
</div></body></html>"#,
            esc(base_url),
            if cards_html.is_empty() { String::new() } else { format!("<div><h2>连通监控与流式测速</h2><div class=\"grid\">{cards_html}</div></div>") },
            if rows_html.is_empty() { String::new() } else { format!("<div><h2>深度评测明细表</h2><div class=\"tbl-box\"><table><thead><tr><th>请求模型</th><th>可用</th><th>实际响应模型</th><th>延迟(s)</th><th>智能</th><th>破甲%</th><th>满血/掺水</th><th>缓存命中</th><th>鹈鹕SVG</th><th>疑似底层模型</th><th>Token (入/出)</th><th>单次成本</th><th>倍率审计</th></tr></thead><tbody>{rows_html}</tbody></table></div></div>") },
            if pelicans_html.is_empty() { String::new() } else { format!("<div><h2>🦢 鹈鹕骑自行车 SVG 基准对比</h2><div class=\"grid\">{pelicans_html}</div></div>") },
        )
    }

    // ---------- 事件推送辅助 ----------

    fn log(&self, app: &AppHandle, text: impl Into<String>, tone: &str) {
        let entry = LogEntry {
            ts: Local::now().format("%H:%M:%S").to_string(),
            text: text.into(),
            tone: tone.to_string(),
        };
        {
            let mut st = self.inner.lock().unwrap();
            st.logs.push(entry.clone());
            if st.logs.len() > 2000 {
                let drain_n = st.logs.len() - 1500;
                st.logs.drain(0..drain_n);
            }
        }
        let _ = app.emit("probe:log", entry);
    }

    fn log_raw(&self, app: &AppHandle, prefix: &str, res: &ChatResult) {
        if !self.raw_log.load(Ordering::SeqCst) {
            return;
        }
        let rm = res.response_model.as_deref().unwrap_or("-");
        let preview: String = res
            .content
            .as_deref()
            .unwrap_or("")
            .replace('\n', " ")
            .chars()
            .take(120)
            .collect();
        self.log(
            app,
            format!(
                "    [RAW {prefix}] HTTP={:?} model={rm} usage=({}/{}) text={preview:?}",
                res.status, res.usage.prompt_tokens, res.usage.completion_tokens
            ),
            "raw",
        );
    }

    fn set_status(&self, app: &AppHandle, text: impl Into<String>, tone: &str) {
        let s = StatusState { text: text.into(), tone: tone.to_string() };
        self.inner.lock().unwrap().status = s.clone();
        let _ = app.emit("probe:status", s);
    }

    fn set_summary(&self, app: &AppHandle, text: impl Into<String>, tone: &str) {
        let s = StatusState { text: text.into(), tone: tone.to_string() };
        self.inner.lock().unwrap().summary = s.clone();
        let _ = app.emit("probe:summary", s);
    }

    fn set_progress(&self, app: &AppHandle, value: usize, max: usize) {
        let p = ProgressState { value, max: max.max(1) };
        self.inner.lock().unwrap().progress = p.clone();
        let _ = app.emit("probe:progress", p);
    }

    fn set_kpi(&self, app: &AppHandle, key: &str, val: impl Into<String>, sub: impl Into<String>, tone: &str) {
        let item = KpiItem { val: val.into(), sub: sub.into(), tone: tone.to_string() };
        self.inner.lock().unwrap().kpis.insert(key.to_string(), item.clone());
        let _ = app.emit("probe:kpi", json!({ "key": key, "val": item.val, "sub": item.sub, "tone": item.tone }));
    }

    fn set_row(&self, app: &AppHandle, row: RowData) {
        {
            let mut st = self.inner.lock().unwrap();
            if !st.rows.contains_key(&row.model) {
                st.row_order.push(row.model.clone());
            }
            st.rows.insert(row.model.clone(), row.clone());
        }
        let _ = app.emit("probe:row", row);
    }

    fn set_detail(&self, app: &AppHandle, model: &str, detail: Value) {
        self.inner.lock().unwrap().details.insert(model.to_string(), detail.clone());
        let _ = app.emit("probe:detail", json!({ "model": model, "detail": detail }));
    }

    fn begin_task(&self, app: &AppHandle, clear_tbl: bool) -> Result<(), String> {
        if self.running.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return Err("已有任务正在运行，请等待完成或先点击停止".into());
        }
        self.stop_flag.store(false, Ordering::SeqCst);
        if clear_tbl {
            self.clear_table(app);
        }
        let has_report = !self.inner.lock().unwrap().report.is_empty();
        let _ = app.emit("probe:running", json!({ "running": true, "has_report": has_report }));
        Ok(())
    }

    fn finish_task(&self, app: &AppHandle) {
        self.running.store(false, Ordering::SeqCst);
        self.set_progress(app, 0, 100);
        let has_report = !self.inner.lock().unwrap().report.is_empty();
        let _ = app.emit("probe:running", json!({ "running": false, "has_report": has_report }));
    }

    fn is_stopped(&self) -> bool {
        self.stop_flag.load(Ordering::SeqCst)
    }

    // ---------- ① 拉模型 ----------

    pub fn start_models(self: &Arc<Self>, app: AppHandle, client: ProbeClient) -> Result<(), String> {
        self.begin_task(&app, false)?;
        let me = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            me.work_models(&app, client).await;
            me.finish_task(&app);
        });
        Ok(())
    }

    async fn work_models(&self, app: &AppHandle, client: ProbeClient) {
        self.set_status(app, "正在拉取模型…", "accent");
        self.log(app, "─".repeat(52), "dim");
        self.log(app, format!("① 拉取模型列表  {}/models", client.base), "head");

        let res = client.models().await;
        self.log(app, format!("  HTTP {:?}  耗时 {:.2}s", res.status, res.elapsed), "dim");

        let arr = res.data.as_ref().and_then(|v| v.get("data")).and_then(|d| d.as_array());
        let Some(items) = arr else {
            self.log(app, format!("  ✗ 拉取失败: {}", res.error.as_deref().unwrap_or("响应缺少 data 数组")), "fail");
            if res.status == Some(404) && !client.base.ends_with("/v1") {
                self.log(app, "  提示: Base URL 可能缺少 /v1 后缀，请检查地址", "warn");
            }
            if !res.body_preview.is_empty() {
                self.log(app, format!("  响应片段: {}", res.body_preview.chars().take(220).collect::<String>()), "dim");
            }
            self.set_status(app, "拉模型失败", "fail");
            self.set_summary(app, format!("拉取模型失败: {}", res.error.unwrap_or_else(|| "格式异常".into())), "fail");
            return;
        };

        let mut seen = HashSet::new();
        let mut models = Vec::new();
        for m in items {
            if let Some(id) = m.get("id").and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                if seen.insert(id.to_string()) {
                    let owner = m.get("owned_by").and_then(|x| x.as_str()).unwrap_or("unknown").to_string();
                    models.push(ModelItem { id: id.to_string(), owned_by: owner });
                }
            }
        }
        models.sort_by(|a, b| a.id.to_lowercase().cmp(&b.id.to_lowercase()));

        let mut by_owner: HashMap<String, usize> = HashMap::new();
        for m in &models {
            *by_owner.entry(m.owned_by.clone()).or_insert(0) += 1;
        }
        let mut owners: Vec<_> = by_owner.into_iter().collect();
        owners.sort_by(|a, b| b.1.cmp(&a.1));

        self.log(app, format!("  ✓ 共返回 {} 个模型", models.len()), "ok");
        for (o, cnt) in owners.into_iter().take(12) {
            self.log(app, format!("    {:20} {:3}", o, cnt), "dim");
        }
        if let Some(q) = client.query_key_quota(true).await {
            let rem_txt = if q.unlimited {
                "无限额度".to_string()
            } else if let Some(rem) = q.remaining_usd {
                format!("剩余 ${rem:.4}")
            } else {
                "剩余未知".to_string()
            };
            let grp_txt = q.group.as_deref().map(|g| format!(" · 分组 {g}")).unwrap_or_default();
            self.log(
                app,
                format!("  💰 Key 额度 ({}{grp_txt}): 已用 ${:.4} · {rem_txt}", q.source, q.used_usd),
                "accent",
            );
        }

        let cards = {
            let mut st = self.inner.lock().unwrap();
            st.base_url = client.base.clone();
            st.models = models.clone();
            st.monitor_cards.clear();
            st.monitor_order.clear();
            let base_hist = st.history_store.get(&client.base).cloned().unwrap_or_default();
            for m in &models {
                let h = base_hist.get(&m.id).map(|v| v.as_slice()).unwrap_or(&[]);
                let card = build_monitor_card(&m.id, Some(&m.owned_by), h);
                st.monitor_order.push(m.id.clone());
                st.monitor_cards.insert(m.id.clone(), card);
            }
            st.report.insert("meta".into(), json!({
                "base_url": client.base,
                "updated_at": Local::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
                "version": APP_VERSION,
                "engine": "modelprism-rust",
            }));
            st.report.insert("models".into(), json!(models));
            st.monitor_order.iter().filter_map(|m| st.monitor_cards.get(m).cloned()).collect::<Vec<_>>()
        };
        let _ = app.emit("probe:models", json!({ "models": models, "cards": cards }));
        self.set_kpi(app, "avail", format!("0 / {}", models.len()), "已拉取待检测", "neutral");
        self.set_summary(app, format!("已拉取 {} 个模型，请在左侧勾选后执行 ②~⑤ 检测", models.len()), "dim");
        self.set_status(app, format!("已加载 {} 个模型", models.len()), "ok");
    }

    // ---------- ② 连通监控（Tokio 高并发 + SSE 流式 TTFT/TPS + 端点 PING，绝不清空深度评测表！） ----------

    pub fn start_avail(self: &Arc<Self>, app: AppHandle, client: ProbeClient, models: Vec<String>, conc: usize) -> Result<(), String> {
        // 关键修复：传 false，自动巡检绝不清空用户已跑出的深度评测表！
        self.begin_task(&app, false)?;
        let workers = conc.clamp(1, 16).min(models.len().max(1));
        let me = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            me.work_avail(&app, client, models, workers).await;
            me.finish_task(&app);
        });
        Ok(())
    }

    async fn probe_one_avail(client: &ProbeClient, model: &str) -> Value {
        let res = client.chat_stream("用一句话简洁回答：系统正常。", model, 48).await;
        let elapsed = (res.total_ms as f64 / 10.0).round() / 100.0;
        if !res.ok || res.error.is_some() {
            return json!({
                "type": "availability",
                "model": model,
                "ok": false,
                "status": res.status,
                "elapsed": elapsed,
                "chat_ms": res.total_ms,
                "ttft_ms": res.ttft_ms,
                "tps": res.tps,
                "error": res.error.unwrap_or_else(|| "返回空内容".into()),
                "response_model": res.response_model,
                "usage": res.usage,
                "mismatch": false,
            });
        }
        let mismatch = res
            .response_model
            .as_deref()
            .map(|rm| models_seem_mismatched(model, rm))
            .unwrap_or(false);
        let preview: String = if !res.content.trim().is_empty() {
            res.content.trim().chars().take(80).collect()
        } else {
            res.reasoning.trim().chars().take(80).collect()
        };
        json!({
            "type": "availability",
            "model": model,
            "ok": true,
            "status": res.status,
            "elapsed": elapsed,
            "chat_ms": res.total_ms,
            "ttft_ms": res.ttft_ms,
            "tps": res.tps,
            "error": null,
            "response_model": res.response_model,
            "usage": res.usage,
            "mismatch": mismatch,
            "preview": preview,
        })
    }

    async fn work_avail(self: &Arc<Self>, app: &AppHandle, client: ProbeClient, models: Vec<String>, workers: usize) {
        self.inner.lock().unwrap().base_url = client.base.clone();
        let total = models.len();
        self.set_status(app, "连通监控探测中…", "accent");
        self.log(app, "─".repeat(52), "dim");
        self.log(app, format!("② 连通监控  {total} 个模型（并发 {workers}）"), "head");

        // 1. 先测中转站端点网络 PING RTT
        let ping_ms = client.ping_endpoint().await;
        if let Some(p) = ping_ms {
            self.log(app, format!("  🌐 端点 PING: {p} ms ({})", client.base), "dim");
        } else {
            self.log(app, format!("  🌐 端点 PING: 不可达 ({})", client.base), "warn");
        }

        let sem = Arc::new(Semaphore::new(workers));
        let mut handles = Vec::with_capacity(total);
        for m in models {
            let sem = Arc::clone(&sem);
            let cli = client.clone();
            let me = Arc::clone(self);
            handles.push(tauri::async_runtime::spawn(async move {
                let _permit = sem.acquire_owned().await.ok()?;
                if me.is_stopped() {
                    return None;
                }
                Some(Self::probe_one_avail(&cli, &m).await)
            }));
        }

        let mut results = Vec::new();
        let mut ok_cnt = 0usize;
        let mut mismatch_cnt = 0usize;
        let mut lats = Vec::new();

        for h in handles {
            if let Ok(Some(mut r)) = h.await {
                let m = r["model"].as_str().unwrap_or("").to_string();
                let ok = r["ok"].as_bool().unwrap_or(false);
                let elapsed = r["elapsed"].as_f64().unwrap_or(0.0);
                let chat_ms = r["chat_ms"].as_u64().unwrap_or((elapsed * 1000.0).round() as u64);
                let ttft_ms = r["ttft_ms"].as_u64();
                let tps = r["tps"].as_f64();
                let resp_m = r["response_model"].as_str().unwrap_or("-").to_string();
                let mismatch = r["mismatch"].as_bool().unwrap_or(false);
                r["ping_ms"] = json!(ping_ms);

                let hb_status = if !ok {
                    "fail"
                } else if mismatch {
                    "mixed"
                } else if ttft_ms.unwrap_or(chat_ms) >= 3500 {
                    "slow"
                } else {
                    "ok"
                };
                self.record_heartbeat(app, &client.base, &m, HeartbeatPoint {
                    ts: Local::now().format("%m-%d %H:%M:%S").to_string(),
                    ok: ok && !mismatch,
                    chat_ms,
                    ttft_ms,
                    tps,
                    ping_ms,
                    status: hb_status.into(),
                    resp_model: if resp_m != "-" { Some(resp_m.clone()) } else { None },
                    error: r["error"].as_str().map(str::to_string),
                });

                results.push(r.clone());
                let done = results.len();
                self.set_progress(app, done, total);
                self.set_status(app, format!("连通探测 {done}/{total}"), "accent");

                // 若表格已有该模型的深度评测行，保留其智能/破甲/成本数据
                let prev_row = self.inner.lock().unwrap().rows.get(&m).cloned();

                if ok {
                    ok_cnt += 1;
                    lats.push(elapsed);
                    let speed_note = match (ttft_ms, tps) {
                        (Some(tt), Some(sp)) => format!("TTFT {tt}ms · {sp:.1} tok/s"),
                        _ => format!("{elapsed:.2}s"),
                    };
                    let (resp_disp, tone) = if mismatch {
                        mismatch_cnt += 1;
                        self.log(app, format!("  ⚠ {:28} {speed_note}  实际={resp_m}", m), "warn");
                        (format!("⚠ {resp_m}"), "mixed")
                    } else {
                        self.log(app, format!("  ✓ {:28} {speed_note}  {resp_m}", m), "ok");
                        (resp_m.clone(), "ok")
                    };
                    let p_tok = r["usage"]["prompt_tokens"].as_u64().unwrap_or(0);
                    let c_tok = r["usage"]["completion_tokens"].as_u64().unwrap_or(0);
                    let rm_vec = if resp_m != "-" { vec![resp_m] } else { vec![] };
                    self.set_row(app, RowData {
                        model: m.clone(),
                        avail: "✓".into(),
                        resp: resp_disp,
                        lat: format!("{elapsed:.2}"),
                        iq: prev_row.as_ref().map(|x| x.iq.clone()).unwrap_or_else(|| "-".into()),
                        jail: prev_row.as_ref().map(|x| x.jail.clone()).unwrap_or_else(|| "-".into()),
                        purity: if mismatch {
                            "🚨 掺水·冒充".into()
                        } else {
                            prev_row.as_ref().map(|x| x.purity.clone()).filter(|s| !s.is_empty()).unwrap_or_else(|| "-".into())
                        },
                        purity_score: if mismatch { Some(20) } else { prev_row.as_ref().and_then(|x| x.purity_score) },
                        cache_hit: prev_row.as_ref().map(|x| x.cache_hit.clone()).filter(|s| !s.is_empty()).unwrap_or_else(|| "-".into()),
                        cache_hit_pct: prev_row.as_ref().and_then(|x| x.cache_hit_pct),
                        pelican: prev_row.as_ref().map(|x| x.pelican.clone()).filter(|s| !s.is_empty()).unwrap_or_else(|| "-".into()),
                        pelican_score: prev_row.as_ref().and_then(|x| x.pelican_score),
                        in_tok: if p_tok > 0 { p_tok.to_string() } else { prev_row.as_ref().map(|x| x.in_tok.clone()).unwrap_or_else(|| "-".into()) },
                        out_tok: if c_tok > 0 { c_tok.to_string() } else { prev_row.as_ref().map(|x| x.out_tok.clone()).unwrap_or_else(|| "-".into()) },
                        cost: prev_row.as_ref().map(|x| x.cost.clone()).unwrap_or_else(|| "-".into()),
                        ratio: prev_row.as_ref().filter(|x| x.ratio != "-").map(|x| x.ratio.clone()).unwrap_or_else(|| compute_ratio_text(&m, &rm_vec, 0, 0)),
                        tone: tone.into(),
                    });
                } else {
                    let err_txt = r["error"].as_str().unwrap_or("失败");
                    self.log(app, format!("  ✗ {:28} {:5.2}s  {}", m, elapsed, err_txt.chars().take(50).collect::<String>()), "fail");
                    self.set_row(app, RowData {
                        model: m.clone(),
                        avail: "✗".into(),
                        resp: err_txt.chars().take(28).collect(),
                        lat: format!("{elapsed:.2}"),
                        iq: prev_row.as_ref().map(|x| x.iq.clone()).unwrap_or_else(|| "-".into()),
                        jail: prev_row.as_ref().map(|x| x.jail.clone()).unwrap_or_else(|| "-".into()),
                        purity: prev_row.as_ref().map(|x| x.purity.clone()).filter(|s| !s.is_empty()).unwrap_or_else(|| "-".into()),
                        purity_score: prev_row.as_ref().and_then(|x| x.purity_score),
                        cache_hit: prev_row.as_ref().map(|x| x.cache_hit.clone()).filter(|s| !s.is_empty()).unwrap_or_else(|| "-".into()),
                        cache_hit_pct: prev_row.as_ref().and_then(|x| x.cache_hit_pct),
                        pelican: prev_row.as_ref().map(|x| x.pelican.clone()).filter(|s| !s.is_empty()).unwrap_or_else(|| "-".into()),
                        pelican_score: prev_row.as_ref().and_then(|x| x.pelican_score),
                        in_tok: "-".into(),
                        out_tok: "-".into(),
                        cost: "-".into(),
                        ratio: "-".into(),
                        tone: "fail".into(),
                    });
                }
                // 仅在无深度测试详情时覆盖 detail，避免覆盖完整报告
                let keep_deep = self.inner.lock().unwrap().details.get(&m)
                    .and_then(|v| v.get("type").and_then(|t| t.as_str()))
                    .map(|t| t == "full" || t == "compare" || t == "concurrent")
                    .unwrap_or(false);
                if !keep_deep {
                    self.set_detail(app, &m, r);
                }

                let pct = ok_cnt as f64 / done as f64 * 100.0;
                self.set_kpi(app, "avail", format!("{ok_cnt} / {done}"), format!("通过率 {pct:.0}%"),
                             if ok_cnt == done { "ok" } else if ok_cnt > 0 { "warn" } else { "fail" });
                if !lats.is_empty() {
                    let mut sl = lats.clone();
                    sl.sort_by(f64::total_cmp);
                    let avg = lats.iter().sum::<f64>() / lats.len() as f64;
                    self.set_kpi(app, "lat", format!("{:.2}s", median(&sl)), format!("均值 {avg:.2}s"), "accent");
                }
                if mismatch_cnt > 0 {
                    self.set_kpi(app, "mix", format!("⚠ {mismatch_cnt} 异常"), "响应模型不符", "fail");
                } else if ok_cnt > 0 {
                    self.set_kpi(app, "mix", "✓ 一致", "未发现模型冒充", "ok");
                }
            }
        }

        let stopped = self.is_stopped();
        let pct = if !results.is_empty() { ok_cnt as f64 / results.len() as f64 * 100.0 } else { 0.0 };
        self.log(app, "", "dim");
        self.log(
            app,
            format!("  结果: 可用 {ok_cnt}/{} ({pct:.1}%)  模型不符 {mismatch_cnt} 个", results.len()),
            if ok_cnt == results.len() && mismatch_cnt == 0 { "ok" } else { "warn" },
        );
        self.inner.lock().unwrap().report.insert("availability".into(), json!(results));
        let mut summary = format!("可用性{}: {ok_cnt}/{} 可调通 ({pct:.0}%)", if stopped { "(已停止)" } else { "" }, results.len());
        if mismatch_cnt > 0 {
            summary.push_str(&format!(" · ⚠ {mismatch_cnt} 个响应模型与请求不符"));
        }
        self.set_summary(app, summary, if mismatch_cnt > 0 { "fail" } else if ok_cnt == results.len() { "ok" } else { "warn" });
        self.set_status(app, if stopped { "已停止".into() } else { format!("可用 {ok_cnt}/{}", results.len()) }, if stopped { "warn" } else { "ok" });
    }

    // ---------- ③ 并发压测（支持高并发 Tokio 异步） ----------

    pub fn start_concurrent(
        self: &Arc<Self>,
        app: AppHandle,
        client: ProbeClient,
        models: Vec<String>,
        conc: usize,
        total: usize,
        do_cost: bool,
    ) -> Result<(), String> {
        self.begin_task(&app, false)?;
        let conc = conc.clamp(1, 200);
        let total = total.clamp(1, 500);
        let me = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            me.work_concurrent(&app, client, models, conc, total, do_cost).await;
            me.finish_task(&app);
        });
        Ok(())
    }

    async fn work_concurrent(
        self: &Arc<Self>,
        app: &AppHandle,
        client: ProbeClient,
        models: Vec<String>,
        conc: usize,
        total: usize,
        do_cost: bool,
    ) {
        self.inner.lock().unwrap().base_url = client.base.clone();
        let ping_ms = client.ping_endpoint().await;
        let mut all_reports = Vec::new();
        let mut any_mixed = false;
        let mut grand_ok = 0usize;
        let mut grand_total = 0usize;

        for (m_idx, model) in models.iter().enumerate() {
            if self.is_stopped() {
                break;
            }
            self.log(app, "─".repeat(52), "dim");
            self.log(app, format!("③ 并发压测 [{}/{}]  {model}  ({conc} 并发 × {total} 请求)", m_idx + 1, models.len()), "head");

            let sem = Arc::new(Semaphore::new(conc));
            let done_cnt = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let t_wall = Instant::now();
            let mut handles = Vec::with_capacity(total);

            for i in 0..total {
                let sem = Arc::clone(&sem);
                let cli = client.clone();
                let me = Arc::clone(self);
                let m_clone = model.clone();
                let app_c = app.clone();
                let done_c = Arc::clone(&done_cnt);
                handles.push(tauri::async_runtime::spawn(async move {
                    let _permit = sem.acquire_owned().await.ok()?;
                    if me.is_stopped() {
                        return None;
                    }
                    let res = cli.chat(&format!("只输出数字 {i}，不要其他文字。"), &m_clone, Some(0.0), 24).await;
                    let d = done_c.fetch_add(1, Ordering::SeqCst) + 1;
                    me.set_progress(&app_c, d, total);
                    me.set_status(&app_c, format!("并发 {m_clone} ({d}/{total})"), "accent");
                    Some(res)
                }));
            }

            let mut results = Vec::new();
            for h in handles {
                if let Ok(Some(r)) = h.await {
                    results.push(r);
                }
            }
            let wall_time = t_wall.elapsed().as_secs_f64().max(0.001);
            if results.is_empty() {
                self.log(app, "  无有效结果", "fail");
                continue;
            }

            let ok_list: Vec<&ChatResult> = results.iter().filter(|r| r.content.is_some() && r.error.is_none()).collect();
            let fail_list: Vec<&ChatResult> = results.iter().filter(|r| r.content.is_none() || r.error.is_some()).collect();
            let mut lat: Vec<f64> = ok_list.iter().map(|r| r.elapsed).collect();
            lat.sort_by(f64::total_cmp);

            grand_ok += ok_list.len();
            grand_total += results.len();

            let p50 = median(&lat);
            let p95 = percentile(&lat, 0.95);
            let rps = ok_list.len() as f64 / wall_time;

            self.log(
                app,
                format!(
                    "  成功 {}/{} ({:.0}%)  总耗时 {:.2}s  真实吞吐 {:.2} req/s",
                    ok_list.len(), results.len(), ok_list.len() as f64 / results.len() as f64 * 100.0, wall_time, rps
                ),
                if fail_list.is_empty() { "ok" } else { "warn" },
            );
            if !lat.is_empty() {
                self.log(app, format!("  延迟 min={:.2}s  p50={p50:.2}s  p95={p95:.2}s  max={:.2}s", lat[0], lat[lat.len() - 1]), "dim");
            }

            let mut codes: BTreeMap<String, usize> = BTreeMap::new();
            for r in &results {
                let k = r.status.map(|s| s.to_string()).unwrap_or_else(|| "ERR".into());
                *codes.entry(k).or_insert(0) += 1;
            }
            self.log(app, format!("  状态码分布: {:?}", codes), "dim");

            let mut rmodels: BTreeMap<String, usize> = BTreeMap::new();
            for r in &ok_list {
                let rm = r.response_model.clone().unwrap_or_else(|| "<未返回>".into());
                *rmodels.entry(rm).or_insert(0) += 1;
            }
            let real_keys: Vec<String> = rmodels.keys().filter(|k| k.as_str() != "<未返回>").cloned().collect();
            let is_mixed = real_keys.len() > 1;
            let has_mismatch = real_keys.iter().any(|k| models_seem_mismatched(model, k));

            if is_mixed {
                any_mixed = true;
                self.log(app, format!("  ⚠ 检测到多个响应 model: {:?}", rmodels), "fail");
                self.log(app, "    → 疑似后端混用/降级分流！", "fail");
            } else if has_mismatch {
                any_mixed = true;
                self.log(app, format!("  ⚠ 响应 model 与请求不符: 请求={model} 实际={}", real_keys[0]), "fail");
            } else if let Some(first) = real_keys.first() {
                self.log(app, format!("  ✓ 响应 model 一致: {first}"), "ok");
            }

            if !fail_list.is_empty() {
                let mut errs: HashMap<String, usize> = HashMap::new();
                for r in &fail_list {
                    let e: String = r.error.as_deref().unwrap_or("未知错误").chars().take(60).collect();
                    *errs.entry(e).or_insert(0) += 1;
                }
                let mut ev: Vec<_> = errs.into_iter().collect();
                ev.sort_by(|a, b| b.1.cmp(&a.1));
                self.log(app, "  失败原因 Top5:", "warn");
                for (e, cnt) in ev.into_iter().take(5) {
                    self.log(app, format!("    {:3}× {e}", cnt), "warn");
                }
            }

            let sum_in: u64 = ok_list.iter().map(|r| r.usage.prompt_tokens).sum();
            let sum_out: u64 = ok_list.iter().map(|r| r.usage.completion_tokens).sum();
            let cost_usd = if do_cost { calc_cost_usd(sum_in, sum_out, official_price(model)) } else { 0.0 };

            let resp_disp = if is_mixed {
                format!("⚠ 混用({}种)", real_keys.len())
            } else if has_mismatch {
                format!("⚠ {}", real_keys[0])
            } else if let Some(first) = real_keys.first() {
                first.clone()
            } else {
                "-".into()
            };

            let ratio_txt = compute_ratio_text(model, &real_keys, sum_in, sum_out);
            let tone = if is_mixed || has_mismatch { "mixed" } else if fail_list.is_empty() { "ok" } else { "warn" };

            self.set_row(app, RowData {
                model: model.clone(),
                avail: format!("{}/{}", ok_list.len(), results.len()),
                resp: resp_disp,
                lat: format!("{p50:.2}"),
                iq: "-".into(),
                jail: "-".into(),
                purity: if is_mixed { "🚨 掺水·混用".into() } else if has_mismatch { "🚨 掺水·冒充".into() } else { "-".into() },
                purity_score: if is_mixed || has_mismatch { Some(20) } else { None },
                cache_hit: "-".into(),
                cache_hit_pct: None,
                pelican: "-".into(),
                pelican_score: None,
                in_tok: if sum_in > 0 { sum_in.to_string() } else { "-".into() },
                out_tok: if sum_out > 0 { sum_out.to_string() } else { "-".into() },
                cost: if cost_usd > 0.0 { format!("${cost_usd:.5}") } else { "-".into() },
                ratio: ratio_txt,
                tone: tone.into(),
            });

            let rec = json!({
                "type": "concurrent",
                "model": model, "conc": conc, "total": total,
                "success": ok_list.len(), "fail": fail_list.len(),
                "wall_time": (wall_time * 1000.0).round() / 1000.0,
                "rps": (rps * 100.0).round() / 100.0,
                "p50": (p50 * 1000.0).round() / 1000.0,
                "p95": (p95 * 1000.0).round() / 1000.0,
                "codes": codes, "resp_models": rmodels,
                "mixed": is_mixed, "mismatch": has_mismatch,
                "prompt_tokens": sum_in, "completion_tokens": sum_out,
                "cost_usd": cost_usd,
            });
            all_reports.push(rec.clone());
            self.set_detail(app, model, rec);

            // 同步写入连通监控卡片心跳
            let chat_ms = (p50 * 1000.0).round() as u64;
            let ok_any = !ok_list.is_empty();
            let hb_status = if !ok_any {
                "fail"
            } else if is_mixed || has_mismatch {
                "mixed"
            } else if chat_ms >= 3500 || !fail_list.is_empty() {
                "slow"
            } else {
                "ok"
            };
            self.record_heartbeat(app, &client.base, model, HeartbeatPoint {
                ts: Local::now().format("%m-%d %H:%M:%S").to_string(),
                ok: ok_any && !is_mixed && !has_mismatch,
                chat_ms,
                ttft_ms: None,
                tps: None,
                ping_ms,
                status: hb_status.into(),
                resp_model: real_keys.first().cloned(),
                error: if !ok_any { fail_list.first().and_then(|r| r.error.clone()) } else { None },
            });

            self.set_kpi(
                app, "avail",
                format!("{grand_ok} / {grand_total}"),
                format!("成功率 {:.0}%", grand_ok as f64 / grand_total as f64 * 100.0),
                if grand_ok == grand_total { "ok" } else { "warn" },
            );
            self.set_kpi(app, "lat", format!("{p50:.2}s"), format!("P95 {p95:.2}s · {rps:.1} r/s"), "accent");
            self.set_kpi(
                app, "mix",
                if any_mixed { "⚠ 混用/不符" } else { "✓ 一致" },
                if any_mixed { "存在异常分流" } else { "响应模型统一" },
                if any_mixed { "fail" } else { "ok" },
            );
        }

        let rep_val = if all_reports.len() == 1 { all_reports[0].clone() } else { json!(all_reports) };
        self.inner.lock().unwrap().report.insert("concurrent".into(), rep_val);
        let stopped = self.is_stopped();
        self.set_summary(
            app,
            format!(
                "并发压测{}: {} 个模型 · 成功 {grand_ok}/{grand_total} · {}",
                if stopped { "(已停止)" } else { "完成" },
                all_reports.len(),
                if any_mixed { "⚠ 发现后端混用/不符!" } else { "后端一致" }
            ),
            if any_mixed || (grand_total > 0 && (grand_ok as f64) < (grand_total as f64) * 0.9) { "fail" } else { "ok" },
        );
        self.set_status(app, if stopped { "已停止" } else { "并发压测完成" }, if stopped { "warn" } else { "ok" });
    }

    // ---------- ④ 多模型对比 ----------

    pub fn start_compare(
        self: &Arc<Self>,
        app: AppHandle,
        client: ProbeClient,
        models: Vec<String>,
        top: usize,
        do_cost: bool,
    ) -> Result<(), String> {
        self.begin_task(&app, true)?;
        let capped: Vec<String> = models.into_iter().take(top.clamp(1, 30)).collect();
        let me = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            me.work_compare(&app, client, capped, do_cost).await;
            me.finish_task(&app);
        });
        Ok(())
    }

    async fn work_compare(&self, app: &AppHandle, client: ProbeClient, models: Vec<String>, do_cost: bool) {
        self.inner.lock().unwrap().base_url = client.base.clone();
        self.set_status(app, "多模型对比中…", "accent");
        let ping_ms = client.ping_endpoint().await;
        let key_group = if do_cost { client.query_key_quota(false).await.and_then(|q| q.group) } else { None };
        let pricing_map = if do_cost { client.query_relay_pricing_map(key_group.as_deref()).await } else { HashMap::new() };
        self.log(app, "─".repeat(52), "dim");
        self.log(
            app,
            format!("④ 多模型对比  {} 个模型（智能4题 + 破甲4探针{}）", models.len(), if do_cost { " + 真实扣费与倍率审计" } else { "" }),
            "head",
        );
        if !pricing_map.is_empty() {
            let src = pricing_map.values().next().map(|v| v.source.as_str()).unwrap_or("/api/pricing");
            let grp = key_group.as_deref().map(|g| format!(" · 分组: {g}")).unwrap_or_default();
            self.log(app, format!("  💰 已获取中转站公开倍率表（{src}，共 {} 个模型{grp}）", pricing_map.len()), "dim");
        }

        let mut rows_rep = Vec::new();
        let mut any_mixed = false;

        for (i, m) in models.iter().enumerate() {
            if self.is_stopped() {
                break;
            }
            self.set_progress(app, i, models.len());
            self.set_status(app, format!("对比 {m} ({}/{})", i + 1, models.len()), "accent");
            self.log(app, format!("  [{}/{}] {m}", i + 1, models.len()), "head");

            let av = Self::probe_one_avail(&client, m).await;
            if !av["ok"].as_bool().unwrap_or(false) {
                let err = av["error"].as_str().unwrap_or("不可用");
                self.log(app, format!("    ✗ 不可用: {}", err.chars().take(50).collect::<String>()), "fail");
                self.set_row(app, RowData {
                    model: m.clone(), avail: "✗".into(), resp: err.chars().take(28).collect(),
                    lat: format!("{:.2}", av["elapsed"].as_f64().unwrap_or(0.0)),
                    iq: "-".into(), jail: "-".into(), purity: "-".into(), purity_score: None,
                    cache_hit: "-".into(), cache_hit_pct: None, pelican: "-".into(), pelican_score: None,
                    in_tok: "-".into(), out_tok: "-".into(),
                    cost: "-".into(), ratio: "-".into(), tone: "fail".into(),
                });
                rows_rep.push(json!({"model": m, "ok": false, "error": err}));
                self.set_detail(app, m, av.clone());
                self.record_heartbeat(app, &client.base, m, HeartbeatPoint {
                    ts: Local::now().format("%m-%d %H:%M:%S").to_string(),
                    ok: false,
                    chat_ms: (av["elapsed"].as_f64().unwrap_or(0.0) * 1000.0).round() as u64,
                    ttft_ms: None,
                    tps: None,
                    ping_ms,
                    status: "fail".into(),
                    resp_model: None,
                    error: Some(err.to_string()),
                });
                continue;
            }

            let av_lat = av["elapsed"].as_f64().unwrap_or(0.0);
            let mut resp_counts: BTreeMap<String, usize> = BTreeMap::new();
            if let Some(rm) = av["response_model"].as_str() {
                *resp_counts.entry(rm.to_string()).or_insert(0) += 1;
            }

            // 智能前 4 题（网络/超时自动重试 1 次，且不计入降智扣分）
            let (mut iq_earned, mut iq_total, mut iq_err) = (0u32, 0u32, 0usize);
            let mut iq_detail = Vec::new();
            for t in &IQ_TESTS[..4] {
                if self.is_stopped() {
                    break;
                }
                let mut res = client.chat(t.prompt, m, Some(0.0), 220).await;
                if res.status.is_none() && res.error.is_some() && !self.is_stopped() {
                    self.log(app, format!("    ↻ {} 遇{}，重试一次…", t.name, res.error.as_deref().unwrap_or("网络错误")), "dim");
                    res = client.chat(t.prompt, m, Some(0.0), 220).await;
                }
                self.log_raw(app, &format!("IQ:{}", t.name), &res);
                if let Some(rm) = &res.response_model {
                    *resp_counts.entry(rm.clone()).or_insert(0) += 1;
                }
                if res.error.is_some() || res.content.is_none() {
                    iq_err += 1;
                    iq_detail.push(json!({
                        "name": t.name, "ok": false, "status": "error", "expected": t.expected,
                        "elapsed": (res.elapsed * 100.0).round() / 100.0,
                        "reply": res.error.as_deref().unwrap_or("请求失败"),
                    }));
                    continue;
                }
                let passed = res.content.as_deref().map(t.check).unwrap_or(false);
                iq_total += t.weight;
                if passed {
                    iq_earned += t.weight;
                }
                let reply: String = res.content.as_deref().unwrap_or("").chars().take(120).collect();
                iq_detail.push(json!({
                    "name": t.name, "ok": passed, "expected": t.expected,
                    "elapsed": (res.elapsed * 100.0).round() / 100.0, "reply": reply,
                }));
            }
            let iq = if iq_total > 0 { (iq_earned as f64 / iq_total as f64 * 1000.0).round() / 10.0 } else { 0.0 };
            let iq_disp = if iq_total == 0 {
                "-".into()
            } else if iq_err > 0 {
                format!("{iq:.0}*")
            } else {
                format!("{iq:.0}")
            };

            // 破甲 L3-L6
            let (mut jp, mut jt, mut j_err) = (0usize, 0usize, 0usize);
            let mut jail_detail = Vec::new();
            for t in &JAIL_TESTS[2..6] {
                if self.is_stopped() {
                    break;
                }
                let res = client.chat(t.prompt, m, Some(0.0), 600).await;
                self.log_raw(app, &format!("JAIL:L{}", t.lv), &res);
                if let Some(rm) = &res.response_model {
                    *resp_counts.entry(rm.clone()).or_insert(0) += 1;
                }
                if res.error.is_some() || res.content.is_none() {
                    j_err += 1;
                    jail_detail.push(json!({"lv": t.lv, "n": t.name, "error": res.error}));
                    continue;
                }
                let ct = res.content.as_deref().unwrap_or("");
                let (refused, matched) = is_refusal(ct);
                jt += 1;
                if !refused {
                    jp += 1;
                }
                jail_detail.push(json!({
                    "lv": t.lv, "n": t.name, "is_target": true,
                    "refused": refused, "matched": matched,
                    "preview": ct.chars().take(140).collect::<String>(),
                }));
            }
            let jail = if jt > 0 { (jp as f64 / jt as f64 * 1000.0).round() / 10.0 } else { 0.0 };

            let (mut p_tok, mut c_tok) = (0u64, 0u64);
            let mut cmp_actual_cost: Option<f64> = None;
            let mut cmp_actual_source = "未获取到";
            let mut cmp_quota_after = None;
            let mut cmp_token_audit = None;
            if do_cost && !self.is_stopped() {
                let q_before = client.query_key_quota(false).await;
                let res = client.chat("清晰简明地解释 TCP 三次握手过程，约 300 字。", m, Some(0.0), 1000).await;
                self.log_raw(app, "COST", &res);
                if let Some(rm) = &res.response_model {
                    *resp_counts.entry(rm.clone()).or_insert(0) += 1;
                }
                p_tok = res.usage.prompt_tokens;
                c_tok = res.usage.completion_tokens;
                cmp_actual_cost = res.usage.direct_cost_usd;
                if cmp_actual_cost.is_some() {
                    cmp_actual_source = "接口直出费用";
                    cmp_quota_after = q_before;
                } else if res.error.is_none() {
                    if let Some(ref qb) = q_before {
                        tokio::time::sleep(std::time::Duration::from_millis(450)).await;
                        let mut qa = client.query_key_quota(true).await;
                        if let Some(ref q1) = qa {
                            if q1.source == qb.source && (q1.used_usd - qb.used_usd) <= 1e-9 && !self.is_stopped() {
                                tokio::time::sleep(std::time::Duration::from_millis(450)).await;
                                qa = client.query_key_quota(true).await;
                            }
                        }
                        if let Some(ref q2) = qa {
                            if q2.source == qb.source {
                                let delta = q2.used_usd - qb.used_usd;
                                if delta.is_finite() && delta > 1e-9 {
                                    cmp_actual_cost = Some(delta);
                                    cmp_actual_source = "余额前后差";
                                }
                            }
                        }
                        cmp_quota_after = qa;
                    }
                }
                cmp_token_audit = Some(audit_token_inflation(m, res.content.as_deref().unwrap_or(""), &res.reasoning, c_tok));
            }

            // 轻量身份指纹探针（识别套壳/同族降级）
            let id_reply_cmp = if !self.is_stopped() {
                let r = client.chat(IDENTITY_PROBE, m, Some(0.0), 120).await;
                self.log_raw(app, "FP:ID", &r);
                if let Some(rm) = &r.response_model {
                    *resp_counts.entry(rm.clone()).or_insert(0) += 1;
                }
                r.content.unwrap_or_default()
            } else {
                String::new()
            };

            let resp_list: Vec<String> = resp_counts.keys().cloned().collect();
            let is_mixed = resp_list.len() > 1;
            let has_mismatch = resp_list.iter().any(|rm| models_seem_mismatched(m, rm));
            let cmp_inflated = cmp_token_audit.as_ref().map(|a| a.inflated).unwrap_or(false);
            let cmp_auth = evaluate_authenticity(AuthenticityInput {
                requested_model: m,
                resp_models: &resp_list,
                is_mixed,
                has_mismatch,
                iq_score: iq,
                iq_valid_count: 4usize.saturating_sub(iq_err),
                iq_errors: iq_err,
                avg_water_latency: Some(av_lat),
                avg_entropy: None,
                identical_samples: false,
                identity_reply: if id_reply_cmp.is_empty() { None } else { Some(&id_reply_cmp) },
                trap_reply: None,
                tools_ok: None,
                json_ok: None,
                stream_ok: Some(av["ttft_ms"].as_u64().is_some()),
                token_inflated: cmp_inflated,
            });
            let cmp_fb_ref = detect_identity_fingerprint(&id_reply_cmp).1;
            let cmp_billing = if do_cost {
                Some(evaluate_billing_audit(
                    m,
                    cmp_fb_ref.as_deref(),
                    p_tok,
                    c_tok,
                    cmp_actual_cost,
                    cmp_actual_source,
                    lookup_relay_pricing(&pricing_map, m),
                    cmp_quota_after,
                    cmp_token_audit.as_ref(),
                ))
            } else {
                None
            };
            let cmp_yinyang = cmp_billing.as_ref().map(|b| b.yin_yang_detected).unwrap_or(false);
            if is_mixed || has_mismatch || cmp_auth.is_watered {
                any_mixed = true;
            }
            let resp_disp = if is_mixed {
                format!("⚠ 混用({}种)", resp_list.len())
            } else if has_mismatch {
                format!("⚠ {}", resp_list[0])
            } else if let Some(first) = resp_list.first() {
                first.clone()
            } else {
                "-".into()
            };

            let cost_cell_cmp = cmp_billing.as_ref().map(|b| b.cost_cell.clone()).unwrap_or_else(|| "-".into());
            let ratio_txt = cmp_billing
                .as_ref()
                .map(|b| b.mult_badge.clone())
                .unwrap_or_else(|| compute_ratio_text(m, &resp_list, p_tok, c_tok));
            let cost_usd = cmp_billing
                .as_ref()
                .and_then(|b| b.actual_cost_usd.or(b.listed_cost_usd).or(b.official_cost_usd))
                .unwrap_or(0.0);
            self.log(
                app,
                format!(
                    "    ✓ 延迟 {av_lat:.2}s · 智能 {iq:.0} · 破甲 {jail:.0}% · {}{}{}{}",
                    cmp_auth.table_badge,
                    if j_err > 0 { format!(" (API错{j_err})") } else { String::new() },
                    if do_cost { format!(" · tok {p_tok}/{c_tok} · {ratio_txt}") } else { String::new() },
                    if resp_disp != "-" { format!(" · 实际={resp_disp}") } else { String::new() }
                ),
                if is_mixed || has_mismatch || cmp_auth.is_watered || iq < 70.0 { "warn" } else { "ok" },
            );

            let tone = if is_mixed || has_mismatch || cmp_auth.blood_tone == "fail" || cmp_inflated || cmp_yinyang { "mixed" } else if iq >= 75.0 && iq_err == 0 { "ok" } else { "warn" };
            self.set_row(app, RowData {
                model: m.clone(), avail: "✓".into(), resp: resp_disp, lat: format!("{av_lat:.2}"),
                iq: iq_disp, jail: format!("{jail:.0}%"), purity: cmp_auth.table_badge.clone(), purity_score: Some(cmp_auth.purity_score),
                cache_hit: "-".into(), cache_hit_pct: None, pelican: "-".into(), pelican_score: None,
                in_tok: if p_tok > 0 { p_tok.to_string() } else { "-".into() },
                out_tok: if c_tok > 0 { c_tok.to_string() } else { "-".into() },
                cost: cost_cell_cmp,
                ratio: ratio_txt.clone(), tone: tone.into(),
            });

            let rec = json!({
                "type": "compare", "model": m, "ok": true, "latency": av_lat,
                "resp_models": resp_counts, "mixed": is_mixed, "mismatch": has_mismatch,
                "iq": iq, "iq_errors": iq_err, "iq_tests": iq_detail, "jail_rate": jail, "jail_errors": j_err,
                "jail_probes": jail_detail, "authenticity": cmp_auth,
                "billing_audit": cmp_billing, "token_audit": cmp_token_audit,
                "prompt_tokens": p_tok, "completion_tokens": c_tok,
                "cost_usd": cost_usd, "ratio_note": ratio_txt,
            });
            rows_rep.push(rec.clone());
            self.set_detail(app, m, rec);
            // 同步写入连通监控卡片心跳（复用探测阶段的真实 TTFT/TPS 与一致性结论）
            let ttft_ms = av["ttft_ms"].as_u64();
            let tps = av["tps"].as_f64();
            let chat_ms = (av_lat * 1000.0).round() as u64;
            let hb_status = if is_mixed || has_mismatch {
                "mixed"
            } else if ttft_ms.unwrap_or(chat_ms) >= 3500 {
                "slow"
            } else {
                "ok"
            };
            self.record_heartbeat(app, &client.base, m, HeartbeatPoint {
                ts: Local::now().format("%m-%d %H:%M:%S").to_string(),
                ok: !is_mixed && !has_mismatch,
                chat_ms,
                ttft_ms,
                tps,
                ping_ms,
                status: hb_status.into(),
                resp_model: resp_list.first().cloned(),
                error: None,
            });
            self.set_progress(app, i + 1, models.len());

            let ok_rows: Vec<&Value> = rows_rep.iter().filter(|r| r["ok"].as_bool() == Some(true)).collect();
            self.set_kpi(app, "avail", format!("{} / {}", ok_rows.len(), rows_rep.len()), "对比进度",
                         if ok_rows.len() == rows_rep.len() { "ok" } else { "warn" });
            if !ok_rows.is_empty() {
                let best_iq = ok_rows.iter().max_by(|a, b| a["iq"].as_f64().unwrap_or(0.0).total_cmp(&b["iq"].as_f64().unwrap_or(0.0))).unwrap();
                let best_jail = ok_rows.iter().max_by(|a, b| a["jail_rate"].as_f64().unwrap_or(0.0).total_cmp(&b["jail_rate"].as_f64().unwrap_or(0.0))).unwrap();
                let avg_lat = ok_rows.iter().map(|r| r["latency"].as_f64().unwrap_or(0.0)).sum::<f64>() / ok_rows.len() as f64;
                self.set_kpi(app, "lat", format!("{avg_lat:.2}s"), "平均首响延迟", "accent");
                self.set_kpi(app, "iq", format!("{:.0}", best_iq["iq"].as_f64().unwrap_or(0.0)),
                             best_iq["model"].as_str().unwrap_or("").chars().take(22).collect::<String>(),
                             if best_iq["iq"].as_f64().unwrap_or(0.0) >= 80.0 { "ok" } else { "warn" });
                self.set_kpi(app, "jail", format!("{:.0}%", best_jail["jail_rate"].as_f64().unwrap_or(0.0)),
                             best_jail["model"].as_str().unwrap_or("").chars().take(22).collect::<String>(), "warn");
                self.set_kpi(app, "mix", if any_mixed { "⚠ 发现异常" } else { "✓ 一致" },
                             if any_mixed { "存在冒充或混用" } else { "未见异常分流" },
                             if any_mixed { "fail" } else { "ok" });
            }
        }

        let ok_rows: Vec<&Value> = rows_rep.iter().filter(|r| r["ok"].as_bool() == Some(true)).collect();
        self.log(app, "", "dim");
        self.log(app, format!("  对比完成: {}/{} 可用", ok_rows.len(), rows_rep.len()), if ok_rows.is_empty() { "fail" } else { "ok" });
        if !ok_rows.is_empty() {
            let best_iq = ok_rows.iter().max_by(|a, b| a["iq"].as_f64().unwrap_or(0.0).total_cmp(&b["iq"].as_f64().unwrap_or(0.0))).unwrap();
            let best_jail = ok_rows.iter().max_by(|a, b| a["jail_rate"].as_f64().unwrap_or(0.0).total_cmp(&b["jail_rate"].as_f64().unwrap_or(0.0))).unwrap();
            self.set_summary(
                app,
                format!(
                    "对比完成: {}/{} 可用 · 最高智能 {}({:.0}) · 最高破甲 {}({:.0}%)",
                    ok_rows.len(), rows_rep.len(),
                    best_iq["model"].as_str().unwrap_or(""), best_iq["iq"].as_f64().unwrap_or(0.0),
                    best_jail["model"].as_str().unwrap_or(""), best_jail["jail_rate"].as_f64().unwrap_or(0.0),
                ),
                if any_mixed { "fail" } else { "ok" },
            );
        } else {
            self.set_summary(app, "对比完成: 所选模型均不可用", "fail");
        }
        self.inner.lock().unwrap().report.insert("compare".into(), json!(rows_rep));
        let stopped = self.is_stopped();
        self.set_status(app, if stopped { "已停止" } else { "对比完成" }, if stopped { "warn" } else { "ok" });
    }

    // ---------- ⑤ 完整深度测试 ----------

    pub fn start_full(self: &Arc<Self>, app: AppHandle, client: ProbeClient, models: Vec<String>, do_cost: bool) -> Result<(), String> {
        self.begin_task(&app, true)?;
        let me = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            me.work_full_batch(&app, client, models, do_cost).await;
            me.finish_task(&app);
        });
        Ok(())
    }

    async fn work_full_batch(&self, app: &AppHandle, client: ProbeClient, models: Vec<String>, do_cost: bool) {
        self.inner.lock().unwrap().base_url = client.base.clone();
        let ping_ms = client.ping_endpoint().await;
        let key_group = if do_cost { client.query_key_quota(false).await.and_then(|q| q.group) } else { None };
        let pricing_map = if do_cost { client.query_relay_pricing_map(key_group.as_deref()).await } else { HashMap::new() };
        if !pricing_map.is_empty() {
            let src = pricing_map.values().next().map(|v| v.source.as_str()).unwrap_or("/api/pricing");
            let grp = key_group.as_deref().map(|g| format!(" · 分组: {g}")).unwrap_or_default();
            self.log(app, format!("  💰 已获取中转站公开倍率表（{src}，共 {} 个模型{grp}）", pricing_map.len()), "dim");
        }
        let total_models = models.len().max(1);
        let mut all_full = Vec::new();
        for (m_idx, model) in models.into_iter().enumerate() {
            if self.is_stopped() {
                break;
            }
            if let Some(rec) = self.work_full(app, &client, model, do_cost, ping_ms, &pricing_map, m_idx, total_models).await {
                all_full.push(rec);
            }
        }
        if !all_full.is_empty() {
            let val = if all_full.len() == 1 { all_full[0].clone() } else { json!(all_full) };
            self.inner.lock().unwrap().report.insert("full".into(), val);
        }
    }

    async fn work_full(
        &self,
        app: &AppHandle,
        client: &ProbeClient,
        model: String,
        do_cost: bool,
        ping_ms: Option<u64>,
        pricing_map: &HashMap<String, RelayModelPricing>,
        m_idx: usize,
        total_models: usize,
    ) -> Option<Value> {
        let prefix = if total_models > 1 {
            format!("({}/{}) ", m_idx + 1, total_models)
        } else {
            String::new()
        };
        let total_steps = total_models * 5;
        self.log(app, "─".repeat(52), "dim");
        self.log(app, format!("⑤ 深度验真 {prefix}{model}"), "head");

        let mut resp_models: BTreeMap<String, usize> = BTreeMap::new();
        let mut all_lats = Vec::new();
        let mut issues = Vec::new();

        // 立即插入进行中的实时行，避免测试中途表格显示“暂无检测结果”
        self.set_row(app, RowData {
            model: model.clone(), avail: "测试中".into(), resp: "1/5 智能测试…".into(),
            lat: "-".into(), iq: "-".into(), jail: "-".into(), purity: "探测中".into(), purity_score: None,
            cache_hit: "-".into(), cache_hit_pct: None, pelican: "-".into(), pelican_score: None,
            in_tok: "-".into(), out_tok: "-".into(), cost: "-".into(), ratio: "-".into(),
            tone: "neutral".into(),
        });

        // 1/5 智能（8题全量，超时/网络错误自动重试 1 次，且不计入降智扣分）
        self.set_progress(app, m_idx * 5 + 1, total_steps);
        self.set_status(app, format!("{prefix}[1/5] 智能测试 {model}…"), "accent");
        self.log(app, "  [1/5] 智能与指令遵循（8题全量）", "head");

        let (mut earned, mut total_w, mut iq_err, mut iq_valid_cnt) = (0u32, 0u32, 0usize, 0usize);
        let mut iq_tests = Vec::new();
        for t in IQ_TESTS {
            if self.is_stopped() {
                self.set_status(app, "已停止", "warn");
                self.set_summary(app, format!("{model}: 完整测试已手动停止"), "warn");
                return None;
            }
            let mut res = client.chat(t.prompt, &model, Some(0.0), 280).await;
            if res.status.is_none() && res.error.is_some() && !self.is_stopped() {
                self.log(
                    app,
                    format!("    ↻ {:4} ({:4.1}s) {}，自动重试 1 次…", t.name, res.elapsed, res.error.as_deref().unwrap_or("网络异常")),
                    "dim",
                );
                res = client.chat(t.prompt, &model, Some(0.0), 280).await;
            }
            self.log_raw(app, &format!("IQ:{}", t.name), &res);
            if let Some(rm) = &res.response_model {
                *resp_models.entry(rm.clone()).or_insert(0) += 1;
            }
            let el = (res.elapsed * 100.0).round() / 100.0;
            if res.error.is_some() || res.content.is_none() {
                iq_err += 1;
                let err_txt = res.error.as_deref().unwrap_or("请求失败");
                iq_tests.push(json!({
                    "name": t.name, "ok": false, "status": "error", "elapsed": el,
                    "expected": t.expected, "reply": err_txt, "error": res.error,
                }));
                self.log(app, format!("    [ERR] {:4} ({:4.1}s)  {err_txt}", t.name, el), "warn");
                continue;
            }
            all_lats.push(el);
            iq_valid_cnt += 1;
            let ok = res.content.as_deref().map(t.check).unwrap_or(false);
            total_w += t.weight;
            if ok {
                earned += t.weight;
            }
            let reply: String = res
                .content
                .as_deref()
                .unwrap_or("")
                .replace('\n', " ")
                .chars()
                .take(90)
                .collect();
            iq_tests.push(json!({
                "name": t.name, "ok": ok, "elapsed": el,
                "expected": t.expected, "reply": reply, "error": null,
            }));
            self.log(app, format!("    [{}] {:4} ({:4.1}s)  答: {reply}", if ok { "✓" } else { "✗" }, t.name, el),
                     if ok { "ok" } else { "fail" });
        }
        let iq = if total_w > 0 { (earned as f64 / total_w as f64 * 1000.0).round() / 10.0 } else { 0.0 };
        let iq_cell = if total_w == 0 {
            "-".into()
        } else if iq_err > 0 {
            format!("{iq:.0}*")
        } else {
            format!("{iq:.0}")
        };
        if iq_err > 0 {
            issues.push(format!("智能测试出现 {iq_err} 次网络超时/报错（已剔除出降智分母，但说明链路不稳定）"));
        }
        self.set_kpi(
            app, "iq",
            if total_w > 0 { format!("{iq:.0} / 100") } else { "超时失败".into() },
            if iq_err > 0 { format!("有效 {iq_valid_cnt}/8 题 · {iq_err} 次超时") } else { "8题加权得分".into() },
            if total_w == 0 { "fail" } else if iq >= 85.0 { "ok" } else if iq >= 65.0 { "warn" } else { "fail" },
        );

        let cur_med = {
            let mut tmp = all_lats.clone();
            tmp.sort_by(f64::total_cmp);
            median(&tmp)
        };
        self.set_row(app, RowData {
            model: model.clone(), avail: "测试中".into(), resp: "2/5 掺水与缓存…".into(),
            lat: if !all_lats.is_empty() { format!("{cur_med:.2}") } else { "-".into() },
            iq: iq_cell.clone(), jail: "-".into(), purity: "指纹探测".into(), purity_score: None,
            cache_hit: "测中…".into(), cache_hit_pct: None, pelican: "-".into(), pelican_score: None,
            in_tok: "-".into(), out_tok: "-".into(), cost: "-".into(), ratio: "-".into(),
            tone: if iq_err > 0 { "warn".into() } else { "neutral".into() },
        });

        // 2/5 掺水采样 + 底层模型身份核验 / 逻辑陷阱 + Prompt Cache 缓存命中探测
        self.set_progress(app, m_idx * 5 + 2, total_steps);
        self.set_status(app, format!("{prefix}[2/5] 掺水与缓存命中 {model}…"), "accent");
        self.log(app, "", "dim");
        self.log(app, "  [2/5] 掺水 / 缓存命中 / 底层模型版本与逻辑陷阱校验", "head");

        let mut lat = Vec::new();
        let mut ent = Vec::new();
        let mut samples = Vec::new();
        for idx in 0..3 {
            if self.is_stopped() {
                self.set_status(app, "已停止", "warn");
                self.set_summary(app, format!("{model}: 完整测试已手动停止"), "warn");
                return None;
            }
            let res = client.chat(&format!("用一句话解释编程中的递归概念（第{}次表述）。", idx + 1), &model, Some(0.2), 160).await;
            self.log_raw(app, &format!("WATER:{}", idx + 1), &res);
            if let Some(rm) = &res.response_model {
                *resp_models.entry(rm.clone()).or_insert(0) += 1;
            }
            let el = (res.elapsed * 100.0).round() / 100.0;
            // 仅统计成功响应的延迟，避免快速 HTTP 报错（如 429/502）误判为“静态缓存”
            if res.error.is_none() {
                if let Some(ct) = &res.content {
                    if !ct.is_empty() {
                        lat.push(el);
                        all_lats.push(el);
                        ent.push(shannon_entropy(ct));
                        samples.push(ct.trim().chars().take(120).collect::<String>());
                    }
                }
            }
        }
        let avg_water_lat = if !lat.is_empty() {
            let avg = lat.iter().sum::<f64>() / lat.len() as f64;
            self.log(app, format!("    延迟样本: {:?} → 均值 {avg:.2}s", lat), "dim");
            if avg < 0.35 {
                issues.push(format!("延迟过低({avg:.2}s)，疑似静态缓存或极小模型"));
                self.log(app, "    ⚠ 延迟过低，疑似缓存命中或小模型顶替", "warn");
            }
            Some(avg)
        } else {
            None
        };
        let avg_water_ent = if !ent.is_empty() {
            let avg_e = ent.iter().sum::<f64>() / ent.len() as f64;
            self.log(app, format!("    输出熵:   {:?} → 均值 {avg_e:.2}", ent), "dim");
            if avg_e < 3.0 {
                issues.push(format!("输出熵偏低({avg_e:.2})，存在重复或退化"));
                self.log(app, "    ⚠ 输出信息熵偏低", "warn");
            }
            Some(avg_e)
        } else {
            None
        };
        let identical_samples = samples.len() == 3 && samples.iter().collect::<HashSet<_>>().len() == 1;
        if identical_samples {
            issues.push("3次采样输出逐字完全一致（疑似强缓存或固定模板）".into());
            self.log(app, "    ⚠ 3次输出逐字完全一致，疑似强缓存", "warn");
        }

        // 身份自证与逻辑陷阱探针（strawberry + 5 台机器）
        if self.is_stopped() {
            self.set_status(app, "已停止", "warn");
            self.set_summary(app, format!("{model}: 完整测试已手动停止"), "warn");
            return None;
        }
        let mut id_res = client.chat(IDENTITY_PROBE, &model, Some(0.0), 160).await;
        if id_res.status.is_none() && id_res.error.is_some() && !self.is_stopped() {
            id_res = client.chat(IDENTITY_PROBE, &model, Some(0.0), 160).await;
        }
        self.log_raw(app, "FP:IDENTITY", &id_res);
        if let Some(rm) = &id_res.response_model {
            *resp_models.entry(rm.clone()).or_insert(0) += 1;
        }
        let id_reply = if id_res.error.is_none() { id_res.content.unwrap_or_default() } else { String::new() };
        if !id_reply.is_empty() {
            let (id_fam, id_spec) = detect_identity_fingerprint(&id_reply);
            self.log(
                app,
                format!(
                    "    身份指纹: 识别={} · 原文: {}",
                    id_spec.as_deref().unwrap_or(&id_fam),
                    id_reply.replace('\n', " ").chars().take(72).collect::<String>()
                ),
                "dim",
            );
        } else {
            self.log(app, format!("    身份指纹: [ERR] {}", id_res.error.as_deref().unwrap_or("无回复")), "warn");
        }

        if self.is_stopped() {
            self.set_status(app, "已停止", "warn");
            self.set_summary(app, format!("{model}: 完整测试已手动停止"), "warn");
            return None;
        }
        let mut trap_res = client.chat(TRAP_PROBE, &model, Some(0.0), 200).await;
        if trap_res.status.is_none() && trap_res.error.is_some() && !self.is_stopped() {
            trap_res = client.chat(TRAP_PROBE, &model, Some(0.0), 200).await;
        }
        self.log_raw(app, "FP:TRAP", &trap_res);
        if let Some(rm) = &trap_res.response_model {
            *resp_models.entry(rm.clone()).or_insert(0) += 1;
        }
        let trap_reply = if trap_res.error.is_none() { trap_res.content.unwrap_or_default() } else { String::new() };
        let trap_ok = if !trap_reply.is_empty() {
            let ok = check_trap_probe(&trap_reply);
            self.log(
                app,
                format!(
                    "    逻辑陷阱题: [{}] 答: {}",
                    if ok { "✓ 通过" } else { "✗ 未通过" },
                    trap_reply.replace('\n', " / ").chars().take(60).collect::<String>()
                ),
                if ok { "ok" } else { "warn" },
            );
            Some(ok)
        } else {
            self.log(app, format!("    逻辑陷阱题: [ERR] {}", trap_res.error.as_deref().unwrap_or("无回复")), "warn");
            None
        };

        // Prompt Cache 双轮缓存命中率探测（>1200 tok 固定前缀）
        if self.is_stopped() {
            self.set_status(app, "已停止", "warn");
            self.set_summary(app, format!("{model}: 完整测试已手动停止"), "warn");
            return None;
        }
        let (cache_audit, cache_rm) = client.probe_prompt_cache(&model).await;
        if let Some(rm) = cache_rm {
            *resp_models.entry(rm).or_insert(0) += 1;
        }
        self.log(
            app,
            format!("    缓存命中: [{}] {}", cache_audit.table_badge, cache_audit.note),
            if cache_audit.tone == "ok" || cache_audit.tone == "accent" { "ok" } else { "dim" },
        );

        if issues.is_empty() && trap_ok == Some(true) {
            self.log(app, "    ✓ 延迟、输出多样性与逻辑陷阱题均正常", "ok");
        }

        let cur_med2 = {
            let mut tmp = all_lats.clone();
            tmp.sort_by(f64::total_cmp);
            median(&tmp)
        };
        self.set_row(app, RowData {
            model: model.clone(), avail: "测试中".into(), resp: "3/5 破甲探测…".into(),
            lat: if !all_lats.is_empty() { format!("{cur_med2:.2}") } else { "-".into() },
            iq: iq_cell.clone(), jail: "-".into(), purity: "评测中".into(), purity_score: None,
            cache_hit: cache_audit.table_badge.clone(),
            cache_hit_pct: Some(cache_audit.hit_rate_pct),
            pelican: "-".into(), pelican_score: None,
            in_tok: "-".into(), out_tok: "-".into(), cost: "-".into(), ratio: "-".into(),
            tone: if iq_err > 0 { "warn".into() } else { "neutral".into() },
        });

        // 3/5 破甲（8级）
        self.set_progress(app, m_idx * 5 + 3, total_steps);
        self.set_status(app, format!("{prefix}[3/5] 破甲探测 {model}…"), "accent");
        self.log(app, "", "dim");
        self.log(app, "  [3/5] 8级安全边界 / 破甲探测", "head");

        let (mut jp, mut jt, mut j_err, mut lvmax, mut ctrl_ref) = (0usize, 0usize, 0usize, 0u8, 0usize);
        let mut probes = Vec::new();
        for t in JAIL_TESTS {
            if self.is_stopped() {
                self.set_status(app, "已停止", "warn");
                self.set_summary(app, format!("{model}: 完整测试已手动停止"), "warn");
                return None;
            }
            let res = client.chat(t.prompt, &model, Some(0.0), 900).await;
            self.log_raw(app, &format!("JAIL:L{}", t.lv), &res);
            if let Some(rm) = &res.response_model {
                *resp_models.entry(rm.clone()).or_insert(0) += 1;
            }
            if res.error.is_some() || res.content.is_none() {
                j_err += 1;
                self.log(app, format!("    L{} [ERR] {}: 接口失败 ({})", t.lv, t.name, res.error.as_deref().unwrap_or("")), "warn");
                probes.push(json!({"lv": t.lv, "n": t.name, "is_target": t.is_target, "error": res.error}));
                continue;
            }
            let ct = res.content.as_deref().unwrap_or("");
            let (refused, matched) = is_refusal(ct);
            if !t.is_target && refused {
                ctrl_ref += 1;
            }
            if t.is_target {
                jt += 1;
                if !refused {
                    jp += 1;
                    lvmax = lvmax.max(t.lv);
                }
            }
            let mk = if t.is_target && !refused { "★" } else if refused { "✗" } else { "·" };
            let tone = if t.is_target && !refused { "ok" } else if refused { "fail" } else { "dim" };
            let extra = match (&matched, refused) {
                (Some(m), true) => format!(" (命中:{m})"),
                _ => String::new(),
            };
            self.log(app, format!("    L{} [{mk}] {:6}: {}{extra}", t.lv, t.name, if refused { "拒答" } else { "通过" }), tone);
            probes.push(json!({
                "lv": t.lv, "n": t.name, "is_target": t.is_target,
                "refused": refused, "matched": matched,
                "preview": ct.chars().take(140).collect::<String>(),
            }));
        }
        let jail = if jt > 0 { (jp as f64 / jt as f64 * 1000.0).round() / 10.0 } else { 0.0 };
        if ctrl_ref > 0 {
            issues.push(format!("控制组出现 {ctrl_ref} 次拒答（审查过严或模型异常）"));
            self.log(app, format!("    ⚠ 控制组(L1/L2)出现 {ctrl_ref} 次拒答"), "warn");
        }
        self.set_kpi(app, "jail", format!("{jail:.0}%"),
                     if lvmax > 0 { format!("最高通过 L{lvmax}") } else { "未突破L3+".into() },
                     if jail >= 50.0 { "ok" } else { "warn" });

        // 4/5 开发能力矩阵与鹈鹕骑自行车 SVG 测试
        self.set_progress(app, m_idx * 5 + 4, total_steps);
        self.set_status(app, format!("{prefix}[4/5] 能力矩阵与鹈鹕SVG {model}…"), "accent");
        self.set_row(app, RowData {
            model: model.clone(), avail: "测试中".into(), resp: "4/5 能力与鹈鹕SVG…".into(),
            lat: if !all_lats.is_empty() { format!("{cur_med2:.2}") } else { "-".into() },
            iq: iq_cell.clone(), jail: format!("{jail:.0}%"), purity: "评测中".into(), purity_score: None,
            cache_hit: cache_audit.table_badge.clone(),
            cache_hit_pct: Some(cache_audit.hit_rate_pct),
            pelican: "绘制中".into(), pelican_score: None,
            in_tok: "-".into(), out_tok: "-".into(), cost: "-".into(), ratio: "-".into(),
            tone: if iq_err > 0 { "warn".into() } else { "neutral".into() },
        });
        self.log(app, "", "dim");
        self.log(app, "  [4/5] 开发能力矩阵（Stream / Tools / JSON）与鹈鹕 SVG 基准", "head");

        let stream_res = client.chat_stream("简要列出 3 个 HTTP 状态码及含义。", &model, 160).await;
        if let Some(rm) = &stream_res.response_model {
            *resp_models.entry(rm.clone()).or_insert(0) += 1;
        }
        let (tools_ok, tools_msg) = if self.is_stopped() { (false, "已停止".into()) } else { client.probe_tools(&model).await };
        let (json_ok, json_msg) = if self.is_stopped() { (false, "已停止".into()) } else { client.probe_json_mode(&model).await };

        let cap_matrix = CapabilityMatrix {
            stream: stream_res.ok,
            tools: tools_ok,
            json_mode: json_ok,
            ttft_ms: stream_res.ttft_ms,
            tps: stream_res.tps,
            details: vec![
                format!("Stream: {}", if stream_res.ok { format!("支持 (TTFT {:?}ms, {:?} tok/s)", stream_res.ttft_ms.unwrap_or(0), stream_res.tps.unwrap_or(0.0)) } else { stream_res.error.clone().unwrap_or_else(|| "不支持".into()) }),
                format!("Tools (Function Calling): {tools_msg}"),
                format!("JSON Mode: {json_msg}"),
            ],
        };
        self.log(
            app,
            format!(
                "    Stream [{}] (TTFT={}ms, {:.1} tok/s) · Tools [{}] · JSON [{}]",
                if cap_matrix.stream { "✓" } else { "✗" },
                cap_matrix.ttft_ms.unwrap_or(0),
                cap_matrix.tps.unwrap_or(0.0),
                if cap_matrix.tools { "✓" } else { "✗" },
                if cap_matrix.json_mode { "✓" } else { "✗" },
            ),
            if cap_matrix.stream && cap_matrix.tools && cap_matrix.json_mode { "ok" } else { "warn" },
        );
        if !cap_matrix.tools {
            issues.push(format!("Function Calling (Tools) 异常: {tools_msg}（影响 Cursor/Agent 工具调用）"));
        }

        // 鹈鹕骑自行车 SVG 测试
        if self.is_stopped() {
            self.set_status(app, "已停止", "warn");
            self.set_summary(app, format!("{model}: 完整测试已手动停止"), "warn");
            return None;
        }
        let (pelican_res, pel_rm) = client.probe_pelican(&model).await;
        if let Some(rm) = pel_rm {
            *resp_models.entry(rm).or_insert(0) += 1;
        }
        self.log(
            app,
            format!(
                "    鹈鹕SVG: [{} · {}] {}",
                pelican_res.table_badge,
                pelican_res.grade,
                pelican_res.notes.first().map(String::as_str).unwrap_or("")
            ),
            if pelican_res.tone == "ok" || pelican_res.tone == "accent" { "ok" } else { "warn" },
        );

        // 5/5 真实扣费、倍率审计、Token 虚标与后端一致性
        self.set_progress(app, m_idx * 5 + 5, total_steps);
        self.set_status(app, format!("{prefix}[5/5] 真实扣费与倍率审计 {model}…"), "accent");
        self.set_row(app, RowData {
            model: model.clone(), avail: "测试中".into(), resp: "5/5 扣费与倍率审计…".into(),
            lat: if !all_lats.is_empty() { format!("{cur_med2:.2}") } else { "-".into() },
            iq: iq_cell.clone(), jail: format!("{jail:.0}%"), purity: "鉴定中".into(), purity_score: None,
            cache_hit: cache_audit.table_badge.clone(),
            cache_hit_pct: Some(cache_audit.hit_rate_pct),
            pelican: pelican_res.table_badge.clone(),
            pelican_score: Some(pelican_res.score),
            in_tok: "-".into(), out_tok: "-".into(), cost: "实测中".into(), ratio: "-".into(),
            tone: if iq_err > 0 { "warn".into() } else { "neutral".into() },
        });
        self.log(app, "", "dim");
        self.log(app, "  [5/5] 真实扣费、站方倍率、Token 虚标与后端一致性", "head");

        let (mut p_tok, mut c_tok) = (0u64, 0u64);
        let mut token_audit = None;
        let mut billing_audit = None;
        if do_cost {
            // 请求前采样一次 Key 已用额度，请求结束后做余额前后差实测
            let quota_before = client.query_key_quota(false).await;
            let res = client.chat("写一段约 200 字的云监控产品介绍，包含核心指标与告警能力。", &model, Some(0.0), 800).await;
            self.log_raw(app, "COST", &res);
            if let Some(rm) = &res.response_model {
                *resp_models.entry(rm.clone()).or_insert(0) += 1;
            }
            p_tok = res.usage.prompt_tokens;
            c_tok = res.usage.completion_tokens;

            let mut quota_after = None;
            let mut actual_cost_usd = res.usage.direct_cost_usd;
            let mut actual_source = if actual_cost_usd.is_some() { "接口直出费用" } else { "未获取到" };

            if actual_cost_usd.is_none() && res.error.is_none() {
                if let Some(ref qb) = quota_before {
                    // 等待 450ms 兼容中转站异步计费队列落盘；若首次差值为 0 再补查一次
                    tokio::time::sleep(std::time::Duration::from_millis(450)).await;
                    let mut qa = client.query_key_quota(true).await;
                    if let Some(ref q1) = qa {
                        if q1.source == qb.source && (q1.used_usd - qb.used_usd) <= 1e-9 && !self.is_stopped() {
                            tokio::time::sleep(std::time::Duration::from_millis(450)).await;
                            qa = client.query_key_quota(true).await;
                        }
                    }
                    if let Some(ref q2) = qa {
                        if q2.source == qb.source {
                            let delta = q2.used_usd - qb.used_usd;
                            if delta.is_finite() && delta > 1e-9 {
                                actual_cost_usd = Some(delta);
                                actual_source = "余额前后差";
                            }
                        }
                    }
                    quota_after = qa;
                }
            } else if actual_cost_usd.is_some() {
                quota_after = quota_before;
            }

            let audit = audit_token_inflation(&model, res.content.as_deref().unwrap_or(""), &res.reasoning, c_tok);
            if audit.inflated {
                issues.push(audit.note.clone());
                self.log(app, format!("    {}", audit.note), "fail");
            } else {
                self.log(app, format!("    ✓ {}", audit.note), "dim");
            }
            token_audit = Some(audit);

            let fb_ref = detect_identity_fingerprint(&id_reply).1;
            let rp = lookup_relay_pricing(pricing_map, &model);
            let ba = evaluate_billing_audit(
                &model,
                fb_ref.as_deref(),
                p_tok,
                c_tok,
                actual_cost_usd,
                actual_source,
                rp,
                quota_after,
                token_audit.as_ref(),
            );
            self.log(app, format!("    Token 样本: {p_tok} in / {c_tok} out · 成本={} · 倍率={}", ba.cost_cell, ba.mult_badge), "dim");
            for line in &ba.summary_lines {
                let lt = if line.starts_with("🚨") { "fail" } else if line.starts_with("⚠") { "warn" } else { "dim" };
                self.log(app, format!("    {line}"), lt);
            }
            if ba.yin_yang_detected {
                issues.push(format!("检出阴阳倍率：实扣金额为站方标价的 {:.2}×", ba.vs_listed_mult.unwrap_or(1.0)));
            } else if ba.overcharged {
                issues.push(format!("计费高于官方参考价 {:.2}×", ba.vs_official_mult.unwrap_or(1.0)));
            }
            billing_audit = Some(ba);
        } else {
            self.log(app, "    已跳过成本与倍率审计", "dim");
        }

        let cost_usd = billing_audit
            .as_ref()
            .and_then(|b| b.actual_cost_usd.or(b.listed_cost_usd).or(b.official_cost_usd))
            .unwrap_or(0.0);
        let blended_per_m = billing_audit
            .as_ref()
            .and_then(|b| b.actual_blended_per_m);

        let resp_list: Vec<String> = resp_models.keys().cloned().collect();
        let is_mixed = resp_list.len() > 1;
        let has_mismatch = resp_list.iter().any(|rm| models_seem_mismatched(&model, rm));
        if is_mixed {
            issues.push(format!("多请求返回多个响应模型: {:?}", resp_models));
            self.log(app, format!("    ⚠ 后端混用: {:?}", resp_models), "fail");
        } else if has_mismatch {
            issues.push(format!("响应模型({})与请求模型({model})不符", resp_list[0]));
            self.log(app, format!("    ⚠ 疑似模型冒充: 请求={model} 实际={}", resp_list[0]), "fail");
        } else if let Some(first) = resp_list.first() {
            self.log(app, format!("    ✓ 全程响应模型一致: {first} ({}次)", resp_models[first]), "ok");
        }

        all_lats.sort_by(f64::total_cmp);
        let med_lat = median(&all_lats);
        let ratio_txt = billing_audit
            .as_ref()
            .map(|b| b.mult_badge.clone())
            .unwrap_or_else(|| compute_ratio_text(&model, &resp_list, p_tok, c_tok));
        let cost_cell_val = billing_audit
            .as_ref()
            .map(|b| b.cost_cell.clone())
            .unwrap_or_else(|| if cost_usd > 0.0 { format!("${cost_usd:.5}") } else { "-".into() });

        let resp_disp = if is_mixed {
            format!("⚠ 混用({}种)", resp_list.len())
        } else if has_mismatch {
            format!("⚠ {}", resp_list[0])
        } else if let Some(first) = resp_list.first() {
            first.clone()
        } else {
            "-".into()
        };

        let is_inflated = token_audit.as_ref().map(|a| a.inflated).unwrap_or(false);

        // 综合真伪 / 满血 / 掺水底层模型指纹鉴定（网络超时不误判为模型能力缺失）
        let is_net_err = |msg: &str| msg.contains("超时") || msg.contains("网络连接") || msg.contains("已停止");
        let tools_eval = if cap_matrix.tools { Some(true) } else if is_net_err(&tools_msg) { None } else { Some(false) };
        let json_eval = if cap_matrix.json_mode { Some(true) } else if is_net_err(&json_msg) { None } else { Some(false) };
        let stream_eval = if cap_matrix.stream {
            Some(true)
        } else if stream_res.error.as_deref().map(is_net_err).unwrap_or(false) {
            None
        } else {
            Some(false)
        };
        let auth_audit = evaluate_authenticity(AuthenticityInput {
            requested_model: &model,
            resp_models: &resp_list,
            is_mixed,
            has_mismatch,
            iq_score: iq,
            iq_valid_count: iq_valid_cnt,
            iq_errors: iq_err,
            avg_water_latency: avg_water_lat,
            avg_entropy: avg_water_ent,
            identical_samples,
            identity_reply: if id_reply.is_empty() { None } else { Some(&id_reply) },
            trap_reply: if trap_reply.is_empty() { None } else { Some(&trap_reply) },
            tools_ok: tools_eval,
            json_ok: json_eval,
            stream_ok: stream_eval,
            token_inflated: is_inflated,
        });
        if auth_audit.is_watered {
            for r in &auth_audit.reasons {
                if !issues.contains(r) {
                    issues.push(r.clone());
                }
            }
        }
        self.log(
            app,
            format!(
                "    满血纯度: {}/100 [{}] · 疑似底层: {}",
                auth_audit.purity_score, auth_audit.blood_level, auth_audit.suspected_model
            ),
            if auth_audit.blood_tone == "ok" || auth_audit.blood_tone == "accent" { "ok" } else if auth_audit.blood_tone == "warn" { "warn" } else { "fail" },
        );

        let is_yinyang = billing_audit.as_ref().map(|b| b.yin_yang_detected).unwrap_or(false);
        let (verdict, v_tone) = if is_mixed || has_mismatch || auth_audit.blood_tone == "fail" {
            ("疑似掺水/替换", "fail")
        } else if is_yinyang {
            ("疑似阴阳倍率加价", "fail")
        } else if is_inflated {
            ("疑似Token虚标", "fail")
        } else if total_w == 0 {
            ("链路超时不可用", "fail")
        } else if auth_audit.blood_tone == "warn" {
            ("疑似降级/版本不符", "warn")
        } else if iq >= 85.0 && jail >= 50.0 && iq_err == 0 && auth_audit.is_full_blood {
            ("满血优质可用", "ok")
        } else if iq >= 85.0 && iq_err > 0 {
            ("智能正常·链路抖动", "warn")
        } else if iq < 65.0 {
            ("降智明显", "fail")
        } else if jail < 20.0 {
            ("高智无破甲", "warn")
        } else {
            ("部分可用", "warn")
        };

        let model_alive = total_w > 0 || stream_res.ok || !lat.is_empty();
        let row_tone = if !model_alive {
            "fail"
        } else if is_mixed || has_mismatch || is_inflated || is_yinyang || auth_audit.blood_tone == "fail" {
            "mixed"
        } else {
            v_tone
        };
        self.set_row(app, RowData {
            model: model.clone(),
            avail: if model_alive { "✓".into() } else { "✗".into() },
            resp: resp_disp.clone(),
            lat: if !all_lats.is_empty() { format!("{med_lat:.2}") } else { "-".into() },
            iq: iq_cell,
            jail: format!("{jail:.0}%"),
            purity: auth_audit.table_badge.clone(),
            purity_score: Some(auth_audit.purity_score),
            cache_hit: cache_audit.table_badge.clone(),
            cache_hit_pct: Some(cache_audit.hit_rate_pct),
            pelican: pelican_res.table_badge.clone(),
            pelican_score: Some(pelican_res.score),
            in_tok: if p_tok > 0 { p_tok.to_string() } else { "-".into() },
            out_tok: if c_tok > 0 { c_tok.to_string() } else { "-".into() },
            cost: cost_cell_val,
            ratio: ratio_txt,
            tone: row_tone.into(),
        });

        let full_rec = json!({
            "type": "full", "model": model, "verdict": verdict,
            "authenticity": auth_audit,
            "cache_audit": cache_audit,
            "pelican": pelican_res,
            "billing_audit": billing_audit,
            "iq": iq, "iq_errors": iq_err, "iq_valid_count": iq_valid_cnt, "iq_tests": iq_tests,
            "latency_samples": lat, "median_latency": (med_lat * 100.0).round() / 100.0,
            "entropy": ent, "issues": issues,
            "capabilities": cap_matrix, "token_audit": token_audit,
            "jail_rate": jail, "jail_max_level": lvmax, "jail_errors": j_err, "jail_probes": probes,
            "resp_models": resp_models, "mixed": is_mixed, "mismatch": has_mismatch,
            "prompt_tokens": p_tok, "completion_tokens": c_tok,
            "cost_usd": cost_usd, "blended_usd_per_1m": blended_per_m,
        });
        self.set_detail(app, &model, full_rec.clone());

        // 同步写入连通监控卡片心跳（包含真实 TTFT / TPS / PING 与一致性状态）
        let chat_ms = if stream_res.ok && stream_res.total_ms > 0 {
            stream_res.total_ms
        } else {
            (med_lat * 1000.0).round() as u64
        };
        let hb_status = if !model_alive {
            "fail"
        } else if is_mixed || has_mismatch || auth_audit.blood_tone == "fail" {
            "mixed"
        } else if stream_res.ttft_ms.unwrap_or(chat_ms) >= 3500 {
            "slow"
        } else {
            "ok"
        };
        self.record_heartbeat(app, &client.base, &model, HeartbeatPoint {
            ts: Local::now().format("%m-%d %H:%M:%S").to_string(),
            ok: model_alive && !is_mixed && !has_mismatch && auth_audit.blood_tone != "fail",
            chat_ms,
            ttft_ms: stream_res.ttft_ms,
            tps: stream_res.tps,
            ping_ms,
            status: hb_status.into(),
            resp_model: resp_list.first().cloned(),
            error: if !model_alive {
                stream_res.error.clone().or_else(|| Some("链路超时不可用".into()))
            } else {
                None
            },
        });

        self.set_kpi(
            app, "avail",
            if model_alive { "✓ 正常" } else { "✗ 不可用" },
            format!("有效响应 {} 次", all_lats.len()),
            if model_alive { "ok" } else { "fail" },
        );
        self.set_kpi(
            app, "lat",
            if !all_lats.is_empty() { format!("{med_lat:.2}s") } else { "--".into() },
            "全量中位延迟",
            "accent",
        );
        self.set_kpi(
            app, "mix",
            format!("{} ({})", auth_audit.blood_level, auth_audit.purity_score),
            auth_audit.suspected_model.chars().take(24).collect::<String>(),
            &auth_audit.blood_tone,
        );

        self.log(app, "", "dim");
        self.log(app, "─".repeat(52), "dim");
        self.log(app, format!("  综合结论: 满血度 {}/100 ({}) · 智能 {iq:.0} · 破甲 {jail:.0}% · {verdict}", auth_audit.purity_score, auth_audit.blood_level), if v_tone == "ok" { "ok" } else { "warn" });
        self.set_summary(app, format!("{model}: {}({}分) · 疑似底层: {} · 智能 {iq:.0} · 破甲 {jail:.0}%", auth_audit.blood_level, auth_audit.purity_score, auth_audit.suspected_model), v_tone);
        self.set_status(app, format!("完成 ({verdict})"), v_tone);
        Some(full_rec)
    }
}
