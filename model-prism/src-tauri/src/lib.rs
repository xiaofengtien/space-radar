mod client;
mod engine;
mod license;
mod profiles;
mod rules;

use chrono::Local;
use client::ProbeClient;
use engine::{EngineSnapshot, ProbeEngine};
use license::{LicenseManager, LicenseStatus};
use profiles::StationProfile;
use serde::Deserialize;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, State};

#[derive(Deserialize)]
struct ConnParams {
    base_url: String,
    api_key: String,
    #[serde(default = "default_timeout")]
    timeout: u64,
    #[serde(default)]
    proxy: Option<String>,
}

fn default_timeout() -> u64 { 45 }
fn default_conc() -> usize { 10 }
fn default_total() -> usize { 20 }
fn default_top() -> usize { 5 }
fn default_true() -> bool { true }

#[derive(Deserialize)]
struct AvailParams {
    #[serde(flatten)]
    conn: ConnParams,
    models: Vec<String>,
    #[serde(default = "default_conc")]
    conc: usize,
}

#[derive(Deserialize)]
struct ConcParams {
    #[serde(flatten)]
    conn: ConnParams,
    models: Vec<String>,
    #[serde(default = "default_conc")]
    conc: usize,
    #[serde(default = "default_total")]
    total: usize,
    #[serde(default = "default_true")]
    cost: bool,
}

#[derive(Deserialize)]
struct CompareParams {
    #[serde(flatten)]
    conn: ConnParams,
    models: Vec<String>,
    #[serde(default = "default_top")]
    top: usize,
    #[serde(default = "default_true")]
    cost: bool,
}

#[derive(Deserialize)]
struct FullParams {
    #[serde(flatten)]
    conn: ConnParams,
    #[serde(default)]
    model: String,
    #[serde(default)]
    models: Vec<String>,
    #[serde(default = "default_true")]
    cost: bool,
}

fn build_client(conn: &ConnParams) -> Result<ProbeClient, String> {
    if conn.base_url.trim().is_empty() || conn.api_key.trim().is_empty() {
        return Err("请先填写 Base URL 和 API Key".into());
    }
    ProbeClient::new(&conn.base_url, &conn.api_key, conn.timeout, conn.proxy.as_deref())
}

// ---------- 授权卡密命令 (直连 auth.aaron2025.xyz) ----------

#[tauri::command]
fn get_license_status(lic: State<'_, Arc<LicenseManager>>) -> LicenseStatus {
    lic.status()
}

#[tauri::command]
async fn activate_license(app: AppHandle, lic: State<'_, Arc<LicenseManager>>, card: String) -> Result<LicenseStatus, String> {
    let st = lic.activate(&card).await?;
    let _ = app.emit("probe:license", st.clone());
    Ok(st)
}

#[tauri::command]
async fn recheck_license(
    app: AppHandle,
    lic: State<'_, Arc<LicenseManager>>,
    engine: State<'_, Arc<ProbeEngine>>,
) -> Result<LicenseStatus, String> {
    let st = lic.recheck(Some(&app)).await;
    if !st.authorized {
        engine.stop(&app);
    }
    Ok(st)
}

#[tauri::command]
fn logout_license(app: AppHandle, lic: State<'_, Arc<LicenseManager>>, engine: State<'_, Arc<ProbeEngine>>) -> LicenseStatus {
    engine.stop(&app);
    lic.logout(&app)
}

// ---------- 多站点 Profile 管理命令 ----------

#[tauri::command]
fn list_profiles() -> Vec<StationProfile> {
    profiles::load_profiles()
}

#[tauri::command]
fn save_profile(profile: StationProfile) -> Result<Vec<StationProfile>, String> {
    if profile.name.trim().is_empty() || profile.base_url.trim().is_empty() {
        return Err("站点名称和 Base URL 不能为空".into());
    }
    profiles::upsert_profile(profile)
}

#[tauri::command]
fn delete_profile(id: String) -> Result<Vec<StationProfile>, String> {
    profiles::delete_profile(&id)
}

// ---------- 探针核心命令（均由 Rust 侧校验授权状态） ----------

#[tauri::command]
fn get_state(engine: State<'_, Arc<ProbeEngine>>) -> EngineSnapshot {
    engine.snapshot()
}

#[tauri::command]
async fn run_models(
    app: AppHandle,
    lic: State<'_, Arc<LicenseManager>>,
    engine: State<'_, Arc<ProbeEngine>>,
    params: ConnParams,
) -> Result<(), String> {
    lic.ensure_authorized()?;
    let cli = build_client(&params)?;
    engine.start_models(app, cli)
}

#[tauri::command]
async fn run_avail(
    app: AppHandle,
    lic: State<'_, Arc<LicenseManager>>,
    engine: State<'_, Arc<ProbeEngine>>,
    params: AvailParams,
) -> Result<(), String> {
    lic.ensure_authorized()?;
    if params.models.is_empty() {
        return Err("请先勾选要检测的模型".into());
    }
    let cli = build_client(&params.conn)?;
    engine.start_avail(app, cli, params.models, params.conc)
}

