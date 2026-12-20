/**
 * Mode capture orchestration for the Handy modes board.
 */
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import {
  APP_PATH,
  findWindow,
  hideMainWindow,
  isHandyRunning,
  isRecording,
  readConfiguredBindings,
  run,
  sendBinding,
  showMainWindow,
  sleep,
  type HandyWindow,
} from "./macos";

export interface ModeSpec {
  slug: string;
  title: string;
  description: string;
}

export const MODES: ModeSpec[] = [
  {
    slug: "main-window",
    title: "Main window",
    description:
      "Settings window (label `main`) captured as-is: sidebar + whichever section the app is currently showing (General after a fresh launch; the active section is in-memory state and is not forced).",
  },
  {
    slug: "recording-overlay",
    title: "Recording overlay",
    description:
      "Always-on-top overlay (label `recording_overlay`): status pill + visualizer; live captions appear when speech is picked up.",
  },
];

// Settings is the main window itself (tray "Settings" -> show_main_window; the
// window renders Sidebar + section content), so there is no separate settings
// window/route to open or capture.
export const SKIPPED_MODES: { slug: string; reason: string }[] = [
  {
    slug: "settings-view",
    reason:
      "No separate settings window or route: tray Settings calls show_main_window() (src-tauri/src/lib.rs) and the main window renders the settings sidebar. Captured as main-window.",
  },
];

export interface CaptureResult {
  slug: string;
  ok: boolean;
  note: string;
  file?: string;
}

function screencaptureWindow(win: HandyWindow, dest: string): void {
  const res = run(["screencapture", "-x", "-o", `-l${win.id}`, dest]);
  if (!res.ok) {
    throw new Error(`screencapture failed for window ${win.id}: ${res.err}`);
  }
  if (!existsSync(dest) || readFileSync(dest).length === 0) {
    throw new Error(`screencapture produced no image for window ${win.id}`);
  }
}

interface MainCaptureOutcome {
  result: CaptureResult;
  wasVisible: boolean;
  win?: HandyWindow;
}

async function captureMainWindow(monthDir: string): Promise<MainCaptureOutcome> {
  const wasVisible = !!findWindow("Handy", 0);
  const dest = join(monthDir, "main-window.png");
  try {
    const win = await showMainWindow();
    await sleep(400); // let the webview finish painting after show()
    screencaptureWindow(win, dest);
    return {
      result: {
        slug: "main-window",
        ok: true,
        note: `window #${win.id} (${win.width}x${win.height}), window capture (-l, no shadow)`,
        file: dest,
      },
      wasVisible,
      win,
    };
  } catch (err) {
    return {
      result: {
        slug: "main-window",
        ok: false,
        note: err instanceof Error ? err.message : String(err),
      },
      wasVisible,
    };
  }
}

async function captureRecordingOverlay(
  monthDir: string,
): Promise<CaptureResult> {
  const dest = join(monthDir, "recording-overlay.png");
  if (isRecording()) {
    return {
      slug: "recording-overlay",
      ok: false,
      note: "Handy was already recording when the run started; not interrupted",
    };
  }

  const bindings = readConfiguredBindings();
  try {
    sendBinding(bindings.transcribe);

    let overlay: HandyWindow | undefined;
    const appearDeadline = Date.now() + 6000;
    while (Date.now() < appearDeadline) {
      overlay = findWindow("Recording", 3);
      if (overlay) break;
      await sleep(200);
    }
    if (!overlay) {
      throw new Error(
        `recording did not start after sending "${bindings.transcribe}" (no overlay window appeared)`,
      );
    }

    await sleep(2000); // let the status pill + visualizer settle
    overlay = findWindow("Recording", 3) ?? overlay;
    screencaptureWindow(overlay, dest);

    // Cancel and confirm the recording stopped + overlay disappeared.
    let stopped = false;
    for (const attempt of [1, 2]) {
      sendBinding(bindings.cancel);
      const deadline = Date.now() + (attempt === 1 ? 6000 : 4000);
      while (Date.now() < deadline) {
        if (!isRecording()) {
          stopped = true;
          break;
        }
        await sleep(250);
      }
      if (stopped) break;
    }
    if (!stopped) {
      throw new Error(
        `cancel binding "${bindings.cancel}" did not stop the recording`,
      );
    }
    const goneDeadline = Date.now() + 3000;
    while (Date.now() < goneDeadline) {
      if (!findWindow("Recording", 3)) break;
      await sleep(200);
    }
    if (findWindow("Recording", 3)) {
      throw new Error("overlay window still on screen after cancel");
    }

    return {
      slug: "recording-overlay",
      ok: true,
      note: `window #${overlay.id} (${overlay.width}x${overlay.height}), window capture (-l, alpha kept); started via "${bindings.transcribe}", cancelled via "${bindings.cancel}"`,
      file: dest,
    };
  } catch (err) {
    if (isRecording()) {
      try {
        sendBinding(bindings.cancel);
      } catch {
        /* reported below */
      }
    }
    return {
      slug: "recording-overlay",
      ok: false,
      note: err instanceof Error ? err.message : String(err),
    };
  }
}

/** Capture every mode into `monthDir`. Leaves Handy in its prior state. */
export async function captureAllModes(
  monthDir: string,
): Promise<CaptureResult[]> {
  if (!existsSync(APP_PATH)) {
    throw new Error(`Handy.app not found at ${APP_PATH}`);
  }
  if (!isHandyRunning()) {
    throw new Error(
      "Handy is not running — start /Applications/Handy.app first.",
    );
  }
  const captures: CaptureResult[] = [];

  const main = await captureMainWindow(monthDir);
  captures.push(main.result);

  // settings-view is skipped (see SKIPPED_MODES).

  captures.push(await captureRecordingOverlay(monthDir));

  // Restore prior main-window visibility (hidden if this run opened it).
  if (!main.wasVisible) {
    const win = findWindow("Handy", 0) ?? main.win;
    if (win) await hideMainWindow(win);
  }
  if (isRecording()) {
    console.error("WARNING: Handy is still recording after the capture run.");
  }
  return captures;
}

/** `--board-only`: reconstruct capture status from the PNGs on disk. */
export function capturesFromDisk(monthDir: string): CaptureResult[] {
  return MODES.map((mode) => {
    const file = join(monthDir, `${mode.slug}.png`);
    return existsSync(file)
      ? { slug: mode.slug, ok: true, note: `existing capture (${mode.slug}.png)`, file }
      : { slug: mode.slug, ok: false, note: "no capture on disk for this month" };
  });
}
