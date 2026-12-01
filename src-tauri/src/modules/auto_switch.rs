use crate::models::Account;
use crate::models::QuotaData;
use crate::modules::{account, config, logger, process};
use once_cell::sync::Lazy;
use std::sync::Mutex;
use std::time::Instant;

/// 自动热切换防抖/冷却时间：120 秒
const AUTO_SWITCH_COOLDOWN_SECS: u64 = 120;

/// 实测 Google 在剩余比例 <= 1.5% 时即触发硬 429 拒单（与前端 quotaDisplay.ts / token_manager.rs 对齐）
pub const QUOTA_EXHAUSTION_FRACTION_THRESHOLD: f64 = 0.015;

/// 周配额临期优先消耗 (EDF) 检测窗口：24 小时
const WEEKLY_IMMINENT_HORIZON_SECS: i64 = 86_400;

/// 临期优先提权最低健康配额阈值（百分比）：<= 10% 的濒危账号绝不享受 EDF 提权
const IMMINENT_QUOTA_FLOOR: i32 = 10;

/// 切号前候选账号缓存最大新鲜度（秒）：超过此时间在切号前做一次单号实时复核
const CANDIDATE_QUOTA_FRESH_SECS: i64 = 120;

/// 记录上次自动热切换时间戳，避免因瞬时错误或网络波动引发震荡连续换号
static LAST_CLASSIC_AUTO_SWITCH: Lazy<Mutex<Option<Instant>>> = Lazy::new(|| Mutex::new(None));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CategoryWindowSnapshot {
    effective_pct: i32,
    five_hour_pct: Option<i32>,
    weekly_pct: Option<i32>,
    weekly_reset_ts: Option<i64>,
}

fn fraction_to_effective_pct(remaining_fraction: f64) -> i32 {
    if !remaining_fraction.is_finite() || remaining_fraction <= QUOTA_EXHAUSTION_FRACTION_THRESHOLD
    {
        return 0;
    }
    (remaining_fraction * 100.0).round().clamp(0.0, 100.0) as i32
}

fn parse_bucket_reset_ts(reset_time: &str) -> Option<i64> {
    let trimmed = reset_time.trim();
    if trimmed.is_empty() {
        return None;
    }
    chrono::DateTime::parse_from_rfc3339(trimmed)
        .ok()
        .map(|dt| dt.timestamp())
}

fn extract_category_window_snapshot(
    quota: &QuotaData,
    category: &str,
    now_ts: i64,
) -> Option<CategoryWindowSnapshot> {
    let cat = category.to_lowercase();
    let is_claude = cat.contains("claude") || cat.contains("gpt") || cat.contains("third");
    let is_gemini = cat.contains("gemini") || (!is_claude && cat == "gemini");
    if !is_claude && !is_gemini {
        return None;
    }

    let groups = quota.quota_groups.as_ref()?;
    let known_codenames: Vec<String> = quota
        .models
        .iter()
        .filter_map(|m| {
            let nl = m.name.trim().to_lowercase();
            if nl.contains("-disabled") || nl.ends_with("_disabled") {
                None
            } else {
                crate::proxy::common::model_mapping::extract_gemini4_codename(&nl)
            }
        })
        .collect();

    let mut min_unexpired_5h: Option<f64> = None;
    let mut saw_any_5h = false;
    let mut min_unexpired_weekly: Option<f64> = None;
    let mut saw_any_weekly = false;
    let mut earliest_weekly_reset: Option<i64> = None;

    for group in groups {
        if group.dedicated_g4_codename(&known_codenames).is_some() {
            continue;
        }
        let is_3p = group.is_third_party();
        let is_target = if is_claude { is_3p } else { !is_3p };
        if !is_target {
            continue;
        }

        for bucket in &group.buckets {
            let win = format!("{} {}", bucket.window, bucket.bucket_id).to_lowercase();
            let is_weekly = win.contains("week") || win.contains("7d");
            let is_5h = !is_weekly && (win.contains("5h") || win.contains("hour"));

            if is_weekly {
                saw_any_weekly = true;
                if !bucket.is_expired(now_ts) {
                    min_unexpired_weekly = Some(match min_unexpired_weekly {
                        Some(prev) => prev.min(bucket.remaining_fraction),
                        None => bucket.remaining_fraction,
                    });
                    if let Some(ts) = parse_bucket_reset_ts(&bucket.reset_time) {
                        if ts > now_ts {
                            earliest_weekly_reset = Some(match earliest_weekly_reset {
                                Some(prev) => prev.min(ts),
                                None => ts,
                            });
                        }
                    }
                }
            } else if is_5h {
                saw_any_5h = true;
                if !bucket.is_expired(now_ts) {
                    min_unexpired_5h = Some(match min_unexpired_5h {
                        Some(prev) => prev.min(bucket.remaining_fraction),
                        None => bucket.remaining_fraction,
                    });
                }
            }
        }
    }

    let weekly_pct = match min_unexpired_weekly {
        Some(f) => Some(fraction_to_effective_pct(f)),
        None if saw_any_weekly => Some(100),
        None => None,
    };

    let five_hour_pct = match min_unexpired_5h {
        Some(f) => Some(fraction_to_effective_pct(f)),
        None if saw_any_5h => Some(100),
        None => None,
    };

    let effective_pct = match (five_hour_pct, weekly_pct) {
        (Some(h), Some(w)) => h.min(w),
        (Some(h), None) => h,
        (None, Some(w)) => w,
        (None, None) => return None,
    };

    Some(CategoryWindowSnapshot {
        effective_pct,
        five_hour_pct,
        weekly_pct,
        weekly_reset_ts: earliest_weekly_reset,
    })
}

