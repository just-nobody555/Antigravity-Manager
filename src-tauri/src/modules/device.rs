use crate::models::DeviceProfile;
use crate::modules::{account, logger, process};
use chrono::Local;
use rand::{distributions::Alphanumeric, Rng};
use rusqlite::Connection;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

const GLOBAL_BASELINE: &str = "device_original.json";

fn get_data_dir() -> Result<PathBuf, String> {
    account::get_data_dir()
}

const CLASSIC_STORAGE_FOLDERS: &[&str] = &["Antigravity", "antigravity"];
const IDE_STORAGE_FOLDERS: &[&str] = &[
    "Antigravity IDE",
    "antigravity-ide",
    "AntigravityIDE",
    "antigravity_ide",
];

fn storage_json_subpath(app_root: &Path) -> PathBuf {
    app_root
        .join("User")
        .join("globalStorage")
        .join("storage.json")
}

fn find_process_or_portable_storage(target_ide: Option<&str>) -> Option<PathBuf> {
    let (user_data_dir, exe_path) = process::get_user_data_dir_and_executable_path(target_ide);

    // 1) --user-data-dir flag
    if let Some(user_data_dir) = user_data_dir {
        let path = storage_json_subpath(&user_data_dir);
        if path.exists() {
            return Some(path);
        }
    }

    // 2) Portable mode (based on executable data/user-data)
    if let Some(exe_path) = exe_path {
        if let Some(parent) = exe_path.parent() {
            let portable = storage_json_subpath(&parent.join("data").join("user-data"));
            if portable.exists() {
                return Some(portable);
            }
        }
    }

    None
}

fn resolve_storage_path_in_base_dirs(
    base_dirs: &[PathBuf],
    primary_folders: &[&str],
    fallback_folders: &[&str],
) -> Result<PathBuf, String> {
    // Pass 1: prefer a folder that already has storage.json on disk.
    for folders in [primary_folders, fallback_folders] {
        for base in base_dirs {
            for folder_name in folders {
                let path = storage_json_subpath(&base.join(folder_name));
                if path.exists() {
                    return Ok(path);
                }
            }
        }
    }

    // Pass 2: fresh install whose root folder exists but storage.json is not created yet.
    for folders in [primary_folders, fallback_folders] {
        for base in base_dirs {
            for folder_name in folders {
                let app_dir = base.join(folder_name);
                if app_dir.exists() {
                    return Ok(storage_json_subpath(&app_dir));
                }
            }
        }
    }

    Err("storage_json_not_found".to_string())
}

/// Find storage.json path (prefer custom/portable paths)
pub fn get_storage_path(target_ide: Option<&str>) -> Result<PathBuf, String> {
    if let Some(path) = find_process_or_portable_storage(target_ide) {
        return Ok(path);
    }
    if target_ide.is_none() {
        if let Some(path) = find_process_or_portable_storage(Some("ide")) {
            return Ok(path);
        }
    }

    let (primary_folders, fallback_folders): (&[&str], &[&str]) = match target_ide {
        Some("ide") => (IDE_STORAGE_FOLDERS, &[]),
        // Explicit classic/code/cursor targets stay strictly isolated from Antigravity IDE.
        Some(_) => (CLASSIC_STORAGE_FOLDERS, &[]),
        None => (CLASSIC_STORAGE_FOLDERS, IDE_STORAGE_FOLDERS),
    };

    let mut base_dirs: Vec<PathBuf> = Vec::new();

    #[cfg(target_os = "macos")]
    {
        let home = dirs::home_dir().ok_or("failed_to_get_home_dir")?;
        base_dirs.push(home.join("Library").join("Application Support"));
    }

    #[cfg(target_os = "windows")]
    {
        let appdata =
            std::env::var("APPDATA").map_err(|_| "failed_to_get_appdata_env".to_string())?;
        base_dirs.push(PathBuf::from(appdata));
    }

    #[cfg(target_os = "linux")]
    {
        let home = dirs::home_dir().ok_or("failed_to_get_home_dir")?;
        base_dirs.push(home.join(".config"));
    }

    resolve_storage_path_in_base_dirs(&base_dirs, primary_folders, fallback_folders)
}

/// Get directory of storage.json
pub fn get_storage_dir() -> Result<PathBuf, String> {
    let path = get_storage_path(None)?;
    let dir = path
        .parent()
        .map(|p| p.to_path_buf())
        .ok_or_else(|| "failed_to_get_storage_parent_dir".to_string())?;
    if !dir.exists() {
        fs::create_dir_all(&dir).map_err(|e| format!("failed_to_create_storage_dir: {}", e))?;
    }
    Ok(dir)
}

