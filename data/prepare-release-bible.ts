/**
 * Builds the Bible database that is bundled into release installers.
 *
 * The release seed intentionally contains translation metadata only. Verse
 * content for every translation is downloaded from Cloudflare R2 on demand.
 *
 * It builds at a staging path, never the development database at
 * data/fellowshow.db. Set FELLOWSHOW_RELEASE_BIBLE_PATH to choose another.
 */

import { Database } from "bun:sqlite"
import { resolve } from "node:path"

const RELEASE_PATH = resolve(
  process.env.FELLOWSHOW_RELEASE_BIBLE_PATH ?? "data/release/fellowshow.db"
)

function validateReleaseCatalog(path: string) {
  const db = new Database(path, { readonly: true })
  try {
    const count = (sql: string) =>
      (db.query(sql).get() as { count: number }).count
    const translations = count("select count(*) as count from translations")
    const verses = count("select count(*) as count from verses")
    if (translations === 0) throw new Error("The catalog has no translations.")
    if (verses !== 0)
      throw new Error(
        `The catalog should hold metadata only, found ${verses} verses.`
      )
  } finally {
    db.close()
  }
}

async function main() {
  console.log("\nPreparing metadata-only release Bible database...\n")

  const proc = Bun.spawn(["bun", "run", "data/build-bible-db.ts"], {
    env: {
      ...process.env,
      FELLOWSHOW_METADATA_ONLY: "1",
      FELLOWSHOW_BIBLE_DB_PATH: RELEASE_PATH,
    },
    stdout: "inherit",
    stderr: "inherit",
  })

  const exitCode = await proc.exited
  if (exitCode !== 0) {
    process.exit(exitCode)
  }

  validateReleaseCatalog(RELEASE_PATH)
  console.log(`\nRelease Bible catalog is ready at ${RELEASE_PATH}`)
  console.log(
    "release:bundled bundles it through src-tauri/tauri.release-seed.conf.json.\n"
  )
}

main().catch((error) => {
  console.error(
    `\nRelease Bible prep failed: ${error instanceof Error ? error.message : String(error)}\n`
  )
  process.exit(1)
})
