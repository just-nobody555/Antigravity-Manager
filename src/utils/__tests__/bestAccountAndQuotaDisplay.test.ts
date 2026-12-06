/**
 * Standalone regression tests for BestAccounts ranking/filtering and
 * rolling 7-day unactivated weekly quota detection.
 *
 * Run: npx tsx src/utils/__tests__/bestAccountAndQuotaDisplay.test.ts
 */
import type { Account } from '../../types/account';
import {
    computeBestAccountRankScore,
    getCategoryEffectiveQuota,
    isCategoryCompletelyForbidden,
    scoreBestAccountCandidate,
} from '../bestAccountRank';
import {
    getGroupQuotaSummaries,
    isRollingWeeklyUnactivated,
} from '../quotaDisplay';

let passed = 0;
let failed = 0;

function test(description: string, fn: () => void): void {
    try {
        fn();
        passed++;
    } catch (e: unknown) {
        failed++;
        const msg = e instanceof Error ? e.message : String(e);
        console.error(`  FAIL: ${description} — ${msg}`);
    }
}

function assertEqual<T>(actual: T, expected: T): void {
    if (actual !== expected) {
        throw new Error(`expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`);
    }
}

function assertTrue(cond: boolean, msg: string): void {
    if (!cond) {
        throw new Error(msg);
    }
}

function makeAccount(overrides: Partial<Account> = {}): Account {
    return {
        id: 'acc-1',
        email: 'user@example.com',
        token: {
            access_token: 'at',
            refresh_token: 'rt',
            expires_in: 3600,
            expiry_timestamp: 9999999999,
            token_type: 'Bearer',
        },
        created_at: 0,
        last_used: 0,
        quota: {
            models: [
                { name: 'gemini-4-neon-high', percentage: 90, reset_time: '' },
                { name: 'gemini-4-hydrogen-low', percentage: 90, reset_time: '' },
                { name: 'claude-sonnet-5-5-low', percentage: 80, reset_time: '' },
            ],
            last_updated: 0,
            subscription_tier: 'PRO',
            quota_groups: [
                {
                    display_name: 'Gemini Models',
                    buckets: [
                        { bucket_id: 'gemini-5h', window: '5h', remaining_fraction: 1.0, reset_time: '' },
                        { bucket_id: 'gemini-weekly', window: 'weekly', remaining_fraction: 0.9, reset_time: '' },
                    ],
                },
                {
                    display_name: 'Claude and GPT models',
                    buckets: [
                        { bucket_id: '3p-5h', window: '5h', remaining_fraction: 1.0, reset_time: '' },
                        { bucket_id: '3p-weekly', window: 'weekly', remaining_fraction: 0.8, reset_time: '' },
                    ],
                },
            ],
        },
        ...overrides,
    };
}

test('isCategoryCompletelyForbidden does NOT disqualify account when only one retired model is forbidden', () => {
    const acc = makeAccount({ forbidden_models: ['gemini-4-argon'] });
    assertEqual(isCategoryCompletelyForbidden(acc, 'gemini'), false);
    assertEqual(isCategoryCompletelyForbidden(acc, 'claude'), false);
});

test('isCategoryCompletelyForbidden disqualifies when category sentinel or all active models are forbidden', () => {
    const accSentinel = makeAccount({ forbidden_models: ['gemini'] });
    assertEqual(isCategoryCompletelyForbidden(accSentinel, 'gemini'), true);

    const accAllActive = makeAccount({
        forbidden_models: ['gemini-4-neon-high', 'gemini-4-hydrogen-low'],
    });
    assertEqual(isCategoryCompletelyForbidden(accAllActive, 'gemini'), true);
    assertEqual(isCategoryCompletelyForbidden(accAllActive, 'claude'), false);
});

