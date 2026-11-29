/**
 * Builds fellowshow.db from Bible JSON sources + cross-references.
 * Run: bun run data/build-bible-db.ts
 * Prereq: bun run data/download-sources.ts
 */

import { Database } from "bun:sqlite"
import { mkdirSync, readFileSync, renameSync, rmSync } from "node:fs"
import { dirname, join, resolve } from "node:path"

const DATA_DIR = import.meta.dir
// FELLOWSHOW_BIBLE_DB_PATH builds somewhere other than the development
// database. The build writes a .partial file and replaces the destination
// only after it succeeds, so a failed build never removes the old file.
const DB_PATH = process.env.FELLOWSHOW_BIBLE_DB_PATH
  ? resolve(process.env.FELLOWSHOW_BIBLE_DB_PATH)
  : join(DATA_DIR, "fellowshow.db")
const BUILD_PATH = `${DB_PATH}.partial`
const SCHEMA_PATH = join(DATA_DIR, "schema.sql")
const SOURCES_DIR = join(DATA_DIR, "sources")
const CROSS_REFS_PATH = join(DATA_DIR, "cross-refs", "cross_references.txt")

// OSIS book abbreviation → book number mapping
const OSIS_TO_NUM: Record<string, number> = {
  Gen: 1,
  Exod: 2,
  Lev: 3,
  Num: 4,
  Deut: 5,
  Josh: 6,
  Judg: 7,
  Ruth: 8,
  "1Sam": 9,
  "2Sam": 10,
  "1Kgs": 11,
  "2Kgs": 12,
  "1Chr": 13,
  "2Chr": 14,
  Ezra: 15,
  Neh: 16,
  Esth: 17,
  Job: 18,
  Ps: 19,
  Prov: 20,
  Eccl: 21,
  Song: 22,
  Isa: 23,
  Jer: 24,
  Lam: 25,
  Ezek: 26,
  Dan: 27,
  Hos: 28,
  Joel: 29,
  Amos: 30,
  Obad: 31,
  Jonah: 32,
  Mic: 33,
  Nah: 34,
  Hab: 35,
  Zeph: 36,
  Hag: 37,
  Zech: 38,
  Mal: 39,
  Matt: 40,
  Mark: 41,
  Luke: 42,
  John: 43,
  Acts: 44,
  Rom: 45,
  "1Cor": 46,
  "2Cor": 47,
  Gal: 48,
  Eph: 49,
  Phil: 50,
  Col: 51,
  "1Thess": 52,
  "2Thess": 53,
  "1Tim": 54,
  "2Tim": 55,
  Titus: 56,
  Phlm: 57,
  Heb: 58,
  Jas: 59,
  "1Pet": 60,
  "2Pet": 61,
  "1John": 62,
  "2John": 63,
  "3John": 64,
  Jude: 65,
  Rev: 66,
}

// Standard book abbreviations for our DB
const BOOK_ABBREVS: Record<string, string> = {
  Genesis: "Gen",
  Exodus: "Exod",
  Leviticus: "Lev",
  Numbers: "Num",
  Deuteronomy: "Deut",
  Joshua: "Josh",
  Judges: "Judg",
  Ruth: "Ruth",
  "1 Samuel": "1Sam",
  "2 Samuel": "2Sam",
  "1 Kings": "1Kgs",
  "2 Kings": "2Kgs",
  "1 Chronicles": "1Chr",
  "2 Chronicles": "2Chr",
  Ezra: "Ezra",
  Nehemiah: "Neh",
  Esther: "Esth",
  Job: "Job",
  Psalms: "Ps",
  Proverbs: "Prov",
  Ecclesiastes: "Eccl",
  "Song of Solomon": "Song",
  Isaiah: "Isa",
  Jeremiah: "Jer",
  Lamentations: "Lam",
  Ezekiel: "Ezek",
  Daniel: "Dan",
  Hosea: "Hos",
  Joel: "Joel",
  Amos: "Amos",
  Obadiah: "Obad",
  Jonah: "Jonah",
  Micah: "Mic",
  Nahum: "Nah",
  Habakkuk: "Hab",
  Zephaniah: "Zeph",
  Haggai: "Hag",
  Zechariah: "Zech",
  Malachi: "Mal",
  Matthew: "Matt",
  Mark: "Mark",
  Luke: "Luke",
  John: "John",
  Acts: "Acts",
  Romans: "Rom",
  "1 Corinthians": "1Cor",
  "2 Corinthians": "2Cor",
  Galatians: "Gal",
  Ephesians: "Eph",
  Philippians: "Phil",
  Colossians: "Col",
  "1 Thessalonians": "1Thess",
  "2 Thessalonians": "2Thess",
  "1 Timothy": "1Tim",
  "2 Timothy": "2Tim",
  Titus: "Titus",
  Philemon: "Phlm",
  Hebrews: "Heb",
  James: "Jas",
  "1 Peter": "1Pet",
  "2 Peter": "2Pet",
  "1 John": "1John",
  "2 John": "2John",
  "3 John": "3John",
  Jude: "Jude",
  Revelation: "Rev",
}

