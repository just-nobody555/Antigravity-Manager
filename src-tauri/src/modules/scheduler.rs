use crate::models::Account;
use crate::modules::{account, config, logger, quota};
use chrono::{DateTime, Utc};
use once_cell::sync::Lazy;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use tokio::time::{self, Duration};

// Warmup history: key = "email:bucket_or_model:weekly:cycle_id", value = warmup timestamp
static WARMUP_HISTORY: Lazy<Mutex<HashMap<String, i64>>> =
    Lazy::new(|| Mutex::new(load_warmup_history()));

fn get_warmup_history_path() -> Result<PathBuf, String> {
    let data_dir = account::get_data_dir()?;
    Ok(data_dir.join("warmup_history.json"))
}

fn load_warmup_history() -> HashMap<String, i64> {
    match get_warmup_history_path() {
        Ok(path) if path.exists() => match std::fs::read_to_string(&path) {
            Ok(content) => serde_json::from_str(&content).unwrap_or_default(),
            Err(_) => HashMap::new(),
        },
        _ => HashMap::new(),
    }
}

fn save_warmup_history(history: &HashMap<String, i64>) {
    if let Ok(path) = get_warmup_history_path() {
        if let Ok(content) = serde_json::to_string_pretty(history) {
            if let Err(e) = crate::utils::fs::write_atomic(&path, content.as_bytes()) {
                logger::log_warn(&format!(
                    "[Scheduler] Failed to persist warmup history atomically: {}",
                    e
                ));
            }
        }
    }
}

pub fn record_warmup_history(key: &str, timestamp: i64) {
    let mut history = WARMUP_HISTORY.lock().unwrap_or_else(|e| e.into_inner());
    history.insert(key.to_string(), timestamp);
    save_warmup_history(&history);
}

pub fn check_cooldown(key: &str, cooldown_seconds: i64) -> bool {
    let history = WARMUP_HISTORY.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&last_ts) = history.get(key) {
        let now = chrono::Utc::now().timestamp();
        now - last_ts < cooldown_seconds
    } else {
        false
    }
}

/// Helper to parse ISO8601 / RFC3339 or common slash/dash quota reset timestamps to UTC seconds
fn parse_reset_time_ts(s: &str) -> Option<i64> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.timestamp());
    }
    for fmt in [
        "%Y/%m/%d %H:%M:%S %z",
        "%Y-%m-%d %H:%M:%S %z",
        "%Y/%m/%d %H:%M:%S%:z",
        "%Y-%m-%d %H:%M:%S%:z",
    ] {
        if let Ok(dt) = DateTime::parse_from_str(trimmed, fmt) {
            return Some(dt.timestamp());
        }
    }
    for fmt in [
        "%Y/%m/%d %H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y/%m/%d %H:%M",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(ndt) = chrono::NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Some(ndt.and_utc().timestamp());
        }
    }
    None
}

/// 7 天周配额滚动未激活窗口长度与容差（秒）：
/// Google 对 Gemini 4 未激活/刚重置账号返回持续向后滚的 `now + 7d`（约 604800s），
/// 当余量满额 (>= 99.9%) 且距重置时间 >= 7d - 3min 时判定为未激活冷启动态。
const ROLLING_WEEKLY_WINDOW_SECS: i64 = 7 * 86_400;
const ROLLING_WEEKLY_TOLERANCE_SECS: i64 = 180;
/// 冷启动/滚动未激活态冷却（秒）：1 小时足以防重复唤醒，且不阻断周中全局重置后的再次冷启
const COLD_START_WARMUP_COOLDOWN_SECS: i64 = 3_600;
/// 正常固定周期时间戳冷却（秒）：6 天
const CYCLE_WARMUP_COOLDOWN_SECS: i64 = 6 * 86_400;
/// 本地配额缓存超过此时间（秒）时，预热调度器才主动联网复核，避免每 5 分钟全池空打 API
const WARMUP_CACHE_MAX_AGE_SECS: i64 = 15 * 60;
/// 距周重置时间进入此提前窗口（秒）时，主动联网复核以精准捕获重置时刻
const WARMUP_RESET_LOOKAHEAD_SECS: i64 = 5 * 60;