fn infer_fallback_categories(monitored_models: &[String]) -> Vec<&'static str> {
    let mut has_gemini = false;
    let mut has_claude = false;
    for model in monitored_models {
        let lower = model.to_lowercase();
        if lower.contains("claude")
            || lower.contains("gpt")
            || lower.contains("3p")
            || lower.contains("third")
            || lower.contains("opus")
            || lower.contains("sonnet")
            || lower.contains("haiku")
        {
            has_claude = true;
        } else if lower.contains("gemini")
            || lower.contains("flash")
            || lower.contains("pro")
            || lower.contains("imagen")
        {
            has_gemini = true;
        }
    }

    let mut cats = Vec::new();
    if has_gemini {
        cats.push("gemini");
    }
    if has_claude {
        cats.push("claude");
    }
    if cats.is_empty() {
        cats.push("gemini");
    }
    cats
}

/// 提取指定模型大类（Gemini 或 第三方模型/Claude）的有效可用配额百分比 (0-100)
pub fn get_category_percentage(quota: &QuotaData, category: &str) -> Option<i32> {
    let now_ts = chrono::Utc::now().timestamp();
    if let Some(snap) = extract_category_window_snapshot(quota, category, now_ts) {
        return Some(snap.effective_pct);
    }

    let cat = category.to_lowercase();
    let is_claude = cat.contains("claude") || cat.contains("gpt") || cat.contains("third");
    let is_gemini = cat.contains("gemini") || (!is_claude && cat == "gemini");

    // 2. 回退到单模型 models 列表
    if is_gemini {
        if let Some(m) = quota
            .models
            .iter()
            .find(|m| m.name.to_lowercase().contains("gemini-pro"))
        {
            return Some(m.percentage);
        }
        if let Some(m) = quota
            .models
            .iter()
            .find(|m| m.name.to_lowercase().contains("gemini-flash"))
        {
            return Some(m.percentage);
        }
        if let Some(m) = quota
            .models
            .iter()
            .find(|m| m.name.to_lowercase().contains("gemini"))
        {
            return Some(m.percentage);
        }
    } else if is_claude {
        if let Some(m) = quota
            .models
            .iter()
            .find(|m| m.name.to_lowercase().contains("claude"))
        {
            return Some(m.percentage);
        }
        if let Some(m) = quota
            .models
            .iter()
            .find(|m| m.name.to_lowercase().contains("gpt"))
        {
            return Some(m.percentage);
        }
    }

    None
}

/// 查找指定模型在配额中的有效剩余百分比 (0-100)
pub fn find_model_percentage(quota: &QuotaData, model_pattern: &str) -> Option<i32> {
    let pat = model_pattern.to_lowercase();

    // 0. 若为大类分类（gemini 或 claude/third_party），直接按算力池大类聚合计算
    if pat == "gemini" || pat == "claude" || pat == "third_party" || pat == "third" {
        return get_category_percentage(quota, &pat);
    }

    // 1. 双窗口木桶约束检查 (quota_groups 5h + weekly 双向木桶)
    //    若对应分类任一未过期窗口 <= 1.5% 则直接熔断为 0%，否则将分组下界约束到模型百分比上
    let mut group_min_pct: Option<i32> = None;
    if let Some(ref groups) = quota.quota_groups {
        let now_ts = chrono::Utc::now().timestamp();
        let is_gemini_pat = pat.contains("gemini");
        let is_claude_pat = pat.contains("claude") || pat.contains("gpt") || pat.contains("3p");
        let pat_codename = crate::proxy::common::model_mapping::extract_gemini4_codename(&pat);
        let known_codenames: Vec<String> = quota
            .models
            .iter()
            .filter_map(|m| {
                crate::proxy::common::model_mapping::extract_gemini4_codename(
                    &m.name.to_lowercase(),
                )
            })
            .collect();

        for group in groups {
            let group_codename = group.dedicated_g4_codename(&known_codenames);
            let matches_group = if let Some(ref gcode) = group_codename {
                // Dedicated G4 group (e.g. Gemini 4 Argon) only constrains models with that exact codename
                pat_codename.as_deref() == Some(gcode.as_str())
            } else if is_claude_pat {
                group.is_third_party()
            } else if is_gemini_pat {
                !group.is_third_party()
            } else {
                false
            };

            if matches_group {
                for bucket in &group.buckets {
                    let win = format!("{} {}", bucket.window, bucket.bucket_id).to_lowercase();
                    let is_tracked_window = win.contains("week")
                        || win.contains("7d")
                        || win.contains("5h")
                        || win.contains("hour");
                    if is_tracked_window && !bucket.is_expired(now_ts) {
                        let pct = fraction_to_effective_pct(bucket.remaining_fraction);
                        if pct == 0 {
                            return Some(0);
                        }
                        group_min_pct = Some(match group_min_pct {
                            Some(prev) => prev.min(pct),
                            None => pct,
                        });
                    }
                }
            }
        }
    }

    // 2. 查找模型列表中的百分比
    // 2.1 精确匹配
    let model_pct = quota
        .models
        .iter()
        .find(|m| m.name.to_lowercase() == pat)
        // 2.2 子串包含匹配 (如 model_pattern = "gemini-3.8-flash" 匹配 "gemini-3.8-flash-high")
        .or_else(|| {
            quota
                .models
                .iter()
                .find(|m| m.name.to_lowercase().contains(&pat))
        })
        // 2.3 反向包含匹配 (如 model.name = "gemini-3.8-flash" 包含在 "gemini-3.8-flash-tiered" 中)
        .or_else(|| {
            quota
                .models
                .iter()
                .find(|m| pat.contains(&m.name.to_lowercase()))
        })
        .map(|m| m.percentage);

    match (model_pct, group_min_pct) {
        (Some(m), Some(g)) => Some(m.min(g)),
        (Some(m), None) => Some(m),
        (None, _) => None,
    }
}