#[tauri::command]
async fn run_concurrent(
    app: AppHandle,
    lic: State<'_, Arc<LicenseManager>>,
    engine: State<'_, Arc<ProbeEngine>>,
    params: ConcParams,
) -> Result<(), String> {
    lic.ensure_authorized()?;
    if params.models.is_empty() {
        return Err("请先勾选要压测的模型".into());
    }
    let cli = build_client(&params.conn)?;
    engine.start_concurrent(app, cli, params.models, params.conc, params.total, params.cost)
}

#[tauri::command]
async fn run_compare(
    app: AppHandle,
    lic: State<'_, Arc<LicenseManager>>,
    engine: State<'_, Arc<ProbeEngine>>,
    params: CompareParams,
) -> Result<(), String> {
    lic.ensure_authorized()?;
    if params.models.is_empty() {
        return Err("请先勾选要对比的模型".into());
    }
    let cli = build_client(&params.conn)?;
    engine.start_compare(app, cli, params.models, params.top, params.cost)
}

#[tauri::command]
async fn run_full(
    app: AppHandle,
    lic: State<'_, Arc<LicenseManager>>,
    engine: State<'_, Arc<ProbeEngine>>,
    params: FullParams,
) -> Result<(), String> {
    lic.ensure_authorized()?;
    let mut targets: Vec<String> = params
        .models
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if targets.is_empty() && !params.model.trim().is_empty() {
        targets.push(params.model.trim().to_string());
    }
    if targets.is_empty() {
        return Err("请先勾选至少一个模型".into());
    }
    let cli = build_client(&params.conn)?;
    engine.start_full(app, cli, targets, params.cost)
}

#[tauri::command]
fn stop_task(app: AppHandle, engine: State<'_, Arc<ProbeEngine>>) {
    engine.stop(&app);
}

#[tauri::command]
fn clear_table(app: AppHandle, engine: State<'_, Arc<ProbeEngine>>) {
    engine.clear_table(&app);
}

#[tauri::command]
fn clear_log(app: AppHandle, engine: State<'_, Arc<ProbeEngine>>) {
    engine.clear_log(&app);
}

#[tauri::command]
fn clear_monitor_history(app: AppHandle, engine: State<'_, Arc<ProbeEngine>>, base_url: String) {
    engine.clear_monitor_history(&app, &base_url);
}

#[tauri::command]
fn load_station_cards(app: AppHandle, engine: State<'_, Arc<ProbeEngine>>, base_url: String) {
    engine.load_station_cards(&app, &base_url);
}

#[tauri::command]
fn set_raw_log(engine: State<'_, Arc<ProbeEngine>>, enabled: bool) {
    engine.set_raw_log(enabled);
}

#[tauri::command]
async fn export_report(
    lic: State<'_, Arc<LicenseManager>>,
    engine: State<'_, Arc<ProbeEngine>>,
    format: String,
) -> Result<Option<String>, String> {
    lic.ensure_authorized()?;
    let ts = Local::now().format("%Y%m%d-%H%M%S").to_string();
    let (filename, ext_label, ext, content) = match format.as_str() {
        "csv" => (format!("modelprism-table-{ts}.csv"), "CSV 表格", "csv", engine.export_csv()),
        "html" => (format!("modelprism-report-{ts}.html"), "HTML 验真报告", "html", engine.export_html()),
        _ => (format!("modelprism-report-{ts}.json"), "JSON 报告", "json", engine.export_json()),
    };

    let handle = rfd::AsyncFileDialog::new()
        .set_file_name(&filename)
        .add_filter(ext_label, &[ext])
        .save_file()
        .await;

    let Some(file) = handle else {
        return Ok(None);
    };
    std::fs::write(file.path(), content.as_bytes()).map_err(|e| format!("保存失败: {e}"))?;
    Ok(Some(file.path().display().to_string()))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let engine = ProbeEngine::new();
    let license_mgr = LicenseManager::new();
    let lic_for_setup = Arc::clone(&license_mgr);
    let eng_for_setup = Arc::clone(&engine);

    tauri::Builder::default()
        .manage(engine)
        .manage(license_mgr)
        .setup(move |app| {
            let eng = Arc::clone(&eng_for_setup);
            lic_for_setup.start_background_heartbeat(app.handle().clone(), move |h| {
                eng.stop(h);
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_license_status,
            activate_license,
            recheck_license,
            logout_license,
            list_profiles,
            save_profile,
            delete_profile,
            get_state,
            run_models,
            run_avail,
            run_concurrent,
            run_compare,
            run_full,
            stop_task,
            clear_table,
            clear_log,
            clear_monitor_history,
            load_station_cards,
            set_raw_log,
            export_report,
        ])
        .run(tauri::generate_context!())
        .expect("启动 棱镜 ModelPrism 桌面端失败");
}
