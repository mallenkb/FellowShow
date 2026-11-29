import { useEffect, useRef, useState } from "react"
import { toast } from "sonner"
import { FileTextIcon } from "lucide-react"
import { Button } from "@/components/ui/button"
import { invoke } from "@/lib/ipc"

const DIAGNOSTIC_MINUTES = 30

/**
 * Logs keep spoken words out by default. Support can ask an operator to
 * include short transcript excerpts for a limited time; the window ends on
 * its own and does not survive a restart.
 */
export function TranscriptDiagnostics() {
  const [until, setUntil] = useState<number | null>(null)
  const [busy, setBusy] = useState(false)
  const endTimer = useRef<ReturnType<typeof setTimeout> | null>(null)
  const active = until !== null

  useEffect(
    () => () => {
      if (endTimer.current) clearTimeout(endTimer.current)
    },
    []
  )

  const apply = async (minutes: number) => {
    setBusy(true)
    try {
      const ends = await invoke("set_transcript_diagnostics", { minutes })
      if (endTimer.current) clearTimeout(endTimer.current)
      endTimer.current = null
      if (ends > 0) {
        setUntil(ends)
        // The window ends on its own in the backend; mirror that here.
        endTimer.current = setTimeout(
          () => setUntil(null),
          Math.max(0, ends - Date.now())
        )
      } else {
        setUntil(null)
      }
    } catch (error) {
      toast.error("Could not change transcript diagnostics", {
        description: String(error),
      })
    } finally {
      setBusy(false)
    }
  }

  return (
    <div className="flex items-center justify-between gap-3 rounded-lg border border-border bg-card p-4">
      <div className="flex items-center gap-3">
        <div className="flex size-9 shrink-0 items-center justify-center rounded-lg bg-muted">
          <FileTextIcon className="size-4 text-muted-foreground" />
        </div>
        <div>
          <p className="text-sm font-medium">Transcript diagnostics</p>
          <p className="text-xs text-muted-foreground">
            {active
              ? `Logs include short excerpts of spoken words until ${new Date(until).toLocaleTimeString([], { hour: "numeric", minute: "2-digit" })}.`
              : `Logs leave out spoken words. Turn this on only when support asks, for ${DIAGNOSTIC_MINUTES} minutes.`}
          </p>
        </div>
      </div>
      <Button
        variant="outline"
        size="sm"
        disabled={busy}
        onClick={() => void apply(active ? 0 : DIAGNOSTIC_MINUTES)}
      >
        {active ? "Turn off" : "Turn on"}
      </Button>
    </div>
  )
}