/// 获取指定账号在当前监控模型集合中的最低有效可用配额百分比（用于活跃账号自适应轮询频率）
pub fn get_active_min_effective_percentage(
    account: &Account,
    monitored_models: &[String],
) -> Option<i32> {
    let q = account.quota.as_ref()?;
    if !monitored_models.is_empty() {
        let mut min_pct: Option<i32> = None;
        for model_id in monitored_models {
            if let Some(pct) = find_model_percentage(q, model_id) {
                min_pct = Some(match min_pct {
                    Some(prev) => prev.min(pct),
                    None => pct,
                });
            }
        }
        if min_pct.is_some() {
            return min_pct;
        }
        for cat in infer_fallback_categories(monitored_models) {
            if let Some(pct) = get_category_percentage(q, cat) {
                min_pct = Some(match min_pct {
                    Some(prev) => prev.min(pct),
                    None => pct,
                });
            }
        }
        return min_pct;
    }
    get_category_percentage(q, "gemini")
}

/// 判断账号是否已被判定为“配额耗尽/不可用”
///
/// * `threshold`: 触发阈值百分比 (0-99)。当监控模型配额 <= threshold 时判定为耗尽
/// * `monitored_models`: 监控模型列表。若非空，任一监控模型低于阈值即判定为耗尽；若为空，则全部核心模型归零才触发
pub fn is_account_depleted(account: &Account, threshold: i32, monitored_models: &[String]) -> bool {
    // 1. 禁用或封禁；验证锁按 until 判断，过期后不再判死。
    if account.disabled
        || account.banned
        || account.is_validation_block_active(chrono::Utc::now().timestamp())
    {
        return true;
    }

    // 2. 无配额数据时不盲目判定为耗尽，避免未初始化时被误切
    let Some(ref q) = account.quota else {
        return false;
    };

    // 3. 403 访问被拒
    if q.is_forbidden {
        return true;
    }

    // 4. 模型级 403：只有所有监控模型都被冻结时才判定整号耗尽；
    //    未配置监控模型时不因单个模型冻结而整号判死。
    if !account.forbidden_models.is_empty()
        && !monitored_models.is_empty()
        && monitored_models
            .iter()
            .all(|model| account.is_model_forbidden(model))
    {
        return true;
    }

    // 5. 用户指定了监控模型：任一监控模型额度 <= threshold 即触发
    if !monitored_models.is_empty() {
        let mut matched_any = false;
        for model_id in monitored_models {
            if let Some(pct) = find_model_percentage(q, model_id) {
                matched_any = true;
                if pct <= threshold {
                    return true;
                }
            }
        }
        if matched_any {
            return false;
        }
        // 所有监控模型均已退市/不在当前账号模型列表时，自动按所属大类回退，防止自动切号静默失明
        for cat in infer_fallback_categories(monitored_models) {
            if let Some(pct) = get_category_percentage(q, cat) {
                if pct <= threshold {
                    return true;
                }
            }
        }
        return false;
    }

    // 6. 默认回退逻辑：未指定监控模型时，优先按 Gemini 双窗口大类判定，再回退到 models
    if let Some(pct) = get_category_percentage(q, "gemini") {
        return pct <= threshold;
    }

    let gemini_models: Vec<_> = q
        .models
        .iter()
        .filter(|m| {
            let name = m.name.to_lowercase();
            name.contains("gemini")
        })
        .collect();

    if !gemini_models.is_empty() {
        let has_available_gemini = gemini_models.iter().any(|m| m.percentage > threshold);
        if !has_available_gemini {
            return true;
        }
    } else if !q.models.is_empty() {
        let has_any = q.models.iter().any(|m| m.percentage > threshold);
        if !has_any {
            return true;
        }
    }

    false
}

/// 在指定时间戳下计算候选账号的优选评分（分值越高越优先，便于单测确定性验证）
///
/// 权重严格分层，低优先级项绝不倒挂高优先级项：
/// 1. 订阅等级梯队：ULTRA (+200_000) > PRO/ENTERPRISE (+100_000) > PLUS (+50_000) > FREE (0)
/// 2. 临期周配额优先消耗 (EDF)：周配额 < 24h 重置且有效余量与周余量均 > 10% 时提权 (+20_000..21_440)
/// 3. 有效可用配额 min(5h, weekly)：0..100 * 100 (0..10_000)
/// 4. 周配额余量破局权重：0..100 * 10 (0..1_000)
/// 5. LRU 闲置微调：0..9（仅作极小平手破局，绝不覆盖配额差异）
pub fn calculate_candidate_score_at(
    account: &Account,
    monitored_models: &[String],
    now_ts: i64,
) -> i64 {
    let mut score: i64 = 0;

    // 1. 订阅等级梯队 (Tier Priority)
    if let Some(ref q) = account.quota {
        if let Some(ref tier) = q.subscription_tier {
            match tier.to_uppercase().as_str() {
                "ULTRA" => score += 200_000,
                "PRO" | "ENTERPRISE" => score += 100_000,
                "PLUS" => score += 50_000,
                _ => {}
            }
        }
    }

    // 2. 有效配额（真木桶 min(5h, weekly)）+ 周配额余量 + 临期周配额优先 (EDF)
    if let Some(ref q) = account.quota {
        let mut effective_sum = 0i64;
        let mut effective_count = 0i64;
        let mut weekly_sum = 0i64;
        let mut weekly_count = 0i64;
        let mut earliest_imminent_weekly_reset: Option<i64> = None;

        let categories_to_inspect = if monitored_models.is_empty() {
            vec!["gemini"]
        } else {
            infer_fallback_categories(monitored_models)
        };

        for cat in &categories_to_inspect {
            if let Some(snap) = extract_category_window_snapshot(q, cat, now_ts) {
                if let Some(w_pct) = snap.weekly_pct {
                    weekly_sum += w_pct as i64;
                    weekly_count += 1;
                }
                if let Some(reset_ts) = snap.weekly_reset_ts {
                    let secs_left = reset_ts - now_ts;
                    if secs_left > 0 && secs_left <= WEEKLY_IMMINENT_HORIZON_SECS {
                        earliest_imminent_weekly_reset = Some(match earliest_imminent_weekly_reset {
                            Some(prev) => prev.min(reset_ts),
                            None => reset_ts,
                        });
                    }
                }
            }
        }

        if !monitored_models.is_empty() {
            for model_id in monitored_models {
                if let Some(pct) = find_model_percentage(q, model_id) {
                    effective_sum += pct as i64;
                    effective_count += 1;
                }
            }
        }

        if effective_count == 0 {
            for cat in &categories_to_inspect {
                if let Some(pct) = get_category_percentage(q, cat) {
                    effective_sum += pct as i64;
                    effective_count += 1;
                }
            }
        }

        let effective_avg = if effective_count > 0 {
            (effective_sum / effective_count).clamp(0, 100)
        } else {
            q.models
                .iter()
                .map(|m| m.percentage)
                .max()
                .unwrap_or(0)
                .clamp(0, 100) as i64
        };

        let weekly_avg = if weekly_count > 0 {
            (weekly_sum / weekly_count).clamp(0, 100)
        } else {
            effective_avg
        };

        score += effective_avg * 100;
        score += weekly_avg * 10;

        if effective_avg > IMMINENT_QUOTA_FLOOR as i64 && weekly_avg > IMMINENT_QUOTA_FLOOR as i64 {
            if let Some(reset_ts) = earliest_imminent_weekly_reset {
                let secs_left = (reset_ts - now_ts).clamp(0, WEEKLY_IMMINENT_HORIZON_SECS);
                let urgency_bonus = (WEEKLY_IMMINENT_HORIZON_SECS - secs_left) / 60;
                score += 20_000 + urgency_bonus;
            }
        }
    }

    // 3. LRU 破局微调（仅在同级同配额时倾向更久未用的账号，绝不倒挂配额）
    let idle_tiebreaker = ((now_ts - account.last_used).max(0) / 3600).min(9);
    score += idle_tiebreaker;

    score
}