/// Get state.vscdb path (same directory as storage.json)
#[allow(dead_code)]
pub fn get_state_db_path() -> Result<PathBuf, String> {
    let dir = get_storage_dir()?;
    Ok(dir.join("state.vscdb"))
}

/// Backup storage.json, returns backup file path
#[allow(dead_code)]
pub fn backup_storage(storage_path: &Path) -> Result<PathBuf, String> {
    if !storage_path.exists() {
        return Err(format!("storage_json_missing: {:?}", storage_path));
    }
    let dir = storage_path
        .parent()
        .ok_or_else(|| "failed_to_get_storage_parent_dir".to_string())?;
    let backup_path = dir.join(format!(
        "storage.json.backup_{}",
        Local::now().format("%Y%m%d_%H%M%S")
    ));
    fs::copy(storage_path, &backup_path).map_err(|e| format!("backup_failed: {}", e))?;
    Ok(backup_path)
}

/// Read current device profile from storage.json
#[allow(dead_code)]
pub fn read_profile(storage_path: &Path) -> Result<DeviceProfile, String> {
    let content = fs::read_to_string(storage_path)
        .map_err(|e| format!("read_failed ({:?}): {}", storage_path, e))?;
    let json: Value = serde_json::from_str(&content)
        .map_err(|e| format!("parse_failed ({:?}): {}", storage_path, e))?;

    // Supports nested telemetry or flat telemetry.xxx
    let get_field = |key: &str| -> Option<String> {
        if let Some(obj) = json.get("telemetry").and_then(|v| v.as_object()) {
            if let Some(v) = obj.get(key).and_then(|v| v.as_str()) {
                return Some(v.to_string());
            }
        }
        if let Some(v) = json
            .get(format!("telemetry.{key}"))
            .and_then(|v| v.as_str())
        {
            return Some(v.to_string());
        }
        None
    };

    Ok(DeviceProfile {
        machine_id: get_field("machineId").ok_or("missing_machine_id")?,
        mac_machine_id: get_field("macMachineId").ok_or("missing_mac_machine_id")?,
        dev_device_id: get_field("devDeviceId").ok_or("missing_dev_device_id")?,
        sqm_id: get_field("sqmId").ok_or("missing_sqm_id")?,
    })
}

/// Write device profile to storage.json
pub fn write_profile(storage_path: &Path, profile: &DeviceProfile) -> Result<(), String> {
    let mut json: Value = if storage_path.exists() {
        let content =
            fs::read_to_string(storage_path).map_err(|e| format!("read_failed: {}", e))?;
        serde_json::from_str(&content).map_err(|e| format!("parse_failed: {}", e))?
    } else {
        if let Some(parent) = storage_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        serde_json::json!({})
    };

    // Ensure telemetry is an object
    if !json.get("telemetry").map_or(false, |v| v.is_object()) {
        if json.as_object_mut().is_some() {
            json["telemetry"] = serde_json::json!({});
        } else {
            return Err("json_top_level_not_object".to_string());
        }
    }

    if let Some(telemetry) = json.get_mut("telemetry").and_then(|v| v.as_object_mut()) {
        telemetry.insert(
            "machineId".to_string(),
            Value::String(profile.machine_id.clone()),
        );
        telemetry.insert(
            "macMachineId".to_string(),
            Value::String(profile.mac_machine_id.clone()),
        );
        telemetry.insert(
            "devDeviceId".to_string(),
            Value::String(profile.dev_device_id.clone()),
        );
        telemetry.insert("sqmId".to_string(), Value::String(profile.sqm_id.clone()));
    } else {
        return Err("telemetry_not_object".to_string());
    }

    // Write flat keys as well, compatible with old formats
    if let Some(map) = json.as_object_mut() {
        map.insert(
            "telemetry.machineId".to_string(),
            Value::String(profile.machine_id.clone()),
        );
        map.insert(
            "telemetry.macMachineId".to_string(),
            Value::String(profile.mac_machine_id.clone()),
        );
        map.insert(
            "telemetry.devDeviceId".to_string(),
            Value::String(profile.dev_device_id.clone()),
        );
        map.insert(
            "telemetry.sqmId".to_string(),
            Value::String(profile.sqm_id.clone()),
        );
    }

    // Sync storage.serviceMachineId (match with devDeviceId), place at root level
    if let Some(map) = json.as_object_mut() {
        map.insert(
            "storage.serviceMachineId".to_string(),
            Value::String(profile.dev_device_id.clone()),
        );
    }

    let updated =
        serde_json::to_string_pretty(&json).map_err(|e| format!("serialize_failed: {}", e))?;
    fs::write(storage_path, updated)
        .map_err(|e| format!("write_failed ({:?}): {}", storage_path, e))?;
    logger::log_info(&format!("device_profile_written to {:?}", storage_path));

    // Sync ItemTable.storage.serviceMachineId in state.vscdb
    let _ = sync_state_service_machine_id_value(storage_path, &profile.dev_device_id);
    Ok(())
}