interface ScrollmapperJSON {
  translation: { name?: string; abbreviation?: string }
  books: Array<{
    name: string
    chapters: Array<{
      chapter: number
      verses: Array<{ verse: number; text: string }>
    }>
  }>
}

const requestedTranslations = new Set(
  (process.env.FELLOWSHOW_BIBLE_TRANSLATIONS ?? "")
    .split(",")
    .map((translation) => translation.trim().toUpperCase())
    .filter(Boolean)
)
const includeUndownloadedTranslations =
  process.env.FELLOWSHOW_INCLUDE_UNDOWNLOADED_TRANSLATIONS === "1"
const metadataOnly = process.env.FELLOWSHOW_METADATA_ONLY === "1"

const TRANSLATIONS_META: Array<{
  file: string
  abbreviation: string
  title: string
  language: string
  license: string
  isCopyrighted: boolean
}> = [
  // English
  {
    file: "KJV.json",
    abbreviation: "KJV",
    title: "King James Version",
    language: "en",
    license: "Public Domain",
    isCopyrighted: false,
  },
  {
    file: "NIV.json",
    abbreviation: "NIV",
    title: "New International Version",
    language: "en",
    license: "Biblica",
    isCopyrighted: true,
  },
  {
    file: "ESV.json",
    abbreviation: "ESV",
    title: "English Standard Version",
    language: "en",
    license: "Crossway",
    isCopyrighted: true,
  },
  {
    file: "NRSV.json",
    abbreviation: "NRSV",
    title: "New Revised Standard Version",
    language: "en",
    license: "NCC",
    isCopyrighted: true,
  },
  {
    file: "NASB.json",
    abbreviation: "NASB",
    title: "New American Standard Bible",
    language: "en",
    license: "Lockman Foundation",
    isCopyrighted: true,
  },
  {
    file: "NKJV.json",
    abbreviation: "NKJV",
    title: "New King James Version",
    language: "en",
    license: "Thomas Nelson",
    isCopyrighted: true,
  },
  {
    file: "NLT.json",
    abbreviation: "NLT",
    title: "New Living Translation",
    language: "en",
    license: "Tyndale House",
    isCopyrighted: true,
  },
  {
    file: "CSB.json",
    abbreviation: "CSB",
    title: "Christian Standard Bible",
    language: "en",
    license: "Holman Bible Publishers",
    isCopyrighted: true,
  },
  {
    file: "AMP.json",
    abbreviation: "AMP",
    title: "Amplified Bible",
    language: "en",
    license: "Lockman Foundation",
    isCopyrighted: true,
  },
  // Non-English
  {
    file: "SpaRV.json",
    abbreviation: "SpaRV",
    title: "Reina-Valera 1909",
    language: "es",
    license: "Public Domain",
    isCopyrighted: false,
  },
  {
    file: "FreJND.json",
    abbreviation: "FreJND",
    title: "J.N. Darby French 1885",
    language: "fr",
    license: "Public Domain",
    isCopyrighted: false,
  },
  {
    file: "PorBLivre.json",
    abbreviation: "PorBLivre",
    title: "Biblia Livre",
    language: "pt",
    license: "Public Domain",
    isCopyrighted: false,
  },
  {
    file: "TK.json",
    abbreviation: "ATWI",
    title: "Twerɛ Kronkron (2012)",
    language: "twi",
    license: "Bible Society of Ghana",
    isCopyrighted: true,
  },
  {
    file: "WASNA.json",
    abbreviation: "WASNA",
    title: "Asante Twi Contemporary Bible",
    language: "twi",
    license: "CC BY-SA 4.0",
    isCopyrighted: true,
  },
]

