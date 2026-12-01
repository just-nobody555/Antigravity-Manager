import { type Account, getAccountTier } from '../types/account';
import { extractGroupQuotaPercentage, findQuotaModel } from './modelCategory';

export type AccountTierType = ReturnType<typeof getAccountTier>;

export interface CategoryQuotaBreakdown {
    effective5h: number;
    weekly: number | null;
    effectiveMin: number;
}

/**
 * Determine whether an account's target model category is genuinely forbidden.
 * A single retired or niche forbidden model (e.g. `gemini-4-argon`) must NOT
 * disqualify a healthy account that still has active non-forbidden models in
 * that category.
 */
export function isCategoryCompletelyForbidden(
    account: Account,
    category: 'gemini' | 'claude',
): boolean {
    const forbidden = (account.forbidden_models || [])
        .map(m => m.trim().toLowerCase())
        .filter(Boolean);
    if (forbidden.length === 0) return false;

    const forbiddenSet = new Set(forbidden);
    if (category === 'gemini' && forbiddenSet.has('gemini')) return true;
    if (
        category === 'claude'
        && (forbiddenSet.has('claude') || forbiddenSet.has('3p') || forbiddenSet.has('third_party'))
    ) {
        return true;
    }

    const activeCategoryModels = (account.quota?.models || [])
        .map(m => (m?.name || '').trim().toLowerCase())
        .filter(name => {
            if (!name || name.includes('-disabled') || name.endsWith('_disabled')) return false;
            if (category === 'gemini') {
                return name.startsWith('gemini-') && !name.includes('image') && !name.includes('imagen');
            }
            return name.startsWith('claude') || name.startsWith('gpt');
        });

    if (activeCategoryModels.length === 0) {
        // Without an active model list, fall back to conservative substring match
        return forbidden.some(m => (category === 'gemini' ? m.includes('gemini') : m.includes('claude')));
    }

    return activeCategoryModels.every(modelName => forbiddenSet.has(modelName));
}

/**
 * Extract true dual-window usable quota (bottleneck min(5h, weekly)) for BestAccounts ranking.
 */
export function getCategoryEffectiveQuota(
    category: 'gemini' | 'claude',
    account: Account,
): CategoryQuotaBreakdown {
    if (category === 'claude') {
        const hasClaude = account.quota?.models?.some(m => {
            const n = (m?.name || '').toLowerCase();
            return !n.includes('-disabled') && !n.endsWith('_disabled') && !(m as { disabled?: boolean })?.disabled && (n.startsWith('claude') || n.startsWith('gpt'));
        });
        if (!hasClaude) {
            return { effective5h: 0, weekly: null, effectiveMin: 0 };
        }
    }

    const weeklyGroup = extractGroupQuotaPercentage(account.quota, category, 'weekly');
    // Google blocks requests around <= 1.5% (rounds to <= 1%); treat as exhausted bottleneck.
    if (weeklyGroup !== null && weeklyGroup <= 1) {
        return { effective5h: 0, weekly: weeklyGroup, effectiveMin: 0 };
    }

    const fiveHourGroup = extractGroupQuotaPercentage(account.quota, category, '5h');
    if (fiveHourGroup !== null) {
        const effective5h = fiveHourGroup <= 1 ? 0 : fiveHourGroup;
        const effectiveMin = weeklyGroup !== null ? Math.min(effective5h, weeklyGroup) : effective5h;
        return { effective5h, weekly: weeklyGroup, effectiveMin };
    }

    if (weeklyGroup !== null) {
        return { effective5h: weeklyGroup, weekly: weeklyGroup, effectiveMin: weeklyGroup };
    }

    // Fallback to models list when quota_groups is absent
    let fallbackPct = 0;
    if (category === 'gemini') {
        const g4 = account.quota?.models?.find(m => {
            const n = (m?.name || '').toLowerCase();
            return n.startsWith('gemini-4-') && !n.includes('-disabled') && !n.endsWith('_disabled');
        });
        fallbackPct = g4?.percentage
            ?? findQuotaModel(account.quota?.models, 'gemini-pro')?.percentage
            ?? findQuotaModel(account.quota?.models, 'gemini-flash')?.percentage
            ?? 0;
    } else {
        fallbackPct = findQuotaModel(account.quota?.models, 'claude')?.percentage ?? 0;
    }

    return { effective5h: fallbackPct, weekly: null, effectiveMin: fallbackPct };
}

/**
 * Deterministic rank score for BestAccounts recommendations:
 * 1. Tier strictly ordered: ULTRA (200_000) > ENTERPRISE (150_000) > PRO (100_000) > PLUS (50_000) > FREE (0)
 * 2. Effective bottleneck quota min(5h, weekly) * 100 (0..10_000)
 * 3. Remaining weekly reserve tie-breaker (0..100)
 */
export function computeBestAccountRankScore(
    tier: AccountTierType,
    effectiveMin: number,
    weekly: number | null,
): number {
    const tierScore = tier === 'ultra'
        ? 200_000
        : tier === 'enterprise'
            ? 150_000
            : tier === 'pro'
                ? 100_000
                : tier === 'plus'
                    ? 50_000
                    : 0;
    const clampedMin = Math.max(0, Math.min(100, Math.round(effectiveMin)));
    const clampedWeekly = Math.max(0, Math.min(100, Math.round(weekly ?? clampedMin)));
    return tierScore + clampedMin * 100 + clampedWeekly;
}

export function scoreBestAccountCandidate(
    account: Account,
    category: 'gemini' | 'claude',
) {
    const tier = getAccountTier(account);
    const isPaid = tier === 'ultra' || tier === 'pro' || tier === 'plus' || tier === 'enterprise';
    const breakdown = getCategoryEffectiveQuota(category, account);
    const rankScore = computeBestAccountRankScore(tier, breakdown.effectiveMin, breakdown.weekly);
    return {
        tier,
        isPaid,
        quotaVal: breakdown.effectiveMin,
        weeklyVal: breakdown.weekly,
        rankScore,
    };
}
