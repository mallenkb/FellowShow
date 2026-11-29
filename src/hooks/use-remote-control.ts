import { useEffect } from "react"
import { listen, type UnlistenFn } from "@tauri-apps/api/event"
import { isTauri } from "@tauri-apps/api/core"
import { fetchScripturePassage } from "@/components/panels/sermon-scripture-actions"
import { invoke } from "@/lib/ipc"
import { useBroadcastStore } from "@/stores/broadcast-store"
import { useBibleStore } from "@/stores/bible-store"
import { useQueueStore } from "@/stores/queue-store"
import { useSettingsStore } from "@/stores/settings-store"
import { recordRemoteCommand } from "@/stores/remote-control-store"
import { toVerseRenderData } from "@/hooks/use-broadcast"
import {
  activeTranslationAbbreviation,
  stageVerseInBackground,
} from "@/lib/preview-staging"

/**
 * Listens for remote control events from the Rust backend (OSC / HTTP API)
 * and dispatches them to the appropriate Zustand stores.
 *
 * Mount this hook once at the app root level.
 */
export function useRemoteControl() {
  useEffect(() => {
    if (!isTauri()) return

    let cancelled = false
    const unlisteners: UnlistenFn[] = []

    // A listener can finish registering after the hook unmounts. Dispose it
    // at once and stop registering the rest.
    const keep = (unlisten: UnlistenFn): boolean => {
      if (cancelled) {
        unlisten()
        return false
      }
      unlisteners.push(unlisten)
      return true
    }

    async function setup() {
      // remote:next — advance queue to next verse and present it
      const u1 = await listen("remote:next", () => {
        if (cancelled) return
        const { items, activeIndex } = useQueueStore.getState()
        if (items.length === 0) return

        const currentIndex = activeIndex ?? findCurrentVerseIndex()
        const nextIndex = Math.min(
          currentIndex === null ? 0 : currentIndex + 1,
          items.length - 1
        )
        useQueueStore.getState().setActive(nextIndex)
        void presentQueueItem(nextIndex).catch(console.error)
      })
      if (!keep(u1)) return

      // remote:prev — go to previous verse in queue and present it
      const u2 = await listen("remote:prev", () => {
        if (cancelled) return
        const { items, activeIndex } = useQueueStore.getState()
        if (items.length === 0) return

        const currentIndex = activeIndex ?? findCurrentVerseIndex()
        const prevIndex = Math.max(
          currentIndex === null ? 0 : currentIndex - 1,
          0
        )
        useQueueStore.getState().setActive(prevIndex)
        void presentQueueItem(prevIndex).catch(console.error)
      })
      if (!keep(u2)) return

      // remote:theme — switch active theme by name
      const u3 = await listen<string>("remote:theme", (event) => {
        if (cancelled) return
        const payload = parsePayload(event.payload)
        const name = payload?.name as string | undefined
        if (!name) return

        const { themes } = useBroadcastStore.getState()
        const theme = themes.find(
          (t) => t.name.toLowerCase() === name.toLowerCase()
        )
        if (theme) {
          useBroadcastStore.getState().setActiveTheme(theme.id)
        }
      })
      if (!keep(u3)) return

      // remote:opacity — set broadcast output opacity
      const u4 = await listen<string>("remote:opacity", (event) => {
        if (cancelled) return
        const payload = parsePayload(event.payload)
        const value = payload?.value as number | undefined
        if (value === undefined) return
        useBroadcastStore.getState().setOutputOpacity(value)
      })
      if (!keep(u4)) return

      // remote:on_air — toggle live broadcast state
      const u5 = await listen<string>("remote:on_air", (event) => {
        if (cancelled) return
        const payload = parsePayload(event.payload)
        const active = payload?.active as boolean | undefined
        if (active === undefined) return
        useBroadcastStore.getState().setLive(active)
      })
      if (!keep(u5)) return

      // remote:show — show broadcast output
      const u6 = await listen("remote:show", () => {
        if (cancelled) return
        useBroadcastStore.getState().setLive(true)
      })
      if (!keep(u6)) return

      // remote:hide — hide broadcast output
      const u7 = await listen("remote:hide", () => {
        if (cancelled) return
        useBroadcastStore.getState().setLive(false)
      })
      if (!keep(u7)) return

      // remote:confidence — set detection confidence threshold
      const u8 = await listen<string>("remote:confidence", (event) => {
        if (cancelled) return
        const payload = parsePayload(event.payload)
        const value = payload?.value as number | undefined
        if (value === undefined) return
        useSettingsStore.getState().setConfidenceThreshold(value)
      })
      if (!keep(u8)) return

      const receiptListener = await listen<unknown>(
        "remote:received",
        ({ payload }) => {
          if (!cancelled) recordRemoteCommand(payload)
        }
      )
      keep(receiptListener)
    }

    void setup().catch((error) => {
      console.warn("[remote-control] failed to register listeners:", error)
    })

    // Sync status snapshot to Rust backend periodically for HTTP GET /api/v1/status
    const statusInterval = setInterval(() => {
      syncStatusSnapshot()
    }, 1000)

    return () => {
      cancelled = true
      unlisteners.forEach((fn) => fn())
      clearInterval(statusInterval)
    }
  }, [])
}