/// Only sync serviceMachineId, don't change other fields
#[allow(dead_code)]
pub fn sync_service_machine_id(storage_path: &Path, service_id: &str) -> Result<(), String> {
    let content = fs::read_to_string(storage_path).map_err(|e| format!("read_failed: {}", e))?;
    let mut json: Value =
        serde_json::from_str(&content).map_err(|e| format!("parse_failed: {}", e))?;

    if let Some(map) = json.as_object_mut() {
        map.insert(
            "storage.serviceMachineId".to_string(),
            Value::String(service_id.to_string()),
        );
    }

    let updated =
        serde_json::to_string_pretty(&json).map_err(|e| format!("serialize_failed: {}", e))?;
    fs::write(storage_path, updated).map_err(|e| format!("write_failed: {}", e))?;
    logger::log_info("service_machine_id_synced");

    let _ = sync_state_service_machine_id_value(storage_path, service_id);
    Ok(())
}

/// Read serviceMachineId from storage.json (fallback to devDeviceId), sync back if missing and sync state.vscdb
#[allow(dead_code)]
pub fn sync_service_machine_id_from_storage(storage_path: &Path) -> Result<(), String> {
    if !storage_path.exists() {
        return Err("storage_json_missing".to_string());
    }
    let content = fs::read_to_string(storage_path).map_err(|e| format!("read_failed: {}", e))?;
    let mut json: Value =
        serde_json::from_str(&content).map_err(|e| format!("parse_failed: {}", e))?;

    let service_id = json
        .get("storage.serviceMachineId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| {
            json.get("telemetry")
                .and_then(|t| t.get("devDeviceId"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .or_else(|| {
            json.get("telemetry.devDeviceId")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .ok_or("missing_ids_in_storage")?;

    let mut dirty = false;
    if json
        .get("storage.serviceMachineId")
        .and_then(|v| v.as_str())
        .is_none()
    {
        if let Some(map) = json.as_object_mut() {
            map.insert(
                "storage.serviceMachineId".to_string(),
                Value::String(service_id.clone()),
            );
            dirty = true;
        }
    }

    if dirty {
        let updated =
            serde_json::to_string_pretty(&json).map_err(|e| format!("serialize_failed: {}", e))?;
        fs::write(storage_path, updated).map_err(|e| format!("write_failed: {}", e))?;
        logger::log_info("service_machine_id_added");
    }

    sync_state_service_machine_id_value(storage_path, &service_id)
}

/// state.vscdb 与目标客户端的 storage.json 同目录；必须从调用方的 storage_path 推导，
/// 不能走默认经典版路径，否则切换 IDE 账号时会把指纹写进经典版数据库
fn state_db_path_for(storage_path: &Path) -> Result<PathBuf, String> {
    storage_path
        .parent()
        .map(|dir| dir.join("state.vscdb"))
        .ok_or_else(|| "failed_to_get_storage_parent_dir".to_string())
}

fn sync_state_service_machine_id_value(
    storage_path: &Path,
    service_id: &str,
) -> Result<(), String> {
    let db_path = state_db_path_for(storage_path)?;
    if !db_path.exists() {
        logger::log_warn(&format!("state_db_missing: {:?}", db_path));
        return Ok(());
    }

    let conn = Connection::open(&db_path).map_err(|e| format!("db_open_failed: {}", e))?;
    conn.execute(
        "CREATE TABLE IF NOT EXISTS ItemTable (key TEXT PRIMARY KEY, value TEXT);",
        [],
    )
    .map_err(|e| format!("failed_to_create_item_table: {}", e))?;
    conn.execute(
        "INSERT OR REPLACE INTO ItemTable (key, value) VALUES ('storage.serviceMachineId', ?1);",
        [service_id],
    )
    .map_err(|e| format!("failed_to_write_to_db: {}", e))?;
    logger::log_info("service_machine_id_synced_to_db");
    Ok(())
}

/// Load/Save global original profile (shared across all accounts)
pub fn load_global_original() -> Option<DeviceProfile> {
    if let Ok(dir) = get_data_dir() {
        let path = dir.join(GLOBAL_BASELINE);
        if path.exists() {
            if let Ok(content) = fs::read_to_string(&path) {
                if let Ok(profile) = serde_json::from_str::<DeviceProfile>(&content) {
                    return Some(profile);
                }
            }
        }
    }
    None
}

pub fn save_global_original(profile: &DeviceProfile) -> Result<(), String> {
    let dir = get_data_dir()?;
    let path = dir.join(GLOBAL_BASELINE);
    if path.exists() {
        return Ok(()); // already exists, don't overwrite
    }
    let content =
        serde_json::to_string_pretty(profile).map_err(|e| format!("serialize_failed: {}", e))?;
    fs::write(&path, content).map_err(|e| format!("write_failed: {}", e))
}

/// List storage.json backups in current directory (descending by time)
#[allow(dead_code)]
pub fn list_backups(storage_path: &Path) -> Result<Vec<PathBuf>, String> {
    let dir = storage_path
        .parent()
        .ok_or_else(|| "failed_to_get_storage_parent_dir".to_string())?;
    let mut backups = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if name.starts_with("storage.json.backup_") {
                    backups.push(path);
                }
            }
        }
    }
    // Sort by modification time (new to old)
    backups.sort_by(|a, b| {
        let ma = fs::metadata(a).and_then(|m| m.modified()).ok();
        let mb = fs::metadata(b).and_then(|m| m.modified()).ok();
        mb.cmp(&ma)
    });
    Ok(backups)
}

/// Restore backup to storage.json. If use_oldest=true, use oldest backup, else use latest.
#[allow(dead_code)]
pub fn restore_backup(storage_path: &Path, use_oldest: bool) -> Result<PathBuf, String> {
    let backups = list_backups(storage_path)?;
    if backups.is_empty() {
        return Err("no_backups_found".to_string());
    }
    let target = if use_oldest {
        backups.last().unwrap().clone()
    } else {
        backups.first().unwrap().clone()
    };
    // backup current first
    let _ = backup_storage(storage_path)?;
    fs::copy(&target, storage_path).map_err(|e| format!("restore_failed: {}", e))?;
    logger::log_info(&format!("storage_json_restored: {:?}", target));
    Ok(target)
}

/// Generate a new set of device fingerprints (Cursor/VSCode style)
pub fn generate_profile() -> DeviceProfile {
    DeviceProfile {
        machine_id: format!("auth0|user_{}", random_hex(32)),
        mac_machine_id: new_standard_machine_id(),
        dev_device_id: Uuid::new_v4().to_string(),
        sqm_id: format!("{{{}}}", Uuid::new_v4().to_string().to_uppercase()),
    }
}

fn random_hex(length: usize) -> String {
    rand::thread_rng()
        .sample_iter(&Alphanumeric)
        .take(length)
        .map(char::from)
        .collect::<String>()
        .to_lowercase()
}

fn new_standard_machine_id() -> String {
    // xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx (y in 8..b)
    let mut rng = rand::thread_rng();
    let mut id = String::with_capacity(36);
    for ch in "xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx".chars() {
        if ch == '-' || ch == '4' {
            id.push(ch);
        } else if ch == 'x' {
            id.push_str(&format!("{:x}", rng.gen_range(0..16)));
        } else if ch == 'y' {
            id.push_str(&format!("{:x}", rng.gen_range(8..12)));
        }
    }
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_profile_syncs_state_db_next_to_target_storage() {
        let tmp = tempfile::tempdir().unwrap();
        let storage_path = tmp.path().join("storage.json");
        fs::write(&storage_path, "{}").unwrap();
        let db_path = tmp.path().join("state.vscdb");
        Connection::open(&db_path).unwrap();

        let profile = DeviceProfile {
            machine_id: "machine".to_string(),
            mac_machine_id: "mac".to_string(),
            dev_device_id: "dev-device-under-test".to_string(),
            sqm_id: "sqm".to_string(),
        };
        write_profile(&storage_path, &profile).unwrap();

        let stored: String = Connection::open(&db_path)
            .unwrap()
            .query_row(
                "SELECT value FROM ItemTable WHERE key = 'storage.serviceMachineId'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, "dev-device-under-test");
    }

    #[test]
    fn write_profile_auto_creates_missing_storage_json() {
        let tmp = tempfile::tempdir().unwrap();
        let storage_path = tmp
            .path()
            .join("nested")
            .join("globalStorage")
            .join("storage.json");
        assert!(!storage_path.exists());

        let profile = DeviceProfile {
            machine_id: "machine-auto".to_string(),
            mac_machine_id: "mac-auto".to_string(),
            dev_device_id: "dev-auto".to_string(),
            sqm_id: "sqm-auto".to_string(),
        };
        // 自动创建父目录与 storage.json，不再因缺少文件而报错 (Fixes #3270)
        write_profile(&storage_path, &profile)
            .expect("write_profile must succeed even if storage.json was missing");
        assert!(storage_path.exists());

        let read_back =
            read_profile(&storage_path).expect("read_profile must read auto-created profile");
        assert_eq!(read_back.machine_id, "machine-auto");
        assert_eq!(read_back.dev_device_id, "dev-auto");
    }

    #[test]
    fn test_sync_classic_app_storage_onboarding() {
        let tmp = tempfile::tempdir().unwrap();
        let app_storage = tmp.path().join("app_storage.json");
        let initial = r#"{
  "existing_key": "val",
  "layout": { "sidebar": true, "order": ["proj-a", "proj-b"] }
}"#;
        std::fs::write(&app_storage, initial).unwrap();

        let email = "test_onboarding@example.com";

        // 1. 首次同步应写入全部 5 个 onboarding 键，返回 Ok(true)，并完整保留既有字段
        let wrote = sync_app_storage_onboarding_file(&app_storage, email, false)
            .expect("first sync should succeed");
        assert!(wrote, "first sync must report a write");

        let read_back: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&std::fs::read_to_string(&app_storage).unwrap()).unwrap();
        assert_eq!(
            read_back
                .get("agy.onboarding.lastLoginUsername")
                .and_then(|v| v.as_str()),
            Some(email)
        );
        assert_eq!(
            read_back
                .get("agy.onboarding.lastLoginIsGcpTos")
                .and_then(|v| v.as_str()),
            Some("false")
        );
        assert_eq!(
            read_back
                .get("jetski.onboarding.lastLoginUsername")
                .and_then(|v| v.as_str()),
            Some(email)
        );
        assert_eq!(
            read_back
                .get("jetski.onboarding.lastLoginIsGcpTos")
                .and_then(|v| v.as_str()),
            Some("false")
        );
        assert_eq!(
            read_back
                .get("ide-install-wizard-shown")
                .and_then(|v| v.as_str()),
            Some("true")
        );
        assert_eq!(
            read_back.get("existing_key").and_then(|v| v.as_str()),
            Some("val")
        );
        assert_eq!(
            read_back
                .get("layout")
                .and_then(|v| v.get("sidebar"))
                .and_then(|v| v.as_bool()),
            Some(true)
        );

        // 2. 幂等性：相同 (email, is_gcp_tos) 再次调用应返回 Ok(false) 且不改写内容
        let content_before_noop = std::fs::read_to_string(&app_storage).unwrap();
        let wrote_again = sync_app_storage_onboarding_file(&app_storage, email, false)
            .expect("idempotent sync should succeed");
        assert!(
            !wrote_again,
            "second identical sync must skip disk write and return Ok(false)"
        );
        assert_eq!(
            std::fs::read_to_string(&app_storage).unwrap(),
            content_before_noop
        );

        // 字段值变更（如 is_gcp_tos 变为 true）应触发重新写入
        let wrote_updated = sync_app_storage_onboarding_file(&app_storage, email, true)
            .expect("changed sync should succeed");
        assert!(wrote_updated);
        let updated: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&std::fs::read_to_string(&app_storage).unwrap()).unwrap();
        assert_eq!(
            updated
                .get("agy.onboarding.lastLoginIsGcpTos")
                .and_then(|v| v.as_str()),
            Some("true")
        );
        assert_eq!(
            updated
                .get("jetski.onboarding.lastLoginIsGcpTos")
                .and_then(|v| v.as_str()),
            Some("true")
        );

        // 确认没有残留 .tmp 临时文件
        let leftovers: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "no .tmp leftovers expected, found: {:?}",
            leftovers
        );
    }

    #[test]
    fn test_sync_app_storage_onboarding_file_never_wipes_corrupt_or_non_object_json() {
        let tmp = tempfile::tempdir().unwrap();

        for (name, raw_content) in [
            ("truncated.json", r#"{"existing": "keep"#),
            ("empty.json", ""),
            ("array.json", r#"["not", "an", "object"]"#),
            ("null.json", "null"),
        ] {
            let file_path = tmp.path().join(name);
            std::fs::write(&file_path, raw_content).unwrap();

            let res = sync_app_storage_onboarding_file(&file_path, "u@example.com", false);
            assert!(
                res.is_err(),
                "case '{}' must return Err instead of wiping file, got {:?}",
                name,
                res
            );
            assert_eq!(
                std::fs::read_to_string(&file_path).unwrap(),
                raw_content,
                "case '{}' original file content must remain completely untouched",
                name
            );
        }
    }

    #[test]
    fn test_deduplicate_candidate_paths_handles_case_and_separator_duplicates() {
        let input = vec![
            PathBuf::from(r"C:\Users\Admin\AppData\Roaming\Antigravity\app_storage.json"),
            PathBuf::from("C:/Users/Admin/AppData/Roaming/antigravity/app_storage.json"),
            PathBuf::from(r"C:\Users\Admin\AppData\Roaming\Antigravity\app_storage.json"),
            PathBuf::from(r"C:\Portable\data\user-data\app_storage.json"),
        ];

        // Windows 大小写不敏感去重：保留首次出现顺序，合并 Antigravity / antigravity 重复路径
        let dedup_win = deduplicate_candidate_paths(input.clone(), true);
        assert_eq!(dedup_win.len(), 2, "dedup_win={:?}", dedup_win);
        assert_eq!(dedup_win[0], input[0]);
        assert_eq!(dedup_win[1], input[3]);

        // 大小写敏感模式下，不同大小写路径保持独立，但完全相同的路径仍去重
        let dedup_unix = deduplicate_candidate_paths(input.clone(), false);
        assert_eq!(dedup_unix.len(), 3, "dedup_unix={:?}", dedup_unix);
        assert_eq!(dedup_unix[0], input[0]);
        assert_eq!(dedup_unix[1], input[1]);
        assert_eq!(dedup_unix[2], input[3]);
    }

    #[test]
    fn test_resolve_storage_path_prefers_existing_ide_file_over_empty_classic_dir_when_target_none()
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("Antigravity")).unwrap();
        let ide_storage = storage_json_subpath(&root.join("Antigravity IDE"));
        fs::create_dir_all(ide_storage.parent().unwrap()).unwrap();
        fs::write(&ide_storage, "{}").unwrap();

        let resolved = resolve_storage_path_in_base_dirs(
            &[root.to_path_buf()],
            CLASSIC_STORAGE_FOLDERS,
            IDE_STORAGE_FOLDERS,
        )
        .unwrap();
        assert_eq!(resolved, ide_storage);
    }

    #[test]
    fn test_resolve_storage_path_finds_ide_only_install_when_target_none() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let ide_storage = storage_json_subpath(&root.join("antigravity-ide"));
        fs::create_dir_all(ide_storage.parent().unwrap()).unwrap();
        fs::write(&ide_storage, "{}").unwrap();

        let resolved = resolve_storage_path_in_base_dirs(
            &[root.to_path_buf()],
            CLASSIC_STORAGE_FOLDERS,
            IDE_STORAGE_FOLDERS,
        )
        .unwrap();
        assert_eq!(resolved, ide_storage);
    }

    #[test]
    fn test_resolve_storage_path_preserves_strict_isolation_for_explicit_classic_and_ide_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let ide_storage = storage_json_subpath(&root.join("Antigravity IDE"));
        fs::create_dir_all(ide_storage.parent().unwrap()).unwrap();
        fs::write(&ide_storage, "{}").unwrap();

        let classic_err =
            resolve_storage_path_in_base_dirs(&[root.to_path_buf()], CLASSIC_STORAGE_FOLDERS, &[]);
        assert_eq!(classic_err.unwrap_err(), "storage_json_not_found");

        let ide_ok =
            resolve_storage_path_in_base_dirs(&[root.to_path_buf()], IDE_STORAGE_FOLDERS, &[])
                .unwrap();
        assert_eq!(ide_ok, ide_storage);
    }

    #[test]
    fn test_resolve_storage_path_falls_back_to_existing_app_root_for_fresh_install() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("Antigravity IDE")).unwrap();

        let resolved = resolve_storage_path_in_base_dirs(
            &[root.to_path_buf()],
            CLASSIC_STORAGE_FOLDERS,
            IDE_STORAGE_FOLDERS,
        )
        .unwrap();
        assert_eq!(
            resolved,
            storage_json_subpath(&root.join("Antigravity IDE"))
        );
    }
}