function main() {
  console.log("\n🔨 Building fellowshow.db...\n")

  mkdirSync(dirname(DB_PATH), { recursive: true })
  for (const suffix of ["", "-wal", "-shm"]) {
    rmSync(`${BUILD_PATH}${suffix}`, { force: true })
  }

  const db = new Database(BUILD_PATH, { create: true })

  // Create schema — execute each statement individually for FTS5 compatibility
  const schema = readFileSync(SCHEMA_PATH, "utf-8")
  const statements = schema
    .split(";")
    .map((s) => s.trim())
    .filter(Boolean)
  for (const stmt of statements) {
    try {
      db.exec(stmt + ";")
    } catch (e) {
      console.error(`  ❌ Failed on SQL: ${stmt.substring(0, 60)}...`)
      throw e
    }
  }

  // Prepare insert statements
  const insertTranslation = db.prepare(
    "INSERT INTO translations (abbreviation, title, language, license, is_copyrighted, is_downloaded) VALUES (?, ?, ?, ?, ?, ?)"
  )
  const insertBook = db.prepare(
    "INSERT INTO books (translation_id, book_number, name, abbreviation, testament) VALUES (?, ?, ?, ?, ?)"
  )
  const insertVerse = db.prepare(
    "INSERT INTO verses (translation_id, book_id, book_number, book_name, book_abbreviation, chapter, verse, text) VALUES (?, ?, ?, ?, ?, ?, ?, ?)"
  )

  // Process each translation
  const requestedTranslationOrder = [...requestedTranslations]
  const translationsToBuild =
    requestedTranslations.size > 0 && !metadataOnly
      ? [
          ...requestedTranslationOrder
            .map((abbreviation) =>
              TRANSLATIONS_META.find(
                (meta) => meta.abbreviation === abbreviation
              )
            )
            .filter((meta): meta is (typeof TRANSLATIONS_META)[number] =>
              Boolean(meta)
            ),
          ...(includeUndownloadedTranslations
            ? TRANSLATIONS_META.filter(
                (meta) => !requestedTranslations.has(meta.abbreviation)
              )
            : []),
        ]
      : TRANSLATIONS_META

  if (requestedTranslations.size > 0) {
    const knownTranslations = new Set(
      TRANSLATIONS_META.map((meta) => meta.abbreviation)
    )
    const unknownTranslations = [...requestedTranslations].filter(
      (translation) => !knownTranslations.has(translation)
    )
    if (unknownTranslations.length > 0) {
      throw new Error(
        `Unknown translation(s): ${unknownTranslations.join(", ")}`
      )
    }
    console.log(
      `  Building selected translations: ${[...requestedTranslations].join(", ")}`
    )
  }

  for (const meta of translationsToBuild) {
    const filePath = join(SOURCES_DIR, meta.file)
    const shouldImportVerses =
      !metadataOnly &&
      (requestedTranslations.size === 0 ||
        requestedTranslations.has(meta.abbreviation))
    console.log(`  📖 Processing ${meta.abbreviation}...`)

    if (metadataOnly) {
      insertTranslation.run(
        meta.abbreviation,
        meta.title,
        meta.language,
        meta.license,
        meta.isCopyrighted ? 1 : 0,
        0
      )
      console.log(`  ✓ ${meta.abbreviation}: metadata only`)
      continue
    }

    let raw: string
    try {
      raw = readFileSync(filePath, "utf-8")
    } catch {
      if (!shouldImportVerses && includeUndownloadedTranslations) {
        insertTranslation.run(
          meta.abbreviation,
          meta.title,
          meta.language,
          meta.license,
          meta.isCopyrighted ? 1 : 0,
          0
        )
        console.log(`  ✓ ${meta.abbreviation}: metadata only`)
        continue
      }
      console.log(`  ⏭ ${meta.file} not found, skipping`)
      continue
    }

    if (!shouldImportVerses) {
      insertTranslation.run(
        meta.abbreviation,
        meta.title,
        meta.language,
        meta.license,
        meta.isCopyrighted ? 1 : 0,
        0
      )
      console.log(`  ✓ ${meta.abbreviation}: metadata only`)
      continue
    }

    const data: ScrollmapperJSON = JSON.parse(raw)

    db.exec("BEGIN TRANSACTION")

    // Insert translation
    insertTranslation.run(
      meta.abbreviation,
      meta.title,
      meta.language,
      meta.license,
      meta.isCopyrighted ? 1 : 0,
      1
    )
    const translationId = db
      .query("SELECT last_insert_rowid() as id")
      .get() as { id: number }
    const tId = translationId.id

    let verseCount = 0

    // Insert books and verses
    for (let bookIdx = 0; bookIdx < data.books.length; bookIdx++) {
      const book = data.books[bookIdx]
      const bookNumber = bookIdx + 1
      const abbrev = BOOK_ABBREVS[book.name] || book.name.substring(0, 4)
      const testament = bookNumber <= 39 ? "OT" : "NT"

      insertBook.run(tId, bookNumber, book.name, abbrev, testament)
      const bookResult = db.query("SELECT last_insert_rowid() as id").get() as {
        id: number
      }
      const bookId = bookResult.id

      for (const chapter of book.chapters) {
        for (const verse of chapter.verses) {
          insertVerse.run(
            tId,
            bookId,
            bookNumber,
            book.name,
            abbrev,
            chapter.chapter,
            verse.verse,
            verse.text
          )
          verseCount++
        }
      }
    }

    db.exec("COMMIT")
    console.log(
      `  ✓ ${meta.abbreviation}: ${data.books.length} books, ${verseCount} verses`
    )
  }

  // Build FTS5 index
  console.log("\n  🔍 Building FTS5 search index...")
  db.exec(
    "CREATE VIRTUAL TABLE IF NOT EXISTS verses_fts USING fts5(text, content='verses', content_rowid='id', tokenize='unicode61');"
  )
  db.exec("INSERT INTO verses_fts(rowid, text) SELECT id, text FROM verses;")
  console.log("  ✓ FTS5 index built")

  // Import cross-references
  console.log("\n  🔗 Importing cross-references...")
  let crossRefRaw: string
  try {
    crossRefRaw = readFileSync(CROSS_REFS_PATH, "utf-8")
  } catch {
    console.log("  ⏭ cross_references.txt not found, skipping")
    crossRefRaw = ""
  }

  if (crossRefRaw) {
    const insertCrossRef = db.prepare(
      "INSERT INTO cross_references (from_book, from_chapter, from_verse, to_book, to_chapter, to_verse_start, to_verse_end, votes) VALUES (?, ?, ?, ?, ?, ?, ?, ?)"
    )

    function parseOsis(
      ref: string
    ): { book: number; chapter: number; verse: number } | null {
      // Format: "Gen.1.1" or "1John.3.16"
      const parts = ref.split(".")
      if (parts.length < 3) return null
      const bookAbbrev = parts[0]
      const chapter = parseInt(parts[1])
      const verse = parseInt(parts[2])
      const book = OSIS_TO_NUM[bookAbbrev]
      if (!book || isNaN(chapter) || isNaN(verse)) return null
      return { book, chapter, verse }
    }

    const lines = crossRefRaw.split("\n")
    db.exec("BEGIN TRANSACTION")

    let crossRefCount = 0
    for (const line of lines) {
      if (line.startsWith("From") || line.startsWith("#") || !line.trim())
        continue
      const [fromStr, toStr, votesStr] = line.split("\t")
      const from = parseOsis(fromStr)
      const to = parseOsis(toStr)
      if (!from || !to) continue

      const votes = parseInt(votesStr) || 0
      insertCrossRef.run(
        from.book,
        from.chapter,
        from.verse,
        to.book,
        to.chapter,
        to.verse,
        to.verse,
        votes
      )
      crossRefCount++
    }

    db.exec("COMMIT")
    console.log(
      `  ✓ ${crossRefCount.toLocaleString()} cross-references imported`
    )
  }

  // Optimize
  console.log("\n  ⚡ Optimizing database...")
  db.exec("PRAGMA optimize;")
  db.exec("ANALYZE;")

  // Stats
  const verseTotal = db.query("SELECT COUNT(*) as c FROM verses").get() as {
    c: number
  }
  const transTotal = db
    .query("SELECT COUNT(*) as c FROM translations")
    .get() as { c: number }
  const crossTotal = db
    .query("SELECT COUNT(*) as c FROM cross_references")
    .get() as { c: number }

  console.log(`\n✅ fellowshow.db built successfully!`)
  console.log(`   ${transTotal.c} translations`)
  console.log(`   ${verseTotal.c.toLocaleString()} verses`)
  console.log(`   ${crossTotal.c.toLocaleString()} cross-references`)
  db.close()
  renameSync(BUILD_PATH, DB_PATH)
  console.log(`   📁 ${DB_PATH}\n`)
}

main()
