import { beforeEach, describe, expect, it, vi } from "vitest"

const mocks = vi.hoisted(() => ({
  stored: new Map<string, unknown>(),
  recovery: new Map<string, unknown>(),
  failReads: true,
  set: vi.fn(),
  save: vi.fn(() => Promise.resolve()),
}))

vi.mock("@tauri-apps/plugin-store", () => ({
  load: (file: string) => {
    const recovery = file.includes("recovery")
    const map = recovery ? mocks.recovery : mocks.stored
    return Promise.resolve({
      get: (key: string) =>
        mocks.failReads && !recovery
          ? Promise.reject(new Error("read failed"))
          : Promise.resolve(map.get(key)),
      set: (key: string, value: unknown) => {
        if (!recovery) mocks.set(key, value)
        map.set(key, value)
        return Promise.resolve()
      },
      delete: (key: string) => Promise.resolve(map.delete(key)),
      save: mocks.save,
    })
  },
}))

describe("sermon archive loading", () => {
  beforeEach(() => {
    vi.resetModules()
    mocks.stored.clear()
    mocks.recovery.clear()
    mocks.set.mockClear()
    mocks.failReads = true
  })

  it("never writes over the archive after a failed read, and merges once it loads", async () => {
    const saved = [{ id: "saved-1", title: "Older sermon" }]
    mocks.stored.set("version", 7)
    mocks.stored.set("sessions", saved)
    const { flushSermonSessions, hydrateSermonSessions, useSermonStore } =
      await import("./sermon-store")

    await hydrateSermonSessions()
    expect(useSermonStore.getState().saveError).toMatch(/Could not load/)
    const id = useSermonStore.getState().prepareSession("New sermon")

    await flushSermonSessions()
    expect(mocks.set).not.toHaveBeenCalled()

    mocks.failReads = false
    await flushSermonSessions()
    const ids = (mocks.stored.get("sessions") as { id: string }[]).map(
      (session) => session.id
    )
    expect(ids).toEqual(expect.arrayContaining(["saved-1", id]))
  })

  it("keeps sermons from a run whose archive never loaded", async () => {
    mocks.stored.set("version", 7)
    mocks.stored.set("sessions", [{ id: "saved-1", title: "Older sermon" }])
    const first = await import("./sermon-store")
    await first.hydrateSermonSessions()
    const id = first.useSermonStore.getState().prepareSession("New sermon")
    await first.flushSermonSessions()
    expect(mocks.set).not.toHaveBeenCalled()
    expect(mocks.recovery.get("sessions")).toEqual([
      expect.objectContaining({ id }),
    ])

    // The next launch reads the archive and merges the recovery copy.
    vi.resetModules()
    mocks.failReads = false
    const next = await import("./sermon-store")
    await next.hydrateSermonSessions()
    await next.flushSermonSessions()
    await vi.waitFor(() => expect(mocks.recovery.has("sessions")).toBe(false))
    const ids = (mocks.stored.get("sessions") as { id: string }[]).map(
      (session) => session.id
    )
    expect(ids).toEqual(expect.arrayContaining(["saved-1", id]))
  })

  it("opens a newer archive read-only", async () => {
    mocks.failReads = false
    mocks.stored.set("version", 99)
    mocks.stored.set("sessions", [])
    const { flushSermonSessions, hydrateSermonSessions, useSermonStore } =
      await import("./sermon-store")

    await hydrateSermonSessions()
    await flushSermonSessions()

    expect(useSermonStore.getState().saveError).toMatch(/newer version/)
    expect(mocks.set).not.toHaveBeenCalled()
  })
})
