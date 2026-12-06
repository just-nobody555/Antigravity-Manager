export const MOD_BUILD_BADGE = 'Mod · 防覆盖';
export const UPSTREAM_RELEASES_FALLBACK_URL =
    'https://github.com/lbjlaq/Antigravity-Manager/releases';

export interface UpstreamUpdateCheckResult {
    has_update: boolean;
    latest_version: string;
    current_version: string;
    download_url?: string;
    source?: string;
    channel?: 'stable' | 'beta';
}

export type UpdateCheckAction = 'notify_only' | 'up_to_date_toast' | 'silent_close';

export interface UpdateCheckDecision {
    action: UpdateCheckAction;
    /** Custom modded builds never permit silent or in-app overwrite from upstream installers. */
    allowAutoDownload: false;
    releaseUrl: string;
}

/**
 * Resolve a safe official release URL for viewing upstream release notes.
 * Rejects non-HTTP(S) schemes and falls back to the upstream releases index.
 */
export function resolveUpstreamReleaseUrl(downloadUrl?: string | null): string {
    const trimmed = (downloadUrl || '').trim();
    if (/^https?:\/\/\S+$/i.test(trimmed)) {
        return trimmed;
    }
    return UPSTREAM_RELEASES_FALLBACK_URL;
}

/**
 * Pure update-check policy for modded builds:
 * - Always keeps upstream release detection working (both startup and manual trigger).
 * - Never auto-downloads or overwrites the local modded binary (`allowAutoDownload: false`).
 */
export function evaluateUpdateCheckDecision(
    info: UpstreamUpdateCheckResult,
    isManual: boolean,
): UpdateCheckDecision {
    const releaseUrl = resolveUpstreamReleaseUrl(info.download_url);
    if (info.has_update) {
        return {
            action: 'notify_only',
            allowAutoDownload: false,
            releaseUrl,
        };
    }
    return {
        action: isManual ? 'up_to_date_toast' : 'silent_close',
        allowAutoDownload: false,
        releaseUrl,
    };
}
