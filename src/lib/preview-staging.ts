import { toVerseRenderData } from "@/hooks/use-broadcast"
import { slideRenderData } from "@/lib/presentation-composition"
import { useBibleStore, useBroadcastStore } from "@/stores"
import type { PresentationSlide } from "@/stores/presentation-store"
import type { Verse, VerseRenderData } from "@/types"

// Operator clicks stage Preview directly. Preview used to follow the selected
// verse or slide, so clicking the item that was already selected did nothing
// once another panel had staged something else.

// The Preview payload the app last staged on its own. Background updates may
// replace only that, never something the operator staged.
let backgroundStaged: VerseRenderData | null = null
let backgroundStagingDepth = 0

export function isBackgroundPreviewStaging(): boolean {
  return backgroundStagingDepth > 0
}

export function activeTranslationAbbreviation(): string {
  const bible = useBibleStore.getState()
  return (
    bible.translations.find(
      (translation) => translation.id === bible.activeTranslationId
    )?.abbreviation ?? "Scripture"
  )
}

/** Stages a verse in Preview, replacing whatever is staged. */
export function stageVerse(verse: Verse): void {
  useBroadcastStore
    .getState()
    .setPreviewOutput(toVerseRenderData(verse, activeTranslationAbbreviation()))
}

/**
 * Stages a verse the app found on its own (a detection, reading mode, remote
 * control) only when Preview is empty or still shows a verse the app staged
 * itself, so it never replaces anything the operator put there.
 */
export function stageVerseInBackground(verse: Verse): void {
  stageRenderDataInBackground(
    toVerseRenderData(verse, activeTranslationAbbreviation())
  )
}

/** Background staging for render data the caller already built. */
export function stageRenderDataInBackground(renderData: VerseRenderData): void {
  const { previewVerse } = useBroadcastStore.getState()
  if (previewVerse && previewVerse !== backgroundStaged) return
  backgroundStagingDepth += 1
  try {
    useBroadcastStore.getState().setPreviewOutput(renderData)
    backgroundStaged = useBroadcastStore.getState().previewVerse
  } finally {
    backgroundStagingDepth -= 1
  }
}

/** Stages a presentation slide in Preview, replacing whatever is staged. */
export function stageSlide(slide: PresentationSlide): void {
  useBroadcastStore.getState().setPreviewOutput(slideRenderData(slide))
}