/// 计算候选账号的优选评分（分值越高越优先）
pub fn calculate_candidate_score(account: &Account, monitored_models: &[String]) -> i64 {
    calculate_candidate_score_at(account, monitored_models, chrono::Utc::now().timestamp())
}

/// 返回按优选评分降序排列的所有可用候选账号（供自动切号按序尝试与容错降级）
pub fn find_ranked_candidates(
    current_id: &str,
    accounts: &[Account],
    threshold: i32,
    monitored_models: &[String],
) -> Vec<Account> {
    let now = chrono::Utc::now().timestamp();
    let mut ranked: Vec<(i64, Account)> = accounts
        .iter()
        .filter(|acc| {
            acc.id != current_id
                && !acc.disabled
                && !acc.banned
                && !acc.is_validation_block_active(now)
                && !is_account_depleted(acc, threshold, monitored_models)
        })
        .map(|acc| (calculate_candidate_score_at(acc, monitored_models, now), acc.clone()))
        .collect();

    ranked.sort_by(|(score_a, acc_a), (score_b, acc_b)| {
        score_b
            .cmp(score_a)
            .then_with(|| acc_a.id.cmp(&acc_b.id))
    });
    ranked.into_iter().map(|(_, acc)| acc).collect()
}

/// 从所有账号中挑选当前最适合经典款切换的候选账号
pub fn find_best_candidate(
    current_id: &str,
    accounts: &[Account],
    threshold: i32,
    monitored_models: &[String],
) -> Option<Account> {
    find_ranked_candidates(current_id, accounts, threshold, monitored_models)
        .into_iter()
        .next()
}