/**
 * Find the index of the currently displayed verse in the queue.
 * Returns null if the live verse doesn't match any queue item.
 */
function findCurrentVerseIndex(): number | null {
  const { liveVerse } = useBroadcastStore.getState()
  if (!liveVerse) return null

  const { items } = useQueueStore.getState()
  const index = items.findIndex(
    (item) => item.reference === liveVerse.reference
  )
  return index >= 0 ? index : null
}

/** Present a queue item at the given index to the live display. */
async function presentQueueItem(index: number) {
  try {
    const { items } = useQueueStore.getState()
    const item = items[index]
    if (!item) return

    const { verse } = item
    const translationId = useBibleStore.getState().activeTranslationId
    const verseEnd =
      verse.verse_end ?? verse.verse_parts?.at(-1)?.verse ?? verse.verse
    const isRange = verseEnd > verse.verse
    const passage =
      verse.book_number < 0
        ? verse
        : await fetchScripturePassage(
            verse.book_number,
            verse.chapter,
            verse.verse,
            verseEnd,
            translationId
          )

    const bibleState = useBibleStore.getState()
    const queue = useQueueStore.getState()
    if (
      bibleState.activeTranslationId !== translationId ||
      queue.activeIndex === null ||
      queue.items[queue.activeIndex] !== item
    )
      return

    const verseToPresent =
      passage ??
      (!isRange && verse.translation_id === translationId ? verse : null)
    if (
      !verseToPresent ||
      (isRange &&
        verseToPresent.verse_parts?.length !== verseEnd - verse.verse + 1)
    ) {
      throw new Error(
        `Could not resolve ${item.reference} in the selected Bible version.`
      )
    }
    const translation = activeTranslationAbbreviation()

    bibleState.selectVerse(verseToPresent)
    stageVerseInBackground(verseToPresent)
    useBroadcastStore
      .getState()
      .setLiveVerse(toVerseRenderData(verseToPresent, translation))
  } catch (e) {
    console.warn("[remote-control] presentQueueItem failed:", e)
  }
}

/**
 * Push current frontend state to the Rust-managed StatusSnapshot.
 */
function syncStatusSnapshot() {
  const broadcast = useBroadcastStore.getState()
  const queue = useQueueStore.getState()
  const settings = useSettingsStore.getState()

  const activeTheme = broadcast.themes.find(
    (t) => t.id === broadcast.activeThemeId
  )

  invoke("update_remote_status", {
    onAir: broadcast.isLive,
    activeTheme: activeTheme?.name ?? null,
    liveVerse: broadcast.liveVerse?.reference ?? null,
    queueLength: queue.items.length,
    confidenceThreshold: settings.confidenceThreshold,
  }).catch(() => {
    // Silently ignore — HTTP server may not be running
  })
}

/**
 * Safely parse a JSON string payload from a Tauri event.
 */
function parsePayload(raw: unknown): Record<string, unknown> | null {
  if (typeof raw === "string") {
    try {
      const parsed: unknown = JSON.parse(raw)
      return typeof parsed === "object" && parsed !== null
        ? (parsed as Record<string, unknown>)
        : null
    } catch {
      return null
    }
  }
  if (typeof raw === "object" && raw !== null) {
    return raw as Record<string, unknown>
  }
  return null
}
