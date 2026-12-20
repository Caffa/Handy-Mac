/**
 * macOS driving helpers for the modes board: CoreGraphics window enumeration,
 * WindowServer captures, and Quartz key/mouse events via /usr/bin/python3
 * (pyobjc's Quartz is available in the system python3; no compile step).
 */
import { readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

export const APP_PATH = "/Applications/Handy.app";
const HANDY_BIN = join(APP_PATH, "Contents/MacOS/handy");
const SETTINGS_PATH = join(
  homedir(),
  "Library",
  "Application Support",
  "com.pais.handy",
  "settings_store.json",
);
const PYTHON = "/usr/bin/python3";

// ── Process helpers ────────────────────────────────────────────────────────

export interface RunResult {
  ok: boolean;
  code: number;
  out: string;
  err: string;
}

export function run(cmd: string[]): RunResult {
  const proc = Bun.spawnSync(cmd, { stdout: "pipe", stderr: "pipe" });
  return {
    ok: proc.exitCode === 0,
    code: proc.exitCode ?? 1,
    out: proc.stdout.toString(),
    err: proc.stderr.toString(),
  };
}

export function runPython(script: string, args: string[] = []): string {
  const res = run([PYTHON, "-c", script, ...args]);
  if (!res.ok) {
    throw new Error(`python helper failed (${res.code}): ${res.err.trim()}`);
  }
  return res.out;
}

export const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

// ── Window enumeration (on-screen Handy windows only) ──────────────────────

const WINDOW_LIST_PY = `
import Quartz
opts = Quartz.kCGWindowListOptionOnScreenOnly | Quartz.kCGWindowListExcludeDesktopElements
wins = Quartz.CGWindowListCopyWindowInfo(opts, Quartz.kCGNullWindowID)
for w in wins:
    if (w.get('kCGWindowOwnerName') or '') != 'Handy':
        continue
    b = w.get('kCGWindowBounds') or {}
    print('%d\\t%d\\t%s\\t%d\\t%d\\t%d\\t%d' % (
        int(w.get('kCGWindowNumber') or 0),
        int(w.get('kCGWindowLayer') or 0),
        (w.get('kCGWindowName') or '').replace('\\t', ' '),
        int(float(b.get('X', 0))), int(float(b.get('Y', 0))),
        int(float(b.get('Width', 0))), int(float(b.get('Height', 0)))))
`;

export interface HandyWindow {
  id: number;
  layer: number;
  name: string;
  x: number;
  y: number;
  width: number;
  height: number;
}

export function listHandyWindows(): HandyWindow[] {
  const out = runPython(WINDOW_LIST_PY);
  return out
    .split("\n")
    .filter((l) => l.trim().length > 0)
    .map((line) => {
      const [id, layer, name, x, y, width, height] = line.split("\t");
      return {
        id: Number(id),
        layer: Number(layer),
        name,
        x: Number(x),
        y: Number(y),
        width: Number(width),
        height: Number(height),
      };
    });
}

export function findWindow(
  name: string,
  layer: number,
  minWidth = 100,
): HandyWindow | undefined {
  return listHandyWindows().find(
    (w) => w.layer === layer && w.name === name && w.width >= minWidth,
  );
}

// ── Quartz input (keys + mouse click) ──────────────────────────────────────

const INPUT_PY = `
import Quartz, sys, time
FLAGS = {54: Quartz.kCGEventFlagMaskCommand, 55: Quartz.kCGEventFlagMaskCommand,
         56: Quartz.kCGEventFlagMaskShift, 60: Quartz.kCGEventFlagMaskShift,
         58: Quartz.kCGEventFlagMaskAlternate, 61: Quartz.kCGEventFlagMaskAlternate,
         59: Quartz.kCGEventFlagMaskControl, 62: Quartz.kCGEventFlagMaskControl}
src = Quartz.CGEventSourceCreate(Quartz.kCGEventSourceStateHIDSystemState)
def post(ev, flags):
    Quartz.CGEventSetFlags(ev, flags)
    Quartz.CGEventPost(Quartz.kCGHIDEventTap, ev)
mode = sys.argv[1]
if mode == 'key':
    key = int(sys.argv[2])
    mods = [int(x) for x in sys.argv[3].split(',') if x]
    flags = 0
    for m in mods:
        flags |= FLAGS.get(m, 0)
        post(Quartz.CGEventCreateKeyboardEvent(src, m, True), flags)
        time.sleep(0.04)
    time.sleep(0.08)
    post(Quartz.CGEventCreateKeyboardEvent(src, key, True), flags)
    time.sleep(0.07)
    post(Quartz.CGEventCreateKeyboardEvent(src, key, False), flags)
    time.sleep(0.04)
    for m in reversed(mods):
        flags &= ~FLAGS.get(m, 0)
        post(Quartz.CGEventCreateKeyboardEvent(src, m, False), flags)
        time.sleep(0.04)
elif mode == 'click':
    pt = Quartz.CGPointMake(float(sys.argv[2]), float(sys.argv[3]))
    post(Quartz.CGEventCreateMouseEvent(src, Quartz.kCGEventMouseMoved, pt, Quartz.kCGMouseButtonLeft), 0)
    time.sleep(0.08)
    post(Quartz.CGEventCreateMouseEvent(src, Quartz.kCGEventLeftMouseDown, pt, Quartz.kCGMouseButtonLeft), 0)
    time.sleep(0.06)
    post(Quartz.CGEventCreateMouseEvent(src, Quartz.kCGEventLeftMouseUp, pt, Quartz.kCGMouseButtonLeft), 0)
`;

// macOS virtual keycodes (ANSI layout).
const KEYCODES: Record<string, number> = {
  a: 0, s: 1, d: 2, f: 3, h: 4, g: 5, z: 6, x: 7, c: 8, v: 9, b: 11,
  q: 12, w: 13, e: 14, r: 15, y: 16, t: 17, "1": 18, "2": 19, "3": 20,
  "4": 21, "6": 22, "5": 23, "=": 24, "9": 25, "7": 26, "-": 27, "8": 28,
  "0": 29, "]": 30, o: 31, u: 32, "[": 33, i: 34, p: 35, return: 36,
  l: 37, j: 38, "'": 39, k: 40, ";": 41, "\\": 42, ",": 43, "/": 44,
  n: 45, m: 46, ".": 47, tab: 48, space: 49, "`": 50, delete: 51,
  escape: 53,
};
const MODIFIER_KEYCODES: Record<string, number> = {
  ctrl_left: 59, ctrl_right: 62, control_left: 59, control_right: 62,
  shift_left: 56, shift_right: 60,
  option_left: 58, option_right: 61, alt_left: 58, alt_right: 61,
  command_left: 55, command_right: 54, cmd_left: 55, cmd_right: 54,
};

export function parseBinding(binding: string): { key: number; mods: number[] } {
  const tokens = binding
    .split("+")
    .map((t) => t.trim().toLowerCase())
    .filter(Boolean);
  if (tokens.length === 0) throw new Error("empty key binding");
  const keyToken = tokens[tokens.length - 1];
  const key = KEYCODES[keyToken];
  if (key === undefined) {
    throw new Error(`unsupported key "${keyToken}" in binding "${binding}"`);
  }
  const mods = tokens.slice(0, -1).map((t) => {
    const code = MODIFIER_KEYCODES[t];
    if (code === undefined) {
      throw new Error(`unsupported modifier "${t}" in binding "${binding}"`);
    }
    return code;
  });
  return { key, mods };
}

const DEFAULT_BINDINGS: Record<string, string> = {
  transcribe: "option+space",
  cancel: "escape",
};

/** Read the user's configured handy_keys bindings (defaults when unreadable). */
export function readConfiguredBindings(): Record<string, string> {
  const bindings: Record<string, string> = { ...DEFAULT_BINDINGS };
  try {
    const raw = JSON.parse(readFileSync(SETTINGS_PATH, "utf8")) as {
      settings?: { bindings?: Record<string, { current_binding?: string }> };
    };
    const stored = raw.settings?.bindings ?? {};
    for (const id of Object.keys(bindings)) {
      const value = stored[id]?.current_binding;
      if (value) bindings[id] = value;
    }
  } catch {
    // Fall back to defaults (fresh install / unreadable settings).
  }
  return bindings;
}

/** Post a key + modifier chord using the exact (left/right) modifier keys. */
export function sendBinding(binding: string): void {
  const { key, mods } = parseBinding(binding);
  runPython(INPUT_PY, ["key", String(key), mods.join(",")]);
}

export function clickAt(x: number, y: number): void {
  runPython(INPUT_PY, ["click", String(x), String(y)]);
}

// ── Handy state + window show/hide ─────────────────────────────────────────

export function isHandyRunning(): boolean {
  return run(["pgrep", "-f", `${APP_PATH}/Contents/MacOS/handy`]).ok;
}

export function isRecording(): boolean {
  return run([HANDY_BIN, "--is-recording"]).out.trim() === "recording";
}

/** `open -a Handy` triggers RunEvent::Reopen -> show_main_window(); poll until on screen. */
export async function showMainWindow(timeoutMs = 6000): Promise<HandyWindow> {
  run(["open", "-a", APP_PATH]);
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const win = findWindow("Handy", 0);
    if (win) return win;
    await sleep(250);
  }
  throw new Error(`main window did not appear on screen within ${timeoutMs}ms`);
}

/** Click the traffic-light close button; the app hides the window on CloseRequested. */
export async function hideMainWindow(win: HandyWindow): Promise<void> {
  clickAt(win.x + 14, win.y + 14);
  const deadline = Date.now() + 3000;
  while (Date.now() < deadline) {
    if (!findWindow("Handy", 0)) return;
    await sleep(200);
  }
}
