import { StrictMode } from "react"
import { createRoot } from "react-dom/client"
import { isTauri } from "@tauri-apps/api/core"
import { invoke } from "@/lib/ipc"
import { setStartupReady } from "@/lib/startup-ready"

import "./index.css"
import App from "./App.tsx"
import { ThemeProvider } from "@/components/theme-provider.tsx"
import { StartupErrorBoundary } from "@/components/startup-error-boundary.tsx"
import { TooltipProvider } from "@/components/ui/tooltip.tsx"
import { hydrateSettings, unlockSecureSettings } from "@/stores/settings-store"
import { hydrateBibleStore, initBiblePersistence } from "@/stores/bible-store"
import { hydrateBroadcastThemes } from "@/stores/broadcast-store-persistence"
import { initProgramOutputAutostart } from "@/lib/program-output-autostart"
import { hydrateAnnouncements } from "@/stores/announcement-store"
import { hydratePresentationDocuments } from "@/stores/presentation-store"
import { hydrateSermonSessions } from "@/stores/sermon-store"
import { hydrateReturnFeed } from "@/stores/return-feed-store"
import { initRecordingSermonLink } from "@/lib/recording-sermon-link"
import { retryPendingAudioCleanup } from "@/lib/sermon-audio-cleanup"
import {
  initTranscriptPersistence,
  resetTranscriptSession,
} from "@/stores/transcript-store"

const root = document.getElementById("root")!

createRoot(root).render(
  <StrictMode>
    <StartupErrorBoundary>
      <ThemeProvider defaultTheme="dark">
        <TooltipProvider>
          <App />
        </TooltipProvider>
      </ThemeProvider>
    </StartupErrorBoundary>
  </StrictMode>
)

// Webview reloads do NOT restart the Rust backend, so any STT pipeline
// left running from the previous webview session still has
// `stt_active = true`. That makes the next `start_transcription` call
// fail silently with "Transcription is already running". Reset the
// backend to an idle state on boot. Unfinished sermons retain their own
// transcript checkpoints and are restored only when the operator continues.
if (isTauri()) {
  const ready = invoke("stop_transcription")
    .catch(() => {})
    .then(() =>
      Promise.all([
        hydrateSettings(),
        hydrateBibleStore(),
        hydrateBroadcastThemes(),
        hydrateAnnouncements(),
        hydratePresentationDocuments(),
        hydrateSermonSessions(),
        resetTranscriptSession(),
        hydrateReturnFeed(),
      ])
    )
    .then(() => {
      initProgramOutputAutostart()
      initRecordingSermonLink()
      void retryPendingAudioCleanup().catch((error: unknown) => {
        console.warn("[sermon-audio] Could not read pending cleanup", error)
      })
      return Promise.all([initBiblePersistence(), initTranscriptPersistence()])
    })
    .catch((error) => {
      console.error("Failed to hydrate app state", error)
    })
  setStartupReady(ready.then(() => {}))
  void unlockSecureSettings().catch(() => {
    console.warn("[settings] Could not load saved API keys")
  })
}