fn normalize_candidate_path_key(path: &Path, case_insensitive: bool) -> String {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut normalized = canonical.to_string_lossy().replace('\\', "/");
    if let Some(stripped) = normalized.strip_prefix("//?/") {
        normalized = stripped.to_string();
    }
    while normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }
    if case_insensitive {
        normalized.to_lowercase()
    } else {
        normalized
    }
}

fn deduplicate_candidate_paths(paths: Vec<PathBuf>, case_insensitive: bool) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    let mut deduped = Vec::with_capacity(paths.len());
    for path in paths {
        let key = normalize_candidate_path_key(&path, case_insensitive);
        if seen.insert(key) {
            deduped.push(path);
        }
    }
    deduped
}

fn is_retryable_rename_error(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        return true;
    }
    #[cfg(target_os = "windows")]
    if matches!(err.raw_os_error(), Some(5 | 32 | 33)) {
        return true;
    }
    false
}

/// 原子写入 JSON 内容到目标路径：先写同目录唯一临时文件并落盘，再通过带重试的 rename 替换。
/// 若最终失败，务必清理临时文件并返回错误，绝不回退原地截断覆盖。
fn write_app_storage_atomic(path: &Path, content: &str) -> Result<(), String> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    let parent = path
        .parent()
        .ok_or_else(|| format!("app_storage path has no parent directory: {:?}", path))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("app_storage.json");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp_path = parent.join(format!(
        "{}.{}.{}-{}.tmp",
        file_name,
        std::process::id(),
        nanos,
        seq
    ));

    let write_res = (|| -> std::io::Result<()> {
        let mut tmp_file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        tmp_file.write_all(content.as_bytes())?;
        tmp_file.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&temp_path);
        return Err(format!(
            "failed to write temporary file {:?}: {}",
            temp_path, e
        ));
    }

    const RENAME_RETRY_DELAYS_MS: [u64; 5] = [0, 50, 100, 150, 200];
    let mut last_err: Option<std::io::Error> = None;

    for (idx, delay_ms) in RENAME_RETRY_DELAYS_MS.iter().enumerate() {
        if *delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(*delay_ms));
        }
        match fs::rename(&temp_path, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let can_retry =
                    idx + 1 < RENAME_RETRY_DELAYS_MS.len() && is_retryable_rename_error(&e);
                last_err = Some(e);
                if !can_retry {
                    break;
                }
            }
        }
    }

    let _ = fs::remove_file(&temp_path);
    Err(format!(
        "failed to atomically replace {:?}: {}",
        path,
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown error".to_string())
    ))
}

