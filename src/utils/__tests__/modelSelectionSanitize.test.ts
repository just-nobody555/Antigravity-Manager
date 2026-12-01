/**
 * Standalone regression tests for Settings model selection sanitization
 * (SmartWarmup / QuotaProtection ghost retired model cleanup).
 *
 * Run: npx tsx src/utils/__tests__/modelSelectionSanitize.test.ts
 */
import {
    resolveDefaultMonitoredModels,
    sanitizeMonitoredModels,
    toggleMonitoredModel,
} from '../modelSelectionSanitize';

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

function assertDeepEqual<T>(actual: T, expected: T): void {
    const a = JSON.stringify(actual);
    const e = JSON.stringify(expected);
    if (a !== e) {
        throw new Error(`expected ${e}, got ${a}`);
    }
}

const VALID_IDS = [
    'gemini-4-hydrogen-low',
    'gemini-4-neon-low',
    'claude-sonnet-5-5-low',
    'gemini-3.1-flash-image',
];

test('sanitizeMonitoredModels strips retired ghost IDs and deduplicates', () => {
    const dirty = [
        'claude',
        'gemini-3.1-pro-high',
        'gemini-4-neon-low',
        'gemini-4-neon-low',
        'claude-sonnet-5-5-low',
    ];
    assertDeepEqual(sanitizeMonitoredModels(dirty, VALID_IDS), [
        'gemini-4-neon-low',
        'claude-sonnet-5-5-low',
    ]);
});

test('toggleMonitoredModel refuses to uncheck the last visible model even when ghosts exist', () => {
    // Previously, length was 3 (2 ghosts + 1 visible), so clicking the sole visible option removed it
    // leaving ONLY hidden ghosts stuck in gui_config.json.
    const dirty = ['claude', 'gemini-3.1-pro-high', 'gemini-4-neon-low'];
    assertDeepEqual(toggleMonitoredModel(dirty, 'gemini-4-neon-low', VALID_IDS), [
        'gemini-4-neon-low',
    ]);
});

test('toggleMonitoredModel strips ghosts while adding or removing visible models', () => {
    const dirty = ['claude', 'gemini-4-neon-low', 'claude-sonnet-5-5-low'];
    assertDeepEqual(toggleMonitoredModel(dirty, 'gemini-4-neon-low', VALID_IDS), [
        'claude-sonnet-5-5-low',
    ]);
    assertDeepEqual(toggleMonitoredModel(dirty, 'gemini-4-hydrogen-low', VALID_IDS), [
        'gemini-4-neon-low',
        'claude-sonnet-5-5-low',
        'gemini-4-hydrogen-low',
    ]);
});

test('resolveDefaultMonitoredModels falls back safely when preferred defaults are missing', () => {
    assertDeepEqual(
        resolveDefaultMonitoredModels(['missing-a', 'gemini-4-neon-low'], VALID_IDS),
        ['gemini-4-neon-low'],
    );
    assertDeepEqual(
        resolveDefaultMonitoredModels(['missing-a'], VALID_IDS),
        ['gemini-4-hydrogen-low'],
    );
});

console.log(`modelSelectionSanitize.test.ts: ${passed} passed, ${failed} failed`);
if (failed > 0) {
    throw new Error(`modelSelectionSanitize.test.ts failed: ${failed} failure(s)`);
}
