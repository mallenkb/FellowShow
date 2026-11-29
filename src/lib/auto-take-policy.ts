import { useSettingsStore } from "@/stores"

// Every automatic change to Program goes through this policy. Manual mode
// never takes on its own; Auto mode takes only above the confidence threshold
// and no sooner than the configured cooldown after the previous automatic take.

let lastAutoTakeAt = Number.NEGATIVE_INFINITY

/**
 * Returns true when an automatic detection may replace Program now, and
 * records the take for the cooldown. Returns false when the caller should
 * stage the verse in Preview instead.
 */
export function claimAutoTake(confidence: number, now = Date.now()): boolean {
  const { autoMode, confidenceThreshold, cooldownMs } =
    useSettingsStore.getState()
  if (!autoMode) return false
  if (!Number.isFinite(confidence) || confidence < confidenceThreshold)
    return false
  if (now - lastAutoTakeAt < cooldownMs) return false
  lastAutoTakeAt = now
  return true
}

/** Test hook: forget the previous automatic take. */
export function resetAutoTakePolicy(): void {
  lastAutoTakeAt = Number.NEGATIVE_INFINITY
}
