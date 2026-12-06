import {
    MOD_BUILD_BADGE,
    UPSTREAM_RELEASES_FALLBACK_URL,
    evaluateUpdateCheckDecision,
    resolveUpstreamReleaseUrl,
} from '../updatePolicy';

let passed = 0;
let failed = 0;

function test(name: string, fn: () => void) {
    try {
        fn();
        passed++;
        console.log(`  PASS: ${name}`);
    } catch (e) {
        failed++;
        console.error(`  FAIL: ${name}`);
        console.error(`        ${(e as Error).message}`);
    }
}

function assertEqual<T>(actual: T, expected: T, label?: string) {
    if (actual !== expected) {
        throw new Error(
            `${label ? `${label}: ` : ''}expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`,
        );
    }
}

test('startup check with upstream update returns notify_only and blocks auto-download', () => {
    const decision = evaluateUpdateCheckDecision(
        {
            has_update: true,
            current_version: '5.0.5',
            latest_version: '5.0.6',
            download_url: 'https://github.com/lbjlaq/Antigravity-Manager/releases/tag/v5.0.6',
            channel: 'stable',
        },
        false,
    );
    assertEqual(decision.action, 'notify_only');
    assertEqual(decision.allowAutoDownload, false);
    assertEqual(
        decision.releaseUrl,
        'https://github.com/lbjlaq/Antigravity-Manager/releases/tag/v5.0.6',
    );
});

test('manual check with beta upstream update still blocks auto-download', () => {
    const decision = evaluateUpdateCheckDecision(
        {
            has_update: true,
            current_version: '5.0.5',
            latest_version: '5.0.6-beta.4',
            download_url: 'https://github.com/lbjlaq/Antigravity-Manager/releases/tag/v5.0.6-beta.4',
            channel: 'beta',
        },
        true,
    );
    assertEqual(decision.action, 'notify_only');
    assertEqual(decision.allowAutoDownload, false);
});

test('no upstream update distinguishes silent auto-check from manual up-to-date toast', () => {
    const baseInfo = {
        has_update: false,
        current_version: '5.0.5',
        latest_version: '5.0.5',
    };
    const autoDecision = evaluateUpdateCheckDecision(baseInfo, false);
    assertEqual(autoDecision.action, 'silent_close');
    assertEqual(autoDecision.allowAutoDownload, false);

    const manualDecision = evaluateUpdateCheckDecision(baseInfo, true);
    assertEqual(manualDecision.action, 'up_to_date_toast');
    assertEqual(manualDecision.allowAutoDownload, false);
});

test('resolveUpstreamReleaseUrl rejects empty or unsafe URLs and falls back cleanly', () => {
    assertEqual(resolveUpstreamReleaseUrl(''), UPSTREAM_RELEASES_FALLBACK_URL);
    assertEqual(resolveUpstreamReleaseUrl(undefined), UPSTREAM_RELEASES_FALLBACK_URL);
    assertEqual(resolveUpstreamReleaseUrl('javascript:alert(1)'), UPSTREAM_RELEASES_FALLBACK_URL);
    assertEqual(
        resolveUpstreamReleaseUrl('  https://github.com/lbjlaq/Antigravity-Manager/releases/tag/v5.1.0  '),
        'https://github.com/lbjlaq/Antigravity-Manager/releases/tag/v5.1.0',
    );
    assertEqual(MOD_BUILD_BADGE.includes('防覆盖'), true);
});

console.log(`updatePolicy.test.ts: ${passed} passed, ${failed} failed`);
if (failed > 0) {
    throw new Error(`updatePolicy.test.ts failed: ${failed} failure(s)`);
}
