/**
 * Board generation for the Handy modes board: baseline diffing (pixelmatch)
 * + HIG notes + dark single-file HTML.
 */
import {
  copyFileSync,
  existsSync,
  lstatSync,
  mkdirSync,
  readFileSync,
  readdirSync,
  symlinkSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import { join, resolve } from "node:path";
import { PNG } from "pngjs";
import pixelmatch from "pixelmatch";
import { MODES, SKIPPED_MODES, type CaptureResult } from "./capture";

export const REVIEWS_DIR = resolve(import.meta.dir, "..", "..", "reviews");
export const BASELINE_DIR = join(REVIEWS_DIR, "modes-baseline");
export const CURRENT_LINK = join(REVIEWS_DIR, "modes-current");

export interface ModeComparison {
  slug: string;
  currentFile: string;
  baselineFile?: string;
  width?: number;
  height?: number;
  diffPixels?: number;
  diffPercent?: number;
  note?: string;
}

interface HigViolation {
  rule: string;
  severity: string;
  description: string;
  suggestion: string;
}

export interface HigReport {
  timestamp: string;
  model: string;
  summary: {
    totalViolations: number;
    highSeverity: number;
    mediumSeverity: number;
    lowSeverity: number;
  };
  results: {
    component: string;
    violations: HigViolation[];
    overall: string;
    error?: string;
  }[];
}

// ── Baseline comparison ────────────────────────────────────────────────────

export function compareWithBaseline(
  slug: string,
  monthDir: string,
): ModeComparison {
  const currentPath = join(monthDir, `${slug}.png`);
  const baselinePath = join(BASELINE_DIR, `${slug}.png`);
  const comparison: ModeComparison = { slug, currentFile: `${slug}.png` };
  if (!existsSync(baselinePath)) {
    comparison.note = "baseline — first run";
    return comparison;
  }
  comparison.baselineFile = `../modes-baseline/${slug}.png`;
  const current = PNG.sync.read(readFileSync(currentPath));
  const baseline = PNG.sync.read(readFileSync(baselinePath));
  comparison.width = current.width;
  comparison.height = current.height;
  if (current.width !== baseline.width || current.height !== baseline.height) {
    comparison.note = `dimensions changed: ${baseline.width}x${baseline.height} → ${current.width}x${current.height}`;
    return comparison;
  }
  const diffPixels = pixelmatch(
    baseline.data,
    current.data,
    null,
    current.width,
    current.height,
    { threshold: 0.1 },
  );
  comparison.diffPixels = diffPixels;
  comparison.diffPercent = Number(
    ((diffPixels / (current.width * current.height)) * 100).toFixed(2),
  );
  return comparison;
}

// ── HIG report + board HTML ────────────────────────────────────────────────

export function readHigReport(monthDir: string): HigReport | null {
  const path = join(monthDir, "hig.json");
  if (!existsSync(path)) return null;
  try {
    return JSON.parse(readFileSync(path, "utf8")) as HigReport;
  } catch {
    return null;
  }
}

function esc(text: string): string {
  return text
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

function renderHigNotes(slug: string, hig: HigReport | null): string {
  if (!hig) {
    return `<p class="muted">No HIG report yet for this month (<code>hig.json</code> missing).</p>`;
  }
  const entry = hig.results.find((r) => r.component === `${slug}.png`);
  if (!entry) {
    return `<p class="muted">Not in this month's HIG report.</p>`;
  }
  const parts: string[] = [];
  if (entry.overall) parts.push(`<p class="overall">${esc(entry.overall)}</p>`);
  if (entry.error) {
    parts.push(`<p class="sev high">HIG error: ${esc(entry.error)}</p>`);
  }
  if (entry.violations.length === 0 && !entry.error) {
    parts.push(`<p class="muted">No HIG violations reported.</p>`);
  } else if (entry.violations.length > 0) {
    const items = entry.violations
      .map(
        (v) =>
          `<li class="sev ${esc(v.severity.toLowerCase())}"><strong>${esc(v.rule)}</strong> — ${esc(v.description)}<br><span class="muted">→ ${esc(v.suggestion)}</span></li>`,
      )
      .join("\n");
    parts.push(`<ul class="violations">${items}</ul>`);
  }
  return parts.join("\n");
}

const BOARD_CSS = `
  :root { color-scheme: dark; }
  * { box-sizing: border-box; }
  body { margin: 0; padding: 28px; background: #14161a; color: #e6e8eb;
    font: 14px/1.5 -apple-system, BlinkMacSystemFont, "SF Pro Text", "Segoe UI", sans-serif; }
  h1 { font-size: 22px; margin: 0 0 4px; }
  h2 { font-size: 16px; margin: 0 0 4px; }
  code { background: #232730; padding: 1px 5px; border-radius: 4px; font-size: 12px; }
  .muted { color: #8b93a1; }
  .slug { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 12px;
    color: #8b93a1; font-weight: 400; margin-left: 4px; }
  .summary { margin: 6px 0 0; color: #b9c2d0; }
  .mode { margin: 26px 0; padding: 18px; background: #1b1e24; border: 1px solid #2a2f39;
    border-radius: 12px; }
  .caption { margin: 0 0 12px; color: #9aa3b2; }
  .cols { display: grid; grid-template-columns: 1fr 1fr 1fr; gap: 14px; align-items: start; }
  @media (max-width: 1000px) { .cols { grid-template-columns: 1fr; } }
  figure, .hig { margin: 0; background: #14161a; border: 1px solid #2a2f39; border-radius: 10px;
    padding: 10px; min-width: 0; }
  figcaption { font-size: 12px; text-transform: uppercase; letter-spacing: .06em;
    color: #8b93a1; margin-bottom: 8px; }
  img { display: block; max-width: 100%; height: auto; border-radius: 6px;
    background-color: #2a2f39;
    background-image: linear-gradient(45deg, #20242c 25%, transparent 25%, transparent 75%, #20242c 75%),
      linear-gradient(45deg, #20242c 25%, transparent 25%, transparent 75%, #20242c 75%);
    background-size: 16px 16px; background-position: 0 0, 8px 8px; }
  .placeholder { display: flex; align-items: center; justify-content: center; text-align: center;
    min-height: 120px; padding: 16px; border: 1px dashed #3a4150; border-radius: 6px;
    color: #b9c2d0; }
  .diff { font-size: 12px; font-weight: 600; padding: 2px 8px; border-radius: 999px;
    margin-left: 8px; vertical-align: middle; }
  .diff.same { background: #1d3326; color: #7fe0a3; }
  .diff.changed { background: #3a2a16; color: #ffc56b; }
  .overall { margin: 0 0 8px; }
  ul.violations { list-style: none; margin: 0; padding: 0; display: grid; gap: 8px; }
  ul.violations li { background: #1b1e24; border-left: 3px solid #3a4150; border-radius: 6px;
    padding: 8px 10px; }
  .sev.high { border-left-color: #ff6b6b; }
  .sev.medium { border-left-color: #ffc56b; }
  .sev.low { border-left-color: #6bb6ff; }
`;

function renderModeRow(
  mode: (typeof MODES)[number],
  capture: CaptureResult | undefined,
  comp: ModeComparison | undefined,
  monthKey: string,
  hig: HigReport | null,
): string {
  if (!capture || !capture.ok || !comp) {
    const reason = capture ? capture.note : "not captured in this run";
    return `<section class="mode">
  <h2>${esc(mode.title)} <span class="slug">${esc(mode.slug)}</span></h2>
  <p class="caption">${esc(mode.description)}</p>
  <p class="sev high">Capture failed: ${esc(reason)}</p>
</section>`;
  }
  const baselineHtml = comp.baselineFile
    ? `<img src="${esc(comp.baselineFile)}" alt="baseline ${esc(mode.slug)}">`
    : `<div class="placeholder">baseline — first run<br><span class="muted">review, then <code>bun scripts/modes-board.ts --promote</code></span></div>`;
  const diffHtml =
    comp.diffPercent !== undefined
      ? `<span class="diff ${comp.diffPercent > 0 ? "changed" : "same"}">diff ${comp.diffPercent}% (${comp.diffPixels} px)</span>`
      : comp.note && comp.note !== "baseline — first run"
        ? `<span class="diff changed">${esc(comp.note)}</span>`
        : `<span class="diff same">no baseline</span>`;
  const size = comp.width ? ` — ${comp.width}x${comp.height}` : "";
  return `<section class="mode">
  <h2>${esc(mode.title)} <span class="slug">${esc(mode.slug)}</span> ${diffHtml}</h2>
  <p class="caption">${esc(mode.description)}</p>
  <div class="cols">
    <figure class="shot">
      <figcaption>Baseline</figcaption>
      ${baselineHtml}
    </figure>
    <figure class="shot">
      <figcaption>Current (${esc(monthKey)})${size}</figcaption>
      <img src="${esc(comp.currentFile)}" alt="current ${esc(mode.slug)}">
    </figure>
    <div class="hig">
      <figcaption>HIG notes${hig ? ` <span class="muted">(${esc(hig.model)})</span>` : ""}</figcaption>
      ${renderHigNotes(mode.slug, hig)}
    </div>
  </div>
  <p class="muted" style="font-size:12px">${esc(capture.note)}</p>
</section>`;
}

export function buildBoardHtml(
  monthKey: string,
  captures: CaptureResult[],
  comparisons: ModeComparison[],
  hig: HigReport | null,
): string {
  const rows = MODES.map((mode) =>
    renderModeRow(
      mode,
      captures.find((c) => c.slug === mode.slug),
      comparisons.find((c) => c.slug === mode.slug),
      monthKey,
      hig,
    ),
  ).join("\n");
  const skippedHtml = SKIPPED_MODES.map(
    (s) => `<li><strong>${esc(s.slug)}</strong> — skipped: ${esc(s.reason)}</li>`,
  ).join("\n");
  const higHeadline = hig
    ? `<p class="summary">HIG: ${hig.summary.totalViolations} violation(s) — high ${hig.summary.highSeverity}, medium ${hig.summary.mediumSeverity}, low ${hig.summary.lowSeverity} · reviewed ${esc(hig.timestamp)}</p>`
    : `<p class="summary muted">HIG report not run yet for this month.</p>`;
  return `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Handy modes board — ${esc(monthKey)}</title>
<style>${BOARD_CSS}</style>
</head>
<body>
<h1>Handy modes board — ${esc(monthKey)}</h1>
<p class="summary">Generated ${esc(new Date().toISOString())} · monthly capture of the live Handy.app windows · pixelmatch vs <code>reviews/modes-baseline/</code></p>
${higHeadline}
${rows}
<section class="mode">
  <h2>Skipped modes</h2>
  <ul>${skippedHtml}</ul>
</section>
<footer class="summary" style="font-size:12px">
  Promote reviewed captures to the baseline (manual only): <code>bun scripts/modes-board.ts --promote</code> ·
  HIG: <code>bun run review:hig --input reviews/modes-current --output reviews/modes-${esc(monthKey)}/hig.json</code> then <code>bun scripts/modes-board.ts --board-only</code>
</footer>
</body>
</html>
`;
}

// ── Stable symlink + promote ───────────────────────────────────────────────

export function updateCurrentLink(monthKey: string): void {
  try {
    const st = lstatSync(CURRENT_LINK);
    if (st.isSymbolicLink() || st.isFile()) {
      unlinkSync(CURRENT_LINK);
    } else {
      throw new Error(
        `${CURRENT_LINK} is a real directory; remove it manually before linking`,
      );
    }
  } catch (err) {
    if ((err as NodeJS.ErrnoException).code !== "ENOENT") throw err;
  }
  symlinkSync(`modes-${monthKey}`, CURRENT_LINK, "dir");
}

/** MANUAL only: copy this month's captures into reviews/modes-baseline/. */
export function promoteBaseline(monthDir: string, monthKey: string): void {
  const pngs = existsSync(monthDir)
    ? readdirSync(monthDir).filter((f) => f.endsWith(".png"))
    : [];
  if (pngs.length === 0) {
    throw new Error(`No PNG captures in ${monthDir}; nothing to promote.`);
  }
  mkdirSync(BASELINE_DIR, { recursive: true });
  for (const f of pngs) {
    copyFileSync(join(monthDir, f), join(BASELINE_DIR, f));
    console.log(`promoted ${f} → reviews/modes-baseline/`);
  }
  console.log(
    `Promoted ${pngs.length} capture(s) from ${monthKey} as the new baseline.`,
  );
}

export function writeBoard(
  monthDir: string,
  monthKey: string,
  captures: CaptureResult[],
  comparisons: ModeComparison[],
): string {
  const boardPath = join(monthDir, "board.html");
  writeFileSync(
    boardPath,
    buildBoardHtml(monthKey, captures, comparisons, readHigReport(monthDir)),
  );
  return boardPath;
}