/// 检查并执行经典款配额耗尽自动热切换
pub async fn check_and_auto_switch_classic(
    proxy_state: &crate::commands::proxy::ProxyServiceState,
    app_handle: Option<&tauri::AppHandle>,
) -> Result<Option<String>, String> {
    // 1. 配置检查
    let Ok(cfg) = config::load_app_config() else {
        return Ok(None);
    };

    let switch_config = if cfg.classic_auto_switch.enabled {
        cfg.classic_auto_switch
    } else if cfg.auto_switch_classic_depleted {
        // 兼容旧版单一布尔字段（改用永不过时的双算力池大类，避免绑定已退市模型）
        crate::models::config::ClassicAutoSwitchConfig {
            enabled: true,
            threshold_percentage: 0,
            monitored_models: vec!["gemini".to_string(), "claude".to_string()],
        }
    } else {
        return Ok(None);
    };

    let threshold = switch_config.threshold_percentage as i32;
    let monitored_models = &switch_config.monitored_models;

    // 2. 冷却时间防震荡检查
    {
        let last_switch = LAST_CLASSIC_AUTO_SWITCH
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(last_time) = *last_switch {
            if last_time.elapsed().as_secs() < AUTO_SWITCH_COOLDOWN_SECS {
                logger::log_info(
                    "[AutoSwitch] Classic auto-switch cooldown active, skipping check.",
                );
                return Ok(None);
            }
        }
    }

    // 3. 仅当经典款正在运行（运行态）时执行热切换
    let classic_running = process::is_antigravity_running(None);
    if !classic_running {
        return Ok(None);
    }

    // 4. 获取经典款当前生效的账号 ID
    let status = account::detect_active_clients_status()?;
    let Some(current_classic_id) = status.classic_account_id else {
        return Ok(None);
    };

    let accounts = account::list_accounts()?;
    let current_acc = accounts.iter().find(|a| a.id == current_classic_id);

    // 5. 判断当前账号是否低于触发阈值
    let is_depleted = match current_acc {
        Some(acc) => is_account_depleted(acc, threshold, monitored_models),
        None => true, // 当前绑定的账号在本地索引不存在，视为异常需切号
    };

    if !is_depleted {
        return Ok(None);
    }

    let current_email = current_acc
        .map(|a| a.email.clone())
        .unwrap_or_else(|| current_classic_id.clone());
    logger::log_warn(&format!(
        "[AutoSwitch] Current classic account {} fell below threshold (<= {}%). Searching for replacement...",
        current_email, threshold
    ));

    // 6. 按优选评分排序候选账号，并在缓存陈旧时做切前单号复核；失败自动顺延下一候选
    let candidates =
        find_ranked_candidates(&current_classic_id, &accounts, threshold, monitored_models);
    if candidates.is_empty() {
        logger::log_warn(
            "[AutoSwitch] All available accounts in pool are depleted! Circuit breaker engaged.",
        );
        return Ok(None);
    }

    let integration = match app_handle {
        Some(h) => crate::modules::integration::SystemManager::Desktop(h.clone()),
        None => crate::modules::integration::SystemManager::Headless,
    };

    let now_ts = chrono::Utc::now().timestamp();
    let mut last_switch_error: Option<String> = None;

    for mut candidate in candidates {
        let is_quota_stale = candidate
            .quota
            .as_ref()
            .map(|q| now_ts.saturating_sub(q.last_updated) > CANDIDATE_QUOTA_FRESH_SECS)
            .unwrap_or(true);

        if is_quota_stale {
            match account::fetch_quota_with_retry(&mut candidate).await {
                Ok(fresh_quota) => {
                    if let Err(e) =
                        account::update_account_quota(&candidate.id, fresh_quota.clone())
                    {
                        logger::log_warn(&format!(
                            "[AutoSwitch] Failed to persist verified quota for candidate {}: {}",
                            candidate.email, e
                        ));
                    }
                    candidate.quota = Some(fresh_quota);
                    if is_account_depleted(&candidate, threshold, monitored_models) {
                        logger::log_warn(&format!(
                            "[AutoSwitch] Candidate {} turned out depleted after live verification, trying next...",
                            candidate.email
                        ));
                        continue;
                    }
                }
                Err(e) => {
                    logger::log_warn(&format!(
                        "[AutoSwitch] Live quota verification failed for candidate {} ({}), trying next...",
                        candidate.email, e
                    ));
                    continue;
                }
            }
        }

        logger::log_info(&format!(
            "[AutoSwitch] Auto-switching classic edition from {} to candidate {} (ID: {})",
            current_email, candidate.email, candidate.id
        ));

        match account::switch_account(&candidate.id, Some("classic"), &integration).await {
            Ok(()) => {
                // 8. 记录冷却锁
                {
                    let mut last_switch = LAST_CLASSIC_AUTO_SWITCH
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    *last_switch = Some(Instant::now());
                }

                // 同步反代（如果已启动，同时涵盖 instance 与 admin_server）
                for tm in proxy_state.active_token_managers().await {
                    let _ = tm.reload_all_accounts().await;
                }

                // 9. 界面与系统通知提醒
                if let Some(handle) = app_handle {
                    use tauri::Emitter;
                    let _ = handle.emit("accounts://switched", ());
                    let _ = crate::modules::tray::update_tray_menus(handle);

                    let msg = format!(
                        "经典款当前账号配额低于预设阈值 ({}%)，已自动为您热切换至 {}",
                        threshold, candidate.email
                    );
                    integration.show_notification("Antigravity 经典款自动热切换", &msg);
                }

                return Ok(Some(candidate.email));
            }
            Err(e) => {
                logger::log_error(&format!(
                    "[AutoSwitch] Failed to switch classic account to {} ({}): {}. Trying next candidate...",
                    candidate.email, candidate.id, e
                ));
                last_switch_error = Some(e);
            }
        }
    }

    if let Some(err) = last_switch_error {
        return Err(err);
    }

    logger::log_warn(
        "[AutoSwitch] All candidates failed pre-switch verification! Circuit breaker engaged.",
    );
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::quota::{ModelQuota, QuotaBucket, QuotaData, QuotaGroup};
    use crate::models::{Account, TokenData};

    fn make_test_account(
        id: &str,
        email: &str,
        flash_pct: i32,
        claude_pct: i32,
        tier: Option<&str>,
    ) -> Account {
        let mut q = QuotaData::new();
        q.subscription_tier = tier.map(String::from);
        q.models.push(ModelQuota {
            name: "gemini-3.8-flash".to_string(),
            percentage: flash_pct,
            reset_time: "".to_string(),
            display_name: None,
            supports_images: None,
            supports_thinking: None,
            thinking_budget: None,
            recommended: None,
            max_tokens: None,
            max_output_tokens: None,
            model: None,
            supported_mime_types: None,
        });
        q.models.push(ModelQuota {
            name: "claude-sonnet-4-6".to_string(),
            percentage: claude_pct,
            reset_time: "".to_string(),
            display_name: None,
            supports_images: None,
            supports_thinking: None,
            thinking_budget: None,
            recommended: None,
            max_tokens: None,
            max_output_tokens: None,
            model: None,
            supported_mime_types: None,
        });

        let mut acc = Account::new(
            id.to_string(),
            email.to_string(),
            TokenData::new(
                "test_access".to_string(),
                "test_refresh".to_string(),
                3600,
                Some(email.to_string()),
                None,
                None,
                false,
                None,
            ),
        );
        acc.quota = Some(q);
        acc.last_used = 1000;
        acc
    }

    #[test]
    fn test_is_account_depleted_with_custom_threshold() {
        let acc = make_test_account("acc1", "a1@test.com", 15, 80, None);
        let monitored = vec!["gemini-3.8-flash".to_string()];

        // 阈值 20%: 15% <= 20% -> 判定为耗尽
        assert!(is_account_depleted(&acc, 20, &monitored));

        // 阈值 10%: 15% > 10% -> 未耗尽
        assert!(!is_account_depleted(&acc, 10, &monitored));
    }

    #[test]
    fn test_is_account_depleted_specific_model_trigger() {
        let acc = make_test_account("acc1", "a1@test.com", 90, 5, None);

        // 如果用户只监控 claude，5% <= 10% -> 触发耗尽
        let monitored_claude = vec!["claude".to_string()];
        assert!(is_account_depleted(&acc, 10, &monitored_claude));

        // 如果用户只监控 flash，90% > 10% -> 不触发
        let monitored_flash = vec!["gemini-3.8-flash".to_string()];
        assert!(!is_account_depleted(&acc, 10, &monitored_flash));
    }

    #[test]
    fn test_is_account_depleted_model_forbidden_only_when_all_monitored_models_frozen() {
        let mut acc = make_test_account("acc1", "a1@test.com", 90, 90, None);
        acc.forbidden_models.insert("gemini-3.8-flash".to_string());

        // 只监控被冻结的 Gemini 模型 -> 耗尽
        assert!(is_account_depleted(
            &acc,
            10,
            &["gemini-3.8-flash".to_string()]
        ));
        // 监控未被冻结的 Claude -> 不判死
        assert!(!is_account_depleted(&acc, 10, &["claude".to_string()]));
        // 同时监控两者：并非全部冻结 -> 不整号判死
        assert!(!is_account_depleted(
            &acc,
            10,
            &["gemini-3.8-flash".to_string(), "claude".to_string()]
        ));
    }

    #[test]
    fn test_find_best_candidate_satisfies_threshold() {
        let current = make_test_account("current", "cur@test.com", 5, 5, None);
        // candidate 1 has low claude (8%), so with threshold 10% it's depleted for claude
        let cand1 = make_test_account("cand1", "c1@test.com", 80, 8, Some("PRO"));
        // candidate 2 has both high (60%, 70%)
        let cand2 = make_test_account("cand2", "c2@test.com", 60, 70, Some("FREE"));

        let monitored = vec!["claude".to_string()];
        let accounts = vec![current, cand1, cand2.clone()];

        let best = find_best_candidate("current", &accounts, 10, &monitored);
        assert!(best.is_some());
        assert_eq!(best.unwrap().id, "cand2");
    }

    #[test]
    fn test_calculate_candidate_score_tier_hierarchy() {
        let monitored = vec!["claude".to_string()];
        let ultra = make_test_account("u", "u@test.com", 50, 50, Some("ULTRA"));
        let pro = make_test_account("p", "p@test.com", 50, 50, Some("PRO"));
        let enterprise = make_test_account("e", "e@test.com", 50, 50, Some("ENTERPRISE"));
        let plus = make_test_account("pl", "pl@test.com", 50, 50, Some("PLUS"));
        let free = make_test_account("f", "f@test.com", 50, 50, Some("FREE"));

        let s_ultra = calculate_candidate_score(&ultra, &monitored);
        let s_pro = calculate_candidate_score(&pro, &monitored);
        let s_ent = calculate_candidate_score(&enterprise, &monitored);
        let s_plus = calculate_candidate_score(&plus, &monitored);
        let s_free = calculate_candidate_score(&free, &monitored);

        assert!(s_ultra > s_pro);
        assert_eq!(s_pro, s_ent);
        assert!(s_pro > s_plus);
        assert!(s_plus > s_free);
    }

    #[test]
    fn test_is_account_depleted_category_gemini_and_claude() {
        let acc = make_test_account("acc1", "a1@test.com", 8, 90, None);

        // 监控 gemini (此时 flash 为 8%)，阈值 10% -> 触发耗尽
        assert!(is_account_depleted(&acc, 10, &["gemini".to_string()]));

        // 监控 claude (此时 claude 为 90%)，阈值 10% -> 未耗尽
        assert!(!is_account_depleted(&acc, 10, &["claude".to_string()]));

        // 两者都监控，任一低于阈值即触发 -> 触发耗尽
        assert!(is_account_depleted(
            &acc,
            10,
            &["gemini".to_string(), "claude".to_string()]
        ));
    }

    #[test]
    fn test_is_account_depleted_with_empty_models_quota_groups_fallback() {
        // 当 q.models 为空时，通过 q.quota_groups 回退判定
        let mut q = QuotaData::new();
        q.quota_groups = Some(vec![QuotaGroup {
            display_name: "Gemini Models".to_string(),
            description: None,
            buckets: vec![
                QuotaBucket {
                    bucket_id: "gemini-5h".to_string(),
                    window: "5h".to_string(),
                    remaining_fraction: 0.05, // 5% <= 10% 耗尽阈值
                    reset_time: "".to_string(),
                    observed_at: None,
                    cycle_tokens: None,
                    display_name: None,
                    description: None,
                },
                QuotaBucket {
                    bucket_id: "gemini-weekly".to_string(),
                    window: "weekly".to_string(),
                    remaining_fraction: 0.80,
                    reset_time: "".to_string(),
                    observed_at: None,
                    cycle_tokens: None,
                    display_name: None,
                    description: None,
                },
            ],
        }]);

        let mut acc = Account::new(
            "acc_empty_models".to_string(),
            "empty@test.com".to_string(),
            TokenData::new(
                "test_access".to_string(),
                "test_refresh".to_string(),
                3600,
                Some("empty@test.com".to_string()),
                None,
                None,
                false,
                None,
            ),
        );
        acc.quota = Some(q);

        // 默认监控空列表时使用 gemini 类别，5% <= 10% -> 耗尽
        assert!(is_account_depleted(&acc, 10, &[]));

        // 监控 gemini，5% <= 10% -> 耗尽
        assert!(is_account_depleted(&acc, 10, &["gemini".to_string()]));

        // 阈值降至 3% 时，5% > 3% -> 未耗尽
        assert!(!is_account_depleted(&acc, 3, &["gemini".to_string()]));
    }

    #[test]
    fn test_find_model_percentage_isolates_dedicated_g4_argon_and_matches_3p_bucket_id() {
        let now = chrono::Utc::now().timestamp();
        let future_reset = chrono::DateTime::from_timestamp(now + 7200, 0)
            .unwrap()
            .to_rfc3339();
        let mut q = QuotaData::new();
        q.models = vec![
            crate::models::quota::ModelQuota {
                name: "gemini-4-neon".to_string(),
                percentage: 85,
                reset_time: future_reset.clone(),
                display_name: None,
                supports_images: None,
                supports_thinking: None,
                thinking_budget: None,
                recommended: None,
                max_tokens: None,
                max_output_tokens: None,
                model: None,
                supported_mime_types: None,
            },
            crate::models::quota::ModelQuota {
                name: "claude-opus-5-5-high".to_string(),
                percentage: 70,
                reset_time: future_reset.clone(),
                display_name: None,
                supports_images: None,
                supports_thinking: None,
                thinking_budget: None,
                recommended: None,
                max_tokens: None,
                max_output_tokens: None,
                model: None,
                supported_mime_types: None,
            },
        ];
        q.quota_groups = Some(vec![
            QuotaGroup {
                display_name: "Gemini Models".to_string(),
                description: None,
                buckets: vec![QuotaBucket {
                    bucket_id: "gemini-weekly".to_string(),
                    window: "weekly".to_string(),
                    remaining_fraction: 0.85,
                    reset_time: future_reset.clone(),
                    observed_at: None,
                    cycle_tokens: None,
                    display_name: None,
                    description: None,
                }],
            },
            QuotaGroup {
                display_name: "Gemini 4 Argon".to_string(),
                description: None,
                buckets: vec![QuotaBucket {
                    bucket_id: "gemini-argon-wtu-weekly".to_string(),
                    window: "weekly".to_string(),
                    remaining_fraction: 0.0,
                    reset_time: future_reset.clone(),
                    observed_at: None,
                    cycle_tokens: None,
                    display_name: None,
                    description: None,
                }],
            },
            QuotaGroup {
                display_name: "Third Party Pool".to_string(),
                description: None,
                buckets: vec![QuotaBucket {
                    bucket_id: "3p-weekly".to_string(),
                    window: "weekly".to_string(),
                    remaining_fraction: 0.0,
                    reset_time: future_reset,
                    observed_at: None,
                    cycle_tokens: None,
                    display_name: None,
                    description: None,
                }],
            },
        ]);

        // Zeroed Argon group must NOT zero out gemini-4-neon
        assert_eq!(find_model_percentage(&q, "gemini-4-neon"), Some(85));
        // Exhausted 3p-weekly bucket (matched via bucket_id even without "claude" in display_name) MUST zero out claude
        assert_eq!(find_model_percentage(&q, "claude-opus-5-5-high"), Some(0));
    }

    fn make_dual_window_account(
        id: &str,
        email: &str,
        tier: &str,
        five_hour_frac: f64,
        five_hour_reset: &str,
        weekly_frac: f64,
        weekly_reset: &str,
        last_used: i64,
    ) -> Account {
        let mut q = QuotaData::new();
        q.subscription_tier = Some(tier.to_string());
        q.models = vec![ModelQuota {
            name: "gemini-4-neon-high".to_string(),
            percentage: (five_hour_frac.min(weekly_frac) * 100.0).round() as i32,
            reset_time: five_hour_reset.to_string(),
            display_name: None,
            supports_images: None,
            supports_thinking: None,
            thinking_budget: None,
            recommended: None,
            max_tokens: None,
            max_output_tokens: None,
            model: None,
            supported_mime_types: None,
        }];
        q.quota_groups = Some(vec![QuotaGroup {
            display_name: "Gemini Models".to_string(),
            description: None,
            buckets: vec![
                QuotaBucket {
                    bucket_id: "gemini-5h".to_string(),
                    window: "5h".to_string(),
                    remaining_fraction: five_hour_frac,
                    reset_time: five_hour_reset.to_string(),
                    observed_at: None,
                    cycle_tokens: None,
                    display_name: None,
                    description: None,
                },
                QuotaBucket {
                    bucket_id: "gemini-weekly".to_string(),
                    window: "weekly".to_string(),
                    remaining_fraction: weekly_frac,
                    reset_time: weekly_reset.to_string(),
                    observed_at: None,
                    cycle_tokens: None,
                    display_name: None,
                    description: None,
                },
            ],
        }]);

        let mut acc = Account::new(
            id.to_string(),
            email.to_string(),
            TokenData::new(
                "at".to_string(),
                "rt".to_string(),
                3600,
                Some(email.to_string()),
                None,
                None,
                false,
                None,
            ),
        );
        acc.quota = Some(q);
        acc.last_used = last_used;
        acc
    }

    #[test]
    fn test_dual_window_bottleneck_respects_weekly_and_1_5pct_cutoff() {
        let now = chrono::Utc::now().timestamp();
        let future_5h = chrono::DateTime::from_timestamp(now + 3600, 0)
            .unwrap()
            .to_rfc3339();
        let future_week = chrono::DateTime::from_timestamp(now + 4 * 86_400, 0)
            .unwrap()
            .to_rfc3339();

        // Weekly at 6% while 5h is 100%: with threshold 10%, MUST trigger depletion
        let acc_low_week = make_dual_window_account(
            "a1",
            "a1@test.com",
            "PRO",
            1.0,
            &future_5h,
            0.06,
            &future_week,
            now - 3600,
        );
        assert_eq!(
            get_category_percentage(acc_low_week.quota.as_ref().unwrap(), "gemini"),
            Some(6)
        );
        assert!(is_account_depleted(
            &acc_low_week,
            10,
            &["gemini".to_string()]
        ));

        // 5h at 0.8% (<= 1.5% Google hard 429 cutoff) while weekly is 80%: MUST read 0% and trigger even at threshold=0
        let acc_cutoff_5h = make_dual_window_account(
            "a2",
            "a2@test.com",
            "PRO",
            0.008,
            &future_5h,
            0.80,
            &future_week,
            now - 3600,
        );
        assert_eq!(
            get_category_percentage(acc_cutoff_5h.quota.as_ref().unwrap(), "gemini"),
            Some(0)
        );
        assert!(is_account_depleted(
            &acc_cutoff_5h,
            0,
            &["gemini".to_string()]
        ));

        // Specific model with weekly at 1.2% (<= 1.5%) and 5h at 100%: MUST return 0%
        let acc_cutoff_week = make_dual_window_account(
            "a3",
            "a3@test.com",
            "PRO",
            1.0,
            &future_5h,
            0.012,
            &future_week,
            now - 3600,
        );
        assert_eq!(
            find_model_percentage(acc_cutoff_week.quota.as_ref().unwrap(), "gemini-4-neon-high"),
            Some(0)
        );
    }

    #[test]
    fn test_expired_5h_bucket_recovers_instead_of_falling_back_to_stale_models() {
        let now = chrono::Utc::now().timestamp();
        let past_5h = chrono::DateTime::from_timestamp(now - 60, 0)
            .unwrap()
            .to_rfc3339();
        let future_week = chrono::DateTime::from_timestamp(now + 4 * 86_400, 0)
            .unwrap()
            .to_rfc3339();

        let mut acc = make_dual_window_account(
            "expired5h",
            "exp@test.com",
            "PRO",
            0.0,
            &past_5h,
            0.75,
            &future_week,
            now - 3600,
        );
        // Stale models snapshot still shows 0%
        acc.quota.as_mut().unwrap().models[0].percentage = 0;

        assert_eq!(
            get_category_percentage(acc.quota.as_ref().unwrap(), "gemini"),
            Some(75)
        );
        assert!(!is_account_depleted(&acc, 3, &["gemini".to_string()]));
    }

    #[test]
    fn test_retired_monitored_models_fall_back_to_category_check() {
        let now = chrono::Utc::now().timestamp();
        let future_5h = chrono::DateTime::from_timestamp(now + 3600, 0)
            .unwrap()
            .to_rfc3339();
        let future_week = chrono::DateTime::from_timestamp(now + 4 * 86_400, 0)
            .unwrap()
            .to_rfc3339();

        let acc = make_dual_window_account(
            "g4",
            "g4@test.com",
            "PRO",
            0.0,
            &future_5h,
            0.50,
            &future_week,
            now - 3600,
        );
        // Legacy retired models absent from q.models must fall back to "gemini" category
        let retired = vec![
            "gemini-3.8-flash".to_string(),
            "gemini-3.1-pro-high".to_string(),
        ];
        assert!(is_account_depleted(&acc, 3, &retired));
    }

    #[test]
    fn test_candidate_scoring_prioritizes_weekly_reserve_and_edf_without_idle_inversion() {
        let now = chrono::Utc::now().timestamp();
        let future_5h = chrono::DateTime::from_timestamp(now + 3600, 0)
            .unwrap()
            .to_rfc3339();
        let week_6d = chrono::DateTime::from_timestamp(now + 6 * 86_400, 0)
            .unwrap()
            .to_rfc3339();
        let week_12h = chrono::DateTime::from_timestamp(now + 12 * 3600, 0)
            .unwrap()
            .to_rfc3339();

        let monitored = vec!["gemini".to_string()];

        // Account A: dying weekly (6%), full 5h (100%), idle 100h
        let dying_week = make_dual_window_account(
            "dying",
            "dying@test.com",
            "PRO",
            1.0,
            &future_5h,
            0.06,
            &week_6d,
            now - 100 * 3600,
        );
        // Account B: low 5h (20%), full weekly (100%), idle 100h
        let low_5h = make_dual_window_account(
            "low5h",
            "low5h@test.com",
            "PRO",
            0.20,
            &future_5h,
            1.0,
            &week_6d,
            now - 100 * 3600,
        );
        // Account C: healthy (100% 5h, 100% weekly), recently used (5h idle)
        let fresh_full = make_dual_window_account(
            "full",
            "full@test.com",
            "PRO",
            1.0,
            &future_5h,
            1.0,
            &week_6d,
            now - 5 * 3600,
        );
        // Account D: healthy imminent weekly (80% 5h, 60% weekly, resets in 12h -> EDF boost!)
        let imminent_healthy = make_dual_window_account(
            "edf",
            "edf@test.com",
            "PRO",
            0.80,
            &future_5h,
            0.60,
            &week_12h,
            now - 2 * 3600,
        );
        // Account E: endangered imminent weekly (100% 5h, 8% weekly, resets in 12h -> NO EDF boost!)
        let imminent_endangered = make_dual_window_account(
            "endangered",
            "endangered@test.com",
            "PRO",
            1.0,
            &future_5h,
            0.08,
            &week_12h,
            now - 100 * 3600,
        );

        let s_dying = calculate_candidate_score_at(&dying_week, &monitored, now);
        let s_low5h = calculate_candidate_score_at(&low_5h, &monitored, now);
        let s_full = calculate_candidate_score_at(&fresh_full, &monitored, now);
        let s_edf = calculate_candidate_score_at(&imminent_healthy, &monitored, now);
        let s_endangered = calculate_candidate_score_at(&imminent_endangered, &monitored, now);

        assert!(
            s_full > s_dying,
            "full ({}) must beat dying weekly ({})",
            s_full,
            s_dying
        );
        assert!(
            s_full > s_low5h,
            "full ({}) must beat low 5h ({})",
            s_full,
            s_low5h
        );
        assert!(
            s_full > s_endangered,
            "full ({}) must beat endangered imminent ({})",
            s_full,
            s_endangered
        );
        assert!(
            s_edf > s_full,
            "healthy EDF ({}) must beat distant full ({})",
            s_edf,
            s_full
        );
    }
}
