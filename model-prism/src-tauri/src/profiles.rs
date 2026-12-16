use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StationProfile {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub api_key: String,
    #[serde(default)]
    pub proxy: Option<String>,
    #[serde(default)]
    pub note: String,
}

fn profiles_path() -> Option<PathBuf> {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()?;
    let dir = PathBuf::from(home).join(".modelprism");
    let _ = std::fs::create_dir_all(&dir);
    Some(dir.join("profiles.json"))
}

pub fn load_profiles() -> Vec<StationProfile> {
    let Some(p) = profiles_path() else {
        return Vec::new();
    };
    let Ok(raw) = std::fs::read_to_string(p) else {
        return Vec::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save_profiles_list(list: &[StationProfile]) -> Result<(), String> {
    let p = profiles_path().ok_or_else(|| "无法定位用户配置目录".to_string())?;
    let json = serde_json::to_string_pretty(list).map_err(|e| e.to_string())?;
    let tmp = p.with_extension("json.tmp");
    if std::fs::write(&tmp, &json).is_ok() && std::fs::rename(&tmp, &p).is_ok() {
        return Ok(());
    }
    let _ = std::fs::remove_file(&tmp);
    std::fs::write(&p, json).map_err(|e| format!("保存站点配置失败: {e}"))?;
    Ok(())
}

pub fn upsert_profile(profile: StationProfile) -> Result<Vec<StationProfile>, String> {
    let mut list = load_profiles();
    if let Some(existing) = list.iter_mut().find(|x| x.id == profile.id) {
        *existing = profile;
    } else {
        list.push(profile);
    }
    save_profiles_list(&list)?;
    Ok(list)
}

pub fn delete_profile(id: &str) -> Result<Vec<StationProfile>, String> {
    let mut list = load_profiles();
    list.retain(|x| x.id != id);
    save_profiles_list(&list)?;
    Ok(list)
}