/// 安全同步单个 `app_storage.json` 文件中的 onboarding 键，返回 `Ok(true)` 表示已写入，`Ok(false)` 表示幂等跳过。
///
/// 防毁档契约：
/// 1. 读取与 JSON 解析带短暂重试（最多 4 次，间隔 50/100/150ms），防 Electron 并发写入产生半截读；
/// 2. 仅当解析结果为合法 JSON Object 时才更新字段，严禁 `unwrap_or_default()` 清空原配置；
/// 3. 目标 5 个键均已匹配时直接返回 `Ok(false)`，避免热切号二次写冲突；
/// 4. 仅通过同目录临时文件 + 重试 rename 原子替换，绝不原地截断覆写。
pub fn sync_app_storage_onboarding_file(
    path: &Path,
    email: &str,
    is_gcp_tos: bool,
) -> Result<bool, String> {
    use std::time::Duration;

    const READ_RETRY_DELAYS_MS: [u64; 4] = [0, 50, 100, 150];
    let mut parsed_obj: Option<serde_json::Map<String, Value>> = None;
    let mut last_err: Option<String> = None;

    for delay_ms in READ_RETRY_DELAYS_MS {
        if delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(delay_ms));
        }
        match fs::read_to_string(path) {
            Ok(content) => {
                if content.trim().is_empty() {
                    last_err = Some("app_storage.json is empty".to_string());
                    continue;
                }
                match serde_json::from_str::<Value>(&content) {
                    Ok(Value::Object(map)) => {
                        parsed_obj = Some(map);
                        break;
                    }
                    Ok(_) => {
                        last_err = Some("app_storage.json root is not a JSON object".to_string());
                    }
                    Err(e) => {
                        last_err = Some(format!("failed to parse JSON: {}", e));
                    }
                }
            }
            Err(e) => {
                last_err = Some(format!("failed to read file: {}", e));
            }
        }
    }

    let mut data = parsed_obj.ok_or_else(|| {
        format!(
            "refusing to overwrite {:?} after {} attempts: {}",
            path,
            READ_RETRY_DELAYS_MS.len(),
            last_err.unwrap_or_else(|| "unknown error".to_string())
        )
    })?;

    let tos_str = if is_gcp_tos { "true" } else { "false" };
    let target_entries = [
        ("agy.onboarding.lastLoginUsername", email),
        ("agy.onboarding.lastLoginIsGcpTos", tos_str),
        ("jetski.onboarding.lastLoginUsername", email),
        ("jetski.onboarding.lastLoginIsGcpTos", tos_str),
        ("ide-install-wizard-shown", "true"),
    ];

    let already_synced = target_entries
        .iter()
        .all(|(k, expected)| data.get(*k).and_then(|v| v.as_str()) == Some(*expected));
    if already_synced {
        return Ok(false);
    }

    for (k, v) in target_entries {
        data.insert(k.to_string(), Value::String(v.to_string()));
    }

    let new_content = serde_json::to_string_pretty(&data)
        .map_err(|e| format!("failed to serialize app_storage.json: {}", e))?;
    write_app_storage_atomic(path, &new_content)?;
    Ok(true)
}