test('BestAccounts ranking orders ULTRA > PRO > FREE and uses bottleneck min(5h, weekly) + weekly reserve', () => {
    const ultra = makeAccount({
        id: 'ultra',
        quota: { ...makeAccount().quota!, subscription_tier: 'ULTRA' },
    });
    const proHealthy = makeAccount({ id: 'pro-healthy' });
    const proDyingWeekly = makeAccount({
        id: 'pro-dying-weekly',
        quota: {
            ...makeAccount().quota!,
            quota_groups: [
                {
                    display_name: 'Gemini Models',
                    buckets: [
                        { bucket_id: 'gemini-5h', window: '5h', remaining_fraction: 1.0, reset_time: '' },
                        { bucket_id: 'gemini-weekly', window: 'weekly', remaining_fraction: 0.08, reset_time: '' },
                    ],
                },
            ],
        },
    });
    const proExhaustedWeekly = makeAccount({
        id: 'pro-exhausted-weekly',
        quota: {
            ...makeAccount().quota!,
            quota_groups: [
                {
                    display_name: 'Gemini Models',
                    buckets: [
                        { bucket_id: 'gemini-5h', window: '5h', remaining_fraction: 1.0, reset_time: '' },
                        { bucket_id: 'gemini-weekly', window: 'weekly', remaining_fraction: 0.01, reset_time: '' },
                    ],
                },
            ],
        },
    });

    const sUltra = scoreBestAccountCandidate(ultra, 'gemini');
    const sHealthy = scoreBestAccountCandidate(proHealthy, 'gemini');
    const sDying = scoreBestAccountCandidate(proDyingWeekly, 'gemini');
    const sExhausted = scoreBestAccountCandidate(proExhaustedWeekly, 'gemini');

    assertTrue(sUltra.rankScore > sHealthy.rankScore, 'ULTRA must outrank PRO');
    assertTrue(sHealthy.rankScore > sDying.rankScore, 'Healthy weekly (90%) must outrank dying weekly (8%)');
    assertEqual(sExhausted.quotaVal, 0);
    assertEqual(getCategoryEffectiveQuota('gemini', proDyingWeekly).effectiveMin, 8);
    assertTrue(
        computeBestAccountRankScore('ultra', 50, 50) > computeBestAccountRankScore('pro', 100, 100),
        'Tier priority must dominate quota score',
    );
    assertTrue(
        computeBestAccountRankScore('pro', 50, 50) > computeBestAccountRankScore('plus', 100, 100),
        'PRO must outrank PLUS',
    );
    assertTrue(
        computeBestAccountRankScore('plus', 50, 50) > computeBestAccountRankScore('free', 100, 100),
        'PLUS must outrank FREE',
    );
});

test('isRollingWeeklyUnactivated distinguishes rolling 7d cold-start from frozen active countdown', () => {
    const nowMs = Date.parse('2026-12-01T14:00:00Z');
    const rolling7d = new Date(nowMs + 7 * 86_400 * 1000).toISOString();
    const rollingNear = new Date(nowMs + (7 * 86_400 - 120) * 1000).toISOString();
    const frozenCountdown = new Date(nowMs + (7 * 86_400 - 600) * 1000).toISOString();

    assertEqual(isRollingWeeklyUnactivated(1.0, rolling7d, nowMs), true);
    assertEqual(isRollingWeeklyUnactivated(1.0, rollingNear, nowMs), true);
    assertEqual(isRollingWeeklyUnactivated(1.0, '', nowMs), true);
    assertEqual(isRollingWeeklyUnactivated(1.0, frozenCountdown, nowMs), false);
    assertEqual(isRollingWeeklyUnactivated(0.95, rolling7d, nowMs), false);
});

test('getGroupQuotaSummaries sets isWeeklyUnactivated for rolling 7d Pro accounts only', () => {
    const nowMs = Date.now();
    const rolling7d = new Date(nowMs + 7 * 86_400 * 1000).toISOString();
    const frozen3d = new Date(nowMs + 3 * 86_400 * 1000).toISOString();
    const groups = [
        {
            display_name: 'Gemini Models',
            buckets: [
                { bucket_id: 'gemini-5h', window: '5h', remaining_fraction: 1.0, reset_time: '' },
                { bucket_id: 'gemini-weekly', window: 'weekly', remaining_fraction: 1.0, reset_time: rolling7d },
            ],
        },
        {
            display_name: 'Claude and GPT models',
            buckets: [
                { bucket_id: '3p-5h', window: '5h', remaining_fraction: 1.0, reset_time: '' },
                { bucket_id: '3p-weekly', window: 'weekly', remaining_fraction: 0.9, reset_time: frozen3d },
            ],
        },
    ];
    const models = [
        { name: 'gemini-4-neon-high', percentage: 100, reset_time: rolling7d },
        { name: 'claude-sonnet-5-5-low', percentage: 90, reset_time: frozen3d },
    ];

    const summaries = getGroupQuotaSummaries(groups, models, 'pro');
    const gemini = summaries.find(s => s.key === 'gemini');
    const claude = summaries.find(s => s.key === 'claude');
    assertEqual(gemini?.isWeeklyUnactivated, true);
    assertEqual(claude?.isWeeklyUnactivated, false);

    // Enterprise tier never shows unactivated badge
    const entSummaries = getGroupQuotaSummaries(groups, models, 'enterprise');
    assertEqual(entSummaries.find(s => s.key === 'gemini')?.isWeeklyUnactivated, false);
});

console.log(`bestAccountAndQuotaDisplay.test.ts: ${passed} passed, ${failed} failed`);
if (failed > 0) {
    throw new Error(`bestAccountAndQuotaDisplay.test.ts failed: ${failed} failure(s)`);
}
