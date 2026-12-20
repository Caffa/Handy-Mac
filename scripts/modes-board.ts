#!/usr/bin/env bun
/**
 * Handy modes board — monthly app-level visual capture, comparison and HIG notes.
 *
 * Captures the live Handy.app windows for each app "mode" into
 * `reviews/modes-YYYY-MM/<slug>.png`, compares them against the promoted
 * baseline in `reviews/modes-baseline/` (pixelmatch + pngjs), and writes
 * `reviews/modes-YYYY-MM/board.html`. If `reviews/modes-YYYY-MM/hig.json`
 * exists (from `bun run review:hig`), its per-screenshot findings render in
 * the board's HIG notes column.
 *
 * Usage:
 *   bun scripts/modes-board.ts               # capture modes + build board
 *   bun scripts/modes-board.ts --board-only  # rebuild board from existing captures
 *   bun scripts/modes-board.ts --promote     # MANUAL: copy current PNGs -> reviews/modes-baseline/
 *   bun scripts/modes-board.ts --help
 *
 * Stable path: `reviews/modes-current` is a symlink to the latest month dir
 * (default `--input` for scripts/hig-review.ts).
 *
 * Capture mechanics: see scripts/modes-board/macos.ts (CoreGraphics window
 * enumeration + `screencapture -x -o -l<windowid>`; recording is toggled by
 * posting the user's configured handy_keys bindings).
 */

import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import {
  captureAllModes,
  capturesFromDisk,
  MODES,
  SKIPPED_MODES,
  type CaptureResult,
} from "./modes-board/capture";
import {
  compareWithBaseline,
  promoteBaseline,
  REVIEWS_DIR,
  updateCurrentLink,
  writeBoard,
  type ModeComparison,
} from "./modes-board/board";

function currentMonthKey(): string {
  const now = new Date();
  return `${now.getFullYear()}-${String(now.getMonth() + 1).padStart(2, "0")}`;
}

function loadCaptures(monthDir: string): CaptureResult[] {
  const path = join(monthDir, "captures.json");
  if (existsSync(path)) {
    try {
      return JSON.parse(readFileSync(path, "utf8")) as CaptureResult[];
    } catch {
      /* fall through to disk scan */
    }
  }
  return capturesFromDisk(monthDir);
}

async function main(): Promise<void> {
  const args = process.argv.slice(2);
  if (args.includes("--help") || args.includes("-h")) {
    console.log(
      "Usage: bun scripts/modes-board.ts [--board-only | --promote] [--help]",
    );
    return;
  }
  const monthKey = currentMonthKey();
  const monthDir = join(REVIEWS_DIR, `modes-${monthKey}`);

  if (args.includes("--promote")) {
    promoteBaseline(monthDir, monthKey);
    return;
  }

  mkdirSync(monthDir, { recursive: true });

  let captures: CaptureResult[];
  if (args.includes("--board-only")) {
    captures = loadCaptures(monthDir);
  } else {
    captures = await captureAllModes(monthDir);
    writeFileSync(
      join(monthDir, "captures.json"),
      JSON.stringify(captures, null, 2),
    );
  }

  const comparisons: ModeComparison[] = [];
  for (const mode of MODES) {
    const ok = captures.find((c) => c.slug === mode.slug && c.ok);
    if (!ok) continue;
    try {
      comparisons.push(compareWithBaseline(mode.slug, monthDir));
    } catch (err) {
      comparisons.push({
        slug: mode.slug,
        currentFile: `${mode.slug}.png`,
        note: `comparison failed: ${err instanceof Error ? err.message : String(err)}`,
      });
    }
  }

  updateCurrentLink(monthKey);
  const boardPath = writeBoard(monthDir, monthKey, captures, comparisons);

  console.log(`\nModes board — ${monthKey}`);
  for (const c of captures) {
    console.log(`  ${c.ok ? "✓" : "✗"} ${c.slug}: ${c.note}`);
  }
  for (const s of SKIPPED_MODES) {
    console.log(`  - ${s.slug}: skipped (${s.reason})`);
  }
  for (const comp of comparisons) {
    const diff =
      comp.diffPercent !== undefined
        ? `diff ${comp.diffPercent}% (${comp.diffPixels} px vs baseline)`
        : (comp.note ?? "");
    console.log(`  ~ ${comp.slug}: ${diff}`);
  }
  console.log(`  board: ${boardPath}`);
  console.log(`  current -> reviews/modes-${monthKey}`);

  const failures = captures.filter((c) => !c.ok);
  if (failures.length > 0) {
    console.error(
      `Capture failed for: ${failures.map((f) => f.slug).join(", ")}`,
    );
    process.exit(1);
  }
}

main().catch((err) => {
  console.error("Fatal error:", err);
  process.exit(1);
});
