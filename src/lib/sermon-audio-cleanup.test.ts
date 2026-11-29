import { beforeEach, describe, expect, it, vi } from "vitest"

const mocks = vi.hoisted(() => ({
  stored: new Map<string, unknown>(),
  invoke: vi.fn(),
}))

vi.mock("@tauri-apps/plugin-store", () => ({
  load: () =>
    Promise.resolve({
      get: (key: string) => Promise.resolve(mocks.stored.get(key)),
      set: (key: string, value: unknown) => {
        mocks.stored.set(key, value)
        return Promise.resolve()
      },
      save: () => Promise.resolve(),
    }),
}))
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => mocks.invoke(...args),
}))
vi.mock("sonner", () => ({ toast: { error: vi.fn() } }))

describe("sermon audio cleanup", () => {
  beforeEach(() => {
    vi.resetModules()
    mocks.stored.clear()
    mocks.invoke.mockReset()
  })

  it("keeps a retry record after a failure and clears it once the files are gone", async () => {
    const cleanup = await import("./sermon-audio-cleanup")
    mocks.invoke.mockRejectedValueOnce(new Error("folder in use"))

    await cleanup.removeSessionAudio("session-1")
    expect(mocks.stored.get("pending")).toEqual(["session-1"])
    expect(cleanup.usePendingAudioCleanup.getState().ids).toEqual(["session-1"])

    mocks.invoke.mockResolvedValue(undefined)
    await cleanup.retryPendingAudioCleanup()
    expect(mocks.stored.get("pending")).toEqual([])
    expect(cleanup.usePendingAudioCleanup.getState().ids).toEqual([])
  })
})