/// 获取 Electron 经典版全局持久化配置 (app_storage.json) 的候选路径
pub fn get_app_storage_candidate_paths(target_ide: Option<&str>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let (user_data_dir, exe_path) = process::get_user_data_dir_and_executable_path(target_ide);

    // 1) --user-data-dir flag
    if let Some(user_data_dir) = user_data_dir {
        paths.push(user_data_dir.join("app_storage.json"));
    }

    // 2) Portable mode (based on executable data/user-data)
    if let Some(exe_path) = exe_path {
        if let Some(parent) = exe_path.parent() {
            paths.push(
                parent
                    .join("data")
                    .join("user-data")
                    .join("app_storage.json"),
            );
        }
    }

    let folder_names: &[&str] = if target_ide == Some("ide") {
        &["Antigravity IDE", "antigravity-ide", "AntigravityIDE"]
    } else {
        &["Antigravity", "antigravity"]
    };

    #[cfg(target_os = "macos")]
    if let Some(home) = dirs::home_dir() {
        for folder_name in folder_names {
            paths.push(home.join(format!(
                "Library/Application Support/{}/app_storage.json",
                folder_name
            )));
        }
    }

    #[cfg(target_os = "windows")]
    if let Some(app_data) = dirs::data_dir() {
        for folder_name in folder_names {
            paths.push(app_data.join(format!("{}/app_storage.json", folder_name)));
        }
    }

    #[cfg(target_os = "linux")]
    if let Some(config_dir) = dirs::config_dir() {
        for folder_name in folder_names {
            paths.push(config_dir.join(format!("{}/app_storage.json", folder_name)));
        }
    }

    deduplicate_candidate_paths(paths, cfg!(target_os = "windows"))
}

/// 同步 Electron 经典版专属全局持久化配置 (app_storage.json) 中的用户协议与条款状态，
/// 消除切号后弹出“One last thing before getting started... / Terms of Service”二次确认卡片 (Fixes #4026)
pub fn sync_classic_app_storage_onboarding(
    target_ide: Option<&str>,
    email: &str,
    is_gcp_tos: bool,
) {
    let candidate_paths = get_app_storage_candidate_paths(target_ide);

    for path in candidate_paths {
        if !path.exists() {
            continue;
        }

        match sync_app_storage_onboarding_file(&path, email, is_gcp_tos) {
            Ok(true) => {
                logger::log_info(&format!(
                    "[Desktop] Synchronized onboarding state in {:?} for {}",
                    path, email
                ));
            }
            Ok(false) => {
                logger::log_info(&format!(
                    "[Desktop] Onboarding state already up to date in {:?} for {}, skipping write",
                    path, email
                ));
            }
            Err(e) => {
                logger::log_warn(&format!(
                    "[Desktop] Skipped onboarding sync for {:?} to avoid corrupting user state: {}",
                    path, e
                ));
            }
        }
    }
}
