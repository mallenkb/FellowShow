import { load, type Store } from "@tauri-apps/plugin-store"
import { toast } from "sonner"
import { create } from "zustand"
import { invoke } from "@/lib/ipc"

/** Deleted sessions whose audio files are still on disk, for the UI. */
export const usePendingAudioCleanup = create<{ ids: string[] }>(() => ({
  ids: [],
}))

// Audio removal for a deleted session is recorded before it runs and cleared
// only after the files are gone, so a failure or a crash leaves a record that
// is retried on the next launch.

const STORE_FILE = "sermon-audio-cleanup.json"
const PENDING_KEY = "pending"

let store: Promise<Store> | null = null
let queue: Promise<unknown> = Promise.resolve()

function getStore(): Promise<Store> {
  store ??= load(STORE_FILE, { autoSave: false, defaults: {} }).catch(
    (error: unknown) => {
      store = null
      throw error
    }
  )
  return store
}

function serialized<T>(operation: () => Promise<T>): Promise<T> {
  const run = queue.then(operation)
  queue = run.catch(() => undefined)
  return run
}

async function readPending(): Promise<string[]> {
  const value = await (await getStore()).get<unknown>(PENDING_KEY)
  const ids = Array.isArray(value)
    ? value.filter((id): id is string => typeof id === "string" && id !== "")
    : []
  usePendingAudioCleanup.setState({ ids })
  return ids
}

async function writePending(ids: string[]): Promise<void> {
  const current = await getStore()
  const unique = [...new Set(ids)]
  await current.set(PENDING_KEY, unique)
  await current.save()
  usePendingAudioCleanup.setState({ ids: unique })
}

async function removeAudio(sessionId: string): Promise<void> {
  await invoke("delete_sermon_audio", { sermonId: sessionId })
  await serialized(async () =>
    writePending((await readPending()).filter((id) => id !== sessionId))
  )
}

function reportFailure(sessionId: string, error: unknown): void {
  toast.error("Could not remove the session audio", {
    description: `${String(error)} FellowShow will try again the next time it starts.`,
    action: {
      label: "Try again",
      onClick: () => {
        void removeAudio(sessionId).catch((retryError: unknown) => {
          reportFailure(sessionId, retryError)
        })
      },
    },
  })
}

/** Removes a deleted session's audio, keeping a retry record until it is gone. */
export async function removeSessionAudio(sessionId: string): Promise<void> {
  try {
    await serialized(async () =>
      writePending([...(await readPending()), sessionId])
    )
    await removeAudio(sessionId)
  } catch (error) {
    reportFailure(sessionId, error)
  }
}

/** Retries audio removal left over from an earlier run. */
export async function retryPendingAudioCleanup(): Promise<void> {
  const pending = await serialized(readPending)
  for (const sessionId of pending) {
    try {
      await removeAudio(sessionId)
    } catch (error) {
      console.warn(`[sermon-audio] Cleanup for ${sessionId} failed`, error)
      reportFailure(sessionId, error)
    }
  }
}