/// Determine the weekly warmup cycle identifier for a full (`remaining_fraction >= 0.999`) bucket.
///
/// - Empty `reset_time`: returns `Some("initial")` to activate an uninitialized weekly timer.
/// - Valid timestamp with `now_ts >= reset_ts - 60`: returns `Some(reset_ts.to_string())`.
/// - Rolling unactivated 7-day timestamp (`reset_ts - now_ts >= 7d - 180s`, e.g. Gemini 4 cold start
///   or post-global-reset): returns `Some("rolling")`.
/// - Active future countdown (`60s < reset_ts - now_ts < 7d - 180s`) or unparseable non-empty
///   `reset_time`: returns `None`.
fn weekly_warmup_cycle_id(reset_time: &str, now_ts: i64) -> Option<String> {
    if reset_time.trim().is_empty() {
        return Some("initial".to_string());
    }
    let reset_ts = parse_reset_time_ts(reset_time)?;
    if now_ts >= reset_ts - 60 {
        return Some(reset_ts.to_string());
    }
    if reset_ts.saturating_sub(now_ts) >= ROLLING_WEEKLY_WINDOW_SECS - ROLLING_WEEKLY_TOLERANCE_SECS
    {
        return Some("rolling".to_string());
    }
    None
}

fn warmup_cooldown_secs_for_cycle(cycle_id: &str) -> i64 {
    match cycle_id {
        "initial" | "rolling" => COLD_START_WARMUP_COOLDOWN_SECS,
        _ => CYCLE_WARMUP_COOLDOWN_SECS,
    }
}

/// 判断是否需要对该账号发起联网配额复核，避免每 5 分钟对全池无条件空打 Google API。
fn should_live_fetch_for_warmup(quota: Option<&crate::models::QuotaData>, now_ts: i64) -> bool {
    let Some(q) = quota else {
        return true;
    };
    if q.is_forbidden {
        return false;
    }
    if q.last_updated <= 0 || now_ts.saturating_sub(q.last_updated) >= WARMUP_CACHE_MAX_AGE_SECS {
        return true;
    }
    if let Some(groups) = &q.quota_groups {
        for group in groups {
            for bucket in &group.buckets {
                let win_lower = bucket.window.to_lowercase();
                let bid_lower = bucket.bucket_id.to_lowercase();
                let is_weekly = win_lower.contains("week")
                    || bid_lower.contains("week")
                    || win_lower.contains("7d")
                    || bid_lower.contains("7d");
                if !is_weekly {
                    continue;
                }
                if bucket.remaining_fraction >= 0.999
                    && weekly_warmup_cycle_id(&bucket.reset_time, now_ts).is_some()
                {
                    return true;
                }
                if let Some(reset_ts) = parse_reset_time_ts(&bucket.reset_time) {
                    if reset_ts <= now_ts + WARMUP_RESET_LOOKAHEAD_SECS {
                        return true;
                    }
                }
            }
        }
        return false;
    }
    true
}

