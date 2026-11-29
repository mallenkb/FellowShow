import { beforeEach, describe, expect, it, vi } from "vitest"
import { claimAutoTake, resetAutoTakePolicy } from "./auto-take-policy"
import { useSettingsStore } from "@/stores/settings-store"

vi.mock("@tauri-apps/plugin-store", () => ({
  load: vi.fn(() =>
    Promise.resolve({
      get: vi.fn(() => Promise.resolve(undefined)),
      set: vi.fn(() => Promise.resolve()),
      save: vi.fn(() => Promise.resolve()),
    })
  ),
}))

describe("auto take policy", () => {
  beforeEach(() => {
    resetAutoTakePolicy()
    useSettingsStore.setState({
      autoMode: true,
      confidenceThreshold: 0.8,
      cooldownMs: 2500,
    })
  })

  it("never takes in Manual mode", () => {
    useSettingsStore.setState({ autoMode: false })
    expect(claimAutoTake(1, 10_000)).toBe(false)
  })

  it("takes in Auto mode only at or above the threshold", () => {
    expect(claimAutoTake(0.79, 10_000)).toBe(false)
    expect(claimAutoTake(0.8, 10_000)).toBe(true)
  })

  it("waits for the cooldown between automatic takes", () => {
    expect(claimAutoTake(0.9, 10_000)).toBe(true)
    expect(claimAutoTake(0.9, 11_000)).toBe(false)
    expect(claimAutoTake(0.9, 12_500)).toBe(true)
  })

  it("rejects a confidence that is not a number", () => {
    expect(claimAutoTake(Number.NaN, 10_000)).toBe(false)
  })
})
