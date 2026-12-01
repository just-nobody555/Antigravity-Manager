/**
 * Helpers for sanitizing and toggling monitored model selections in Settings UI
 * (SmartWarmup / QuotaProtection), stripping stale retired ghost IDs that are no
 * longer present in MODEL_CONFIG.
 */

export function sanitizeMonitoredModels(
    currentModels: readonly string[] | undefined,
    validIds: readonly string[],
): string[] {
    if (!currentModels || currentModels.length === 0) return [];
    const validSet = new Set(validIds);
    const seen = new Set<string>();
    const cleaned: string[] = [];
    for (const id of currentModels) {
        if (validSet.has(id) && !seen.has(id)) {
            seen.add(id);
            cleaned.push(id);
        }
    }
    return cleaned;
}

export function resolveDefaultMonitoredModels(
    preferredDefaults: readonly string[],
    validIds: readonly string[],
): string[] {
    const validSet = new Set(validIds);
    const picked = preferredDefaults.filter(id => validSet.has(id));
    if (picked.length > 0) return picked;
    return validIds.length > 0 ? [validIds[0]] : [];
}

export function toggleMonitoredModel(
    currentModels: readonly string[] | undefined,
    targetId: string,
    validIds: readonly string[],
): string[] {
    const cleaned = sanitizeMonitoredModels(currentModels, validIds);
    if (cleaned.includes(targetId)) {
        // Must keep at least one visible valid model selected
        if (cleaned.length <= 1) {
            return cleaned;
        }
        return cleaned.filter(id => id !== targetId);
    }
    if (!validIds.includes(targetId)) {
        return cleaned;
    }
    return [...cleaned, targetId];
}