/// Select a real upstream model from `pool_models` to ping for a given group, honoring
/// any valid model in `monitored_models` that actually exists on the account.
///
/// Never returns logical group placeholders (such as `"claude"` or `"gemini"`) or retired IDs
/// absent from `pool_models`, avoiding upstream 404 errors during warmup.
fn pick_model_for_group(
    group_name: &str,
    bucket_id: &str,
    monitored_models: &[String],
    pool_models: &[String],
) -> String {
    let active_pool: Vec<&str> = pool_models
        .iter()
        .map(|s| s.trim())
        .filter(|m| {
            !m.is_empty()
                && !m.to_lowercase().contains("-disabled")
                && !m.to_lowercase().ends_with("_disabled")
                && !m.eq_ignore_ascii_case("gemini-flash-worker-agy")
        })
        .collect();

    let find_in_pool = |candidate: &str| -> Option<String> {
        let trimmed = candidate.trim();
        active_pool
            .iter()
            .find(|m| m.eq_ignore_ascii_case(trimmed))
            .map(|m| (*m).to_string())
    };

    let is_3p = bucket_id.to_lowercase().contains("3p")
        || group_name.to_lowercase().contains("claude")
        || group_name.to_lowercase().contains("gpt");

    if is_3p {
        for m in monitored_models {
            let l = m.to_lowercase();
            if l.contains("claude") || l.contains("gpt") {
                if let Some(actual) = find_in_pool(m) {
                    return actual;
                }
            }
        }
        // 3P 兜底：从当前账号真实拥有的激活模型中挑选，绝不发送裸 "claude" 分组占位名
        active_pool
            .iter()
            .find(|m| {
                let l = m.to_lowercase();
                l.contains("claude") || l.contains("gpt")
            })
            .map(|m| (*m).to_string())
            .unwrap_or_default()
    } else {
        for m in monitored_models {
            let l = m.to_lowercase();
            // 跳过不扣 Gemini 主池周配额的 *-flash-lite，避免无法冻结 7 天计时器
            if l.contains("gemini") && !l.contains("lite") {
                if let Some(actual) = find_in_pool(m) {
                    return actual;
                }
            }
        }
        // Gemini 兜底：排除 lite 后依次选 flash-low / flash / hydrogen-low / neon-low，
        // 其次回退非 lite/非图像/非 carbon 的 flash（如 gemini-3.8-flash-tiered）或其他真实 Gemini 模型
        let warmup_pool_set: std::collections::HashSet<String> = active_pool
            .iter()
            .filter(|m| !m.to_lowercase().contains("lite"))
            .map(|m| (*m).to_string())
            .collect();
        crate::proxy::common::model_gate::pick_background_model(&warmup_pool_set).unwrap_or_else(
            || {
                let is_non_lite_gemini = |m: &&str| {
                    let l = m.to_lowercase();
                    l.starts_with("gemini-") && !l.contains("lite")
                };
                let is_affordable_gemini = |m: &&str| {
                    let l = m.to_lowercase();
                    l.starts_with("gemini-")
                        && !l.contains("lite")
                        && !l.contains("image")
                        && !l.contains("imagen")
                        && !l.contains("carbon")
                };

                active_pool
                    .iter()
                    .find(|m| is_affordable_gemini(m) && m.to_lowercase().contains("flash"))
                    .or_else(|| active_pool.iter().find(|m| is_affordable_gemini(m)))
                    .or_else(|| active_pool.iter().find(|m| is_non_lite_gemini(m)))
                    .or_else(|| {
                        active_pool
                            .iter()
                            .find(|m| m.to_lowercase().starts_with("gemini-"))
                    })
                    .map(|m| (*m).to_string())
                    .unwrap_or_default()
            },
        )
    }
}

