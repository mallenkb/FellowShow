import { useState } from "react"
import { Button } from "@/components/ui/button"
import {
  retryPendingAudioCleanup,
  usePendingAudioCleanup,
} from "@/lib/sermon-audio-cleanup"

/** Says when audio from deleted sessions is still on disk, with a retry. */
export function PendingAudioCleanupNotice() {
  const count = usePendingAudioCleanup((state) => state.ids.length)
  const [busy, setBusy] = useState(false)
  if (count === 0) return null

  const retry = () => {
    setBusy(true)
    void retryPendingAudioCleanup()
      .catch((error: unknown) => {
        console.warn("[sermon-audio] Cleanup retry failed", error)
      })
      .finally(() => setBusy(false))
  }

  return (
    <div
      role="status"
      className="flex flex-wrap items-center justify-between gap-3 rounded-lg border border-border p-4 text-sm text-muted-foreground"
    >
      <p>
        {count === 1
          ? "Audio from a deleted session is still on this computer."
          : `Audio from ${count} deleted sessions is still on this computer.`}
      </p>
      <Button variant="outline" disabled={busy} onClick={retry}>
        Remove audio
      </Button>
    </div>
  )
}