/// Start smart weekly scheduler
pub fn start_scheduler(
    app_handle: Option<tauri::AppHandle>,
    proxy_state: crate::commands::proxy::ProxyServiceState,
) {
    tauri::async_runtime::spawn(async move {
        logger::log_info(
            "[Scheduler] Weekly Reset Warmup Scheduler started. Monitoring 7-day quota windows...",
        );

        // Scan every 5 minutes (300s) to check for accounts reaching weekly reset time
        let mut interval = time::interval(Duration::from_secs(300));

        loop {
            interval.tick().await;

            // Load configuration
            let Ok(app_config) = config::load_app_config() else {
                continue;
            };

            // Must be enabled by user in Settings and not paused by silent mode
            if !app_config.scheduled_warmup.enabled || config::is_silent_mode_effective(&app_config)
            {
                continue;
            }

            let Ok(accounts) = account::list_accounts() else {
                continue;
            };

            if accounts.is_empty() {
                continue;
            }

            let now_ts = Utc::now().timestamp();
            let mut tasks_to_run = Vec::new();

            for acc in &accounts {
                if !quota::is_account_eligible_for_warmup(acc, now_ts) {
                    continue;
                }

                // 优先使用本地新鲜缓存剪枝：仅在缓存过期、临近周重置或已命中冷启/滚动未激活窗口时才联网复核
                if !should_live_fetch_for_warmup(acc.quota.as_ref(), now_ts) {
                    continue;
                }

                let Ok((token, pid)) = quota::get_valid_token_for_warmup(acc).await else {
                    continue;
                };

                let Ok((fresh_quota, _)) =
                    quota::fetch_quota_with_cache(&token, &acc.email, Some(&pid), Some(&acc.id))
                        .await
                else {
                    continue;
                };

                // 将联网复核到的最新配额同步落盘，避免重复无效探测
                let _ = account::update_account_quota(&acc.id, fresh_quota.clone());

                if fresh_quota.is_forbidden {
                    continue;
                }

                // Check quota_groups for WEEKLY buckets
                if let Some(groups) = &fresh_quota.quota_groups {
                    for group in groups {
                        for bucket in &group.buckets {
                            let win_lower = bucket.window.to_lowercase();
                            let bid_lower = bucket.bucket_id.to_lowercase();
                            let is_weekly = win_lower.contains("week")
                                || bid_lower.contains("week")
                                || win_lower.contains("7d")
                                || bid_lower.contains("7d");
                            if !is_weekly {
                                continue;
                            }

                            // If fraction is 1.0 (100% full)
                            if bucket.remaining_fraction >= 0.999 {
                                if let Some(cycle_id) =
                                    weekly_warmup_cycle_id(&bucket.reset_time, now_ts)
                                {
                                    let history_key = format!(
                                        "{}:{}:weekly:{}",
                                        acc.email, bucket.bucket_id, cycle_id
                                    );
                                    let cooldown_secs = warmup_cooldown_secs_for_cycle(&cycle_id);

                                    if !check_cooldown(&history_key, cooldown_secs) {
                                        let pool_models: Vec<String> = fresh_quota
                                            .models
                                            .iter()
                                            .map(|m| m.name.clone())
                                            .collect();
                                        let model_to_ping = pick_model_for_group(
                                            &group.display_name,
                                            &bucket.bucket_id,
                                            &app_config.scheduled_warmup.monitored_models,
                                            &pool_models,
                                        );
                                        if model_to_ping.is_empty() {
                                            continue;
                                        }

                                        tasks_to_run.push((
                                            acc.id.clone(),
                                            acc.email.clone(),
                                            model_to_ping,
                                            token.clone(),
                                            pid.clone(),
                                            history_key,
                                        ));
                                    }
                                }
                            }
                        }
                    }
                } else {
                    // Fallback to models if quota_groups is not populated
                    for model in &fresh_quota.models {
                        if model.percentage == 100 {
                            if !app_config
                                .scheduled_warmup
                                .monitored_models
                                .contains(&model.name)
                            {
                                continue;
                            }
                            if let Some(cycle_id) =
                                weekly_warmup_cycle_id(&model.reset_time, now_ts)
                            {
                                let history_key =
                                    format!("{}:{}:weekly:{}", acc.email, model.name, cycle_id);
                                let cooldown_secs = warmup_cooldown_secs_for_cycle(&cycle_id);
                                if !check_cooldown(&history_key, cooldown_secs) {
                                    tasks_to_run.push((
                                        acc.id.clone(),
                                        acc.email.clone(),
                                        model.name.clone(),
                                        token.clone(),
                                        pid.clone(),
                                        history_key,
                                    ));
                                }
                            }
                        }
                    }
                }
            }

            // Execute weekly warmup tasks
            if !tasks_to_run.is_empty() {
                logger::log_info(&format!(
                    "[Scheduler] 🎯 Reached weekly reset for {} account targets. Triggering warmup...",
                    tasks_to_run.len()
                ));

                let handle_for_warmup = app_handle.clone();
                let state_for_warmup = proxy_state.clone();

                tokio::spawn(async move {
                    for (acc_id, email, model, token, pid, history_key) in tasks_to_run {
                        logger::log_info(&format!(
                            "[WeeklyWarmup] 🚀 Triggering weekly warmup for {} @ {}",
                            model, email
                        ));

                        let success = quota::warmup_model_directly(
                            &token,
                            &model,
                            &pid,
                            &email,
                            100,
                            Some(&acc_id),
                            false,
                        )
                        .await;

                        if success {
                            let now = Utc::now().timestamp();
                            record_warmup_history(&history_key, now);
                            logger::log_info(&format!(
                                "[WeeklyWarmup] ✅ Successfully started weekly timer for {} @ {}",
                                model, email
                            ));
                        }
                        tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
                    }

                    // Refresh UI
                    tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
                    let _ = crate::commands::refresh_all_quotas_internal(
                        &state_for_warmup,
                        handle_for_warmup,
                    )
                    .await;
                });
            }

            // Regularly clean up history (keep last 30 days)
            {
                let now_ts = Utc::now().timestamp();
                let mut history = WARMUP_HISTORY.lock().unwrap_or_else(|e| e.into_inner());
                let cutoff = now_ts - 30 * 86400;
                history.retain(|_, &mut ts| ts > cutoff);
            }
        }
    });
}

/// Trigger immediate smart warmup check for a single account (e.g. on manual trigger / recovered event)
pub async fn trigger_warmup_for_account(account: &Account) {
    if !quota::is_account_eligible_for_warmup(account, Utc::now().timestamp()) {
        return;
    }

    let Ok((token, pid)) = quota::get_valid_token_for_warmup(account).await else {
        return;
    };

    let Ok((fresh_quota, _)) =
        quota::fetch_quota_with_cache(&token, &account.email, Some(&pid), Some(&account.id)).await
    else {
        return;
    };

    if fresh_quota.is_forbidden {
        return;
    }

    let Ok(app_config) = config::load_app_config() else {
        return;
    };

    if !app_config.scheduled_warmup.enabled || config::is_silent_mode_effective(&app_config) {
        return;
    }

    let now_ts = Utc::now().timestamp();
    if let Some(groups) = fresh_quota.quota_groups {
        for group in groups {
            for bucket in group.buckets {
                let win_lower = bucket.window.to_lowercase();
                let bid_lower = bucket.bucket_id.to_lowercase();
                let is_weekly = win_lower.contains("week")
                    || bid_lower.contains("week")
                    || win_lower.contains("7d")
                    || bid_lower.contains("7d");
                if !is_weekly {
                    continue;
                }

                if bucket.remaining_fraction >= 0.999 {
                    if let Some(cycle_id) = weekly_warmup_cycle_id(&bucket.reset_time, now_ts) {
                        let history_key =
                            format!("{}:{}:weekly:{}", account.email, bucket.bucket_id, cycle_id);
                        let cooldown_secs = warmup_cooldown_secs_for_cycle(&cycle_id);

                        if !check_cooldown(&history_key, cooldown_secs) {
                            let pool_models: Vec<String> =
                                fresh_quota.models.iter().map(|m| m.name.clone()).collect();
                            let model_to_ping = pick_model_for_group(
                                &group.display_name,
                                &bucket.bucket_id,
                                &app_config.scheduled_warmup.monitored_models,
                                &pool_models,
                            );
                            if model_to_ping.is_empty() {
                                continue;
                            }

                            let success = quota::warmup_model_directly(
                                &token,
                                &model_to_ping,
                                &pid,
                                &account.email,
                                100,
                                Some(&account.id),
                                false,
                            )
                            .await;

                            if success {
                                record_warmup_history(&history_key, now_ts);
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pick_model_for_group_never_returns_bare_group_placeholders() {
        let monitored = vec!["claude".to_string(), "gemini".to_string()];
        let pool = vec![
            "gemini-3.8-flash-high".to_string(),
            "gemini-3.8-flash-low".to_string(),
            "claude-sonnet-4-6".to_string(),
            "claude-opus-4-6-thinking".to_string(),
        ];

        let claude_model =
            pick_model_for_group("Claude and GPT models", "3p-weekly", &monitored, &pool);
        assert_ne!(claude_model, "claude");
        assert!(pool.contains(&claude_model));

        let gemini_model =
            pick_model_for_group("Gemini Models", "gemini-weekly", &monitored, &pool);
        assert_ne!(gemini_model, "gemini");
        assert_eq!(gemini_model, "gemini-3.8-flash-low");
    }

    #[test]
    fn test_pick_model_for_group_honors_present_monitored_and_skips_retired() {
        let pool = vec![
            "gemini-4-neon-high".to_string(),
            "claude-opus-4-6-thinking".to_string(),
        ];

        // Present monitored model is honored
        let explicit = pick_model_for_group(
            "Claude and GPT models",
            "3p-weekly",
            &["claude-opus-4-6-thinking".to_string()],
            &pool,
        );
        assert_eq!(explicit, "claude-opus-4-6-thinking");

        // Retired monitored model not in pool falls back to an active pool model
        let fallback_gemini = pick_model_for_group(
            "Gemini Models",
            "gemini-weekly",
            &["gemini-3.1-pro-high".to_string()],
            &pool,
        );
        assert_eq!(fallback_gemini, "gemini-4-neon-high");
    }

    #[test]
    fn test_pick_model_for_group_skips_flash_lite_for_weekly_warmup() {
        // Even if flash-lite is in monitored_models and pool, weekly warmup must pick a real
        // quota-deducting Gemini model so the 7-day rolling timer freezes reliably.
        let pool_g4 = vec![
            "gemini-3.5-flash-lite".to_string(),
            "gemini-4-hydrogen-low".to_string(),
            "gemini-4-neon-low".to_string(),
        ];
        let picked_g4 = pick_model_for_group(
            "Gemini Models",
            "gemini-weekly",
            &["gemini-3.5-flash-lite".to_string()],
            &pool_g4,
        );
        assert_eq!(picked_g4, "gemini-4-hydrogen-low");

        // When only flash-lite + flash-tiered + carbon-high exist, prefer flash-tiered over flash-lite & carbon
        let pool_tiered = vec![
            "gemini-3.5-flash-lite".to_string(),
            "gemini-4-carbon-high".to_string(),
            "gemini-3.8-flash-tiered".to_string(),
        ];
        let picked_tiered =
            pick_model_for_group("Gemini Models", "gemini-weekly", &[], &pool_tiered);
        assert_eq!(picked_tiered, "gemini-3.8-flash-tiered");

        // If an account literally only has flash-lite, still degrade gracefully instead of empty
        let pool_only_lite = vec!["gemini-3.5-flash-lite".to_string()];
        let picked_only_lite =
            pick_model_for_group("Gemini Models", "gemini-weekly", &[], &pool_only_lite);
        assert_eq!(picked_only_lite, "gemini-3.5-flash-lite");
    }

    #[test]
    fn parse_reset_time_ts_supports_rfc3339_and_slash_or_dash_utc_formats() {
        let expected_ts = DateTime::parse_from_rfc3339("2026-04-20T12:30:45Z")
            .unwrap()
            .timestamp();

        assert_eq!(
            parse_reset_time_ts("2026-04-20T12:30:45Z"),
            Some(expected_ts)
        );
        assert_eq!(
            parse_reset_time_ts("  2026-04-20T20:30:45+08:00 "),
            Some(expected_ts)
        );
        assert_eq!(
            parse_reset_time_ts("2026/04/20 12:30:45"),
            Some(expected_ts)
        );
        assert_eq!(
            parse_reset_time_ts("2026-04-20 12:30:45"),
            Some(expected_ts)
        );
        assert_eq!(
            parse_reset_time_ts("2026/04/20 12:30:45 +0000"),
            Some(expected_ts)
        );

        let expected_hm_ts = DateTime::parse_from_rfc3339("2026-04-20T12:30:00Z")
            .unwrap()
            .timestamp();
        assert_eq!(
            parse_reset_time_ts("2026/04/20 12:30"),
            Some(expected_hm_ts)
        );
        assert_eq!(
            parse_reset_time_ts("2026-04-20 12:30"),
            Some(expected_hm_ts)
        );

        assert_eq!(parse_reset_time_ts(""), None);
        assert_eq!(parse_reset_time_ts("   "), None);
        assert_eq!(parse_reset_time_ts("TBD"), None);
    }

    #[test]
    fn weekly_warmup_cycle_id_distinguishes_cold_start_elapsed_future_and_unparseable() {
        let reset_ts = DateTime::parse_from_rfc3339("2026-04-20T12:30:45Z")
            .unwrap()
            .timestamp();

        // Legitimate empty cold start
        assert_eq!(
            weekly_warmup_cycle_id("", reset_ts - 10_000),
            Some("initial".to_string())
        );
        assert_eq!(
            weekly_warmup_cycle_id("   ", reset_ts - 10_000),
            Some("initial".to_string())
        );

        // Future timestamp (both RFC3339 and slash UTC format) stays gated
        assert_eq!(
            weekly_warmup_cycle_id("2026/04/20 12:30:45", reset_ts - 61),
            None
        );
        assert_eq!(
            weekly_warmup_cycle_id("2026-04-20T12:30:45Z", reset_ts - 61),
            None
        );

        // Within 60s buffer or elapsed triggers with cycle timestamp
        assert_eq!(
            weekly_warmup_cycle_id("2026/04/20 12:30:45", reset_ts - 60),
            Some(reset_ts.to_string())
        );
        assert_eq!(
            weekly_warmup_cycle_id("2026-04-20T12:30:45Z", reset_ts + 5),
            Some(reset_ts.to_string())
        );

        // Non-empty malformed strings must never trigger premature cold-start warmups
        assert_eq!(weekly_warmup_cycle_id("2026/99/99 invalid", reset_ts), None);
        assert_eq!(weekly_warmup_cycle_id("pending", reset_ts), None);
    }

    #[test]
    fn weekly_warmup_cycle_id_detects_rolling_7d_unactivated_and_ignores_frozen_countdown() {
        let now_ts = DateTime::parse_from_rfc3339("2026-12-01T14:00:00Z")
            .unwrap()
            .timestamp();

        // Exactly now + 7d (Google Gemini 4 rolling unactivated timer) -> triggers "rolling"
        let rolling_7d = DateTime::from_timestamp(now_ts + 7 * 86_400, 0)
            .unwrap()
            .to_rfc3339();
        assert_eq!(
            weekly_warmup_cycle_id(&rolling_7d, now_ts),
            Some("rolling".to_string())
        );

        // Slightly under 7d within 3-minute tolerance (now + 7d - 120s) -> still triggers "rolling"
        let rolling_near = DateTime::from_timestamp(now_ts + 7 * 86_400 - 120, 0)
            .unwrap()
            .to_rfc3339();
        assert_eq!(
            weekly_warmup_cycle_id(&rolling_near, now_ts),
            Some("rolling".to_string())
        );

        // Activated timer counting down (e.g. 6d 23h 50m remaining, > 3min elapsed) -> gated (None)
        let activated_countdown = DateTime::from_timestamp(now_ts + 7 * 86_400 - 600, 0)
            .unwrap()
            .to_rfc3339();
        assert_eq!(weekly_warmup_cycle_id(&activated_countdown, now_ts), None);

        // Cooldown separation: cold-start/rolling uses 1h, concrete cycle uses 6d
        assert_eq!(warmup_cooldown_secs_for_cycle("rolling"), 3_600);
        assert_eq!(warmup_cooldown_secs_for_cycle("initial"), 3_600);
        assert_eq!(warmup_cooldown_secs_for_cycle("1796133600"), 6 * 86_400);
    }

    #[test]
    fn should_live_fetch_for_warmup_prunes_fresh_mid_cycle_accounts() {
        use crate::models::quota::{QuotaBucket, QuotaData, QuotaGroup};

        let now_ts = 1_796_200_000_i64;
        let mid_cycle_reset = DateTime::from_timestamp(now_ts + 4 * 86_400, 0)
            .unwrap()
            .to_rfc3339();
        let rolling_reset = DateTime::from_timestamp(now_ts + 7 * 86_400, 0)
            .unwrap()
            .to_rfc3339();
        let imminent_reset = DateTime::from_timestamp(now_ts + 120, 0)
            .unwrap()
            .to_rfc3339();

        // Missing quota -> live fetch
        assert!(should_live_fetch_for_warmup(None, now_ts));

        // Fresh mid-cycle account -> pruned (no wasted API calls)
        let mut fresh_mid = QuotaData::new();
        fresh_mid.last_updated = now_ts - 120;
        fresh_mid.quota_groups = Some(vec![QuotaGroup {
            display_name: "Gemini Models".to_string(),
            description: None,
            buckets: vec![QuotaBucket {
                bucket_id: "gemini-weekly".to_string(),
                window: "weekly".to_string(),
                remaining_fraction: 0.85,
                reset_time: mid_cycle_reset.clone(),
                observed_at: None,
                cycle_tokens: None,
                display_name: None,
                description: None,
            }],
        }]);
        assert!(!should_live_fetch_for_warmup(Some(&fresh_mid), now_ts));

        // Stale cache (>= 15 min) -> live fetch
        let mut stale_mid = fresh_mid.clone();
        stale_mid.last_updated = now_ts - 16 * 60;
        assert!(should_live_fetch_for_warmup(Some(&stale_mid), now_ts));

        // Fresh cache BUT rolling unactivated 100% -> live fetch immediately
        let mut rolling = fresh_mid.clone();
        rolling.quota_groups.as_mut().unwrap()[0].buckets[0].remaining_fraction = 1.0;
        rolling.quota_groups.as_mut().unwrap()[0].buckets[0].reset_time = rolling_reset;
        assert!(should_live_fetch_for_warmup(Some(&rolling), now_ts));

        // Fresh cache BUT reset within 5 min -> live fetch
        let mut imminent = fresh_mid.clone();
        imminent.quota_groups.as_mut().unwrap()[0].buckets[0].reset_time = imminent_reset;
        assert!(should_live_fetch_for_warmup(Some(&imminent), now_ts));
    }
}
