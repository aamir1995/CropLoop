// CropLoop frontend: expanded result / gear panel only (beta.5).
//
// Capture is native — the selection rectangle and floating toolbar
// are never a webview — so this code runs only in the single lazy
// borderless panel (label "main") expanded from the toolbar: the
// result after Stop (making-the-GIF progress + Cancel included,
// then the plain-language result card: preview, size first, saved
// location, Copy GIF, Open folder, Make smaller with estimated
// sizes, Record again, Delete with an inline confirm, Done) or the
// gear sections (settings / help / diagnostics / recovery). Esc
// collapses the panel back to the compact toolbar; the backend
// decides what a collapse means and never discards a take for it.
// There is no main-window capture view and no bottom control bar;
// quick settings (preset, frame rate, quality, cursor, mode, delay)
// live on the toolbar and are not edited here. Welcome is a minimal
// prompt kept only so a backend that still requests that view cannot
// strand the user.
//
// State model (unchanged from beta.2): the backend snapshot is the
// single source of truth. The frontend fetches the full UiState on
// load and receives the same payload on every change
// ("ui-state-changed"), including terminal encode states
// (ready / cancelled / failed) and the backend-requested view with a
// sequence number. One-shot events (encode-progress etc.) are only an
// optimisation, so an event fired before this webview registered its
// listeners can no longer strand the UI in an empty state. Every
// state renders real content or an error with a retry — never bare
// loading.
//
// Browser preview: append ?view=result|settings|help|diagnostics|
// recovery|welcome to the Vite URL; a clearly-labelled demo state is
// used when there is no Tauri backend.

import { convertFileSrc, invoke, isTauri } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";

// ---------------------------------------------------------------------------
// Backend contract (commands + events implemented in src-tauri)
// ---------------------------------------------------------------------------

type Quality = "Small" | "Balanced" | "Sharp";
type View = "welcome" | "settings" | "help" | "diagnostics" | "result" | "recovery";
type EncodeStatus = "idle" | "encoding" | "cancelled" | "failed" | "ready";
type Phase = "idle" | "recording" | "paused" | "encoding" | "result";

interface ResultInfo {
  gifPath: string;
  spoolPath: string;
  width: number;
  height: number;
  durationMs: number;
  droppedFrames: number;
  frames: number;
  sizeBytes: number;
  quality: Quality;
}

interface SettingsInfo {
  fps: number;
  quality: Quality;
  cursorEnabled: boolean;
  clickHighlights: boolean;
  saveDir: string | null;
  pauseHotkey: string;
  stopHotkey: string;
  askFirst: boolean;
  onboardingSeen: boolean;
}

interface RecoveryInfo {
  spoolPath: string;
  width: number;
  height: number;
  frames: number;
  durationMs: number;
  cleanEnd: boolean;
  truncated: boolean;
  sizeBytes: number;
}

interface UiState {
  version: string;
  stateSeq: number;
  view: View;
  viewSeq: number;
  phase: Phase;
  encodeStatus: EncodeStatus;
  encoding: boolean;
  framesDone: number;
  framesTotal: number;
  result: ResultInfo | null;
  encodeError: string | null;
  canRetry: boolean;
  settings: SettingsInfo;
  recovery: RecoveryInfo[];
  hotkeyError: string | null;
  recentErrors: string[];
  elapsedMs: number;
  regionWidth: number;
  regionHeight: number;
}

interface EncodeProgress {
  framesDone: number;
  framesTotal: number;
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

function el<T extends HTMLElement>(selector: string): T {
  const node = document.querySelector<T>(selector);
  if (!node) throw new Error(`Missing element: ${selector}`);
  return node;
}

function errorText(err: unknown): string {
  if (typeof err === "string" && err.trim()) return err;
  if (err instanceof Error && err.message) return err.message;
  return "Something went wrong.";
}

function runningUnderTauri(): boolean {
  try {
    return isTauri();
  } catch {
    return false;
  }
}

function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return "unknown size";
  if (bytes < 1024) return `${Math.round(bytes)} B`;
  const units = ["KB", "MB", "GB"];
  let value = bytes / 1024;
  let unit = units[0];
  for (let i = 1; i < units.length && value >= 1024; i += 1) {
    value /= 1024;
    unit = units[i];
  }
  const text = value >= 100 ? value.toFixed(0) : value.toFixed(1).replace(/\.0$/, "");
  return `${text} ${unit}`;
}

function formatDuration(durationMs: number): string {
  return `${(Math.max(0, durationMs) / 1000).toFixed(1)} seconds`;
}

/** mm:ss clock (h:mm:ss past an hour), for the recording notice. */
function formatClock(durationMs: number): string {
  const totalSeconds = Math.floor(Math.max(0, durationMs) / 1000);
  const seconds = totalSeconds % 60;
  const minutes = Math.floor(totalSeconds / 60) % 60;
  const hours = Math.floor(totalSeconds / 3600);
  const mm = String(minutes).padStart(2, "0");
  const ss = String(seconds).padStart(2, "0");
  return hours > 0 ? `${hours}:${mm}:${ss}` : `${mm}:${ss}`;
}

type StatusKind = "info" | "success" | "error";

function makeStatus(node: HTMLElement) {
  let timer: number | undefined;
  return (message: string, kind: StatusKind = "info", persist = false): void => {
    window.clearTimeout(timer);
    node.textContent = message;
    node.classList.toggle("status-success", kind === "success");
    node.classList.toggle("status-error", kind === "error");
    if (message && !persist) {
      timer = window.setTimeout(
        () => {
          node.textContent = "";
          node.classList.remove("status-success", "status-error");
        },
        kind === "error" ? 10_000 : 5_000,
      );
    }
  };
}

/** Invoke with a timeout so a stuck backend becomes error + retry, not loading forever. */
async function invokeWithTimeout<T>(command: string, ms = 8_000): Promise<T> {
  let timer: number | undefined;
  const timeout = new Promise<never>((_, reject) => {
    timer = window.setTimeout(
      () => reject(new Error("CropLoop did not answer. It may still be starting.")),
      ms,
    );
  });
  try {
    return await Promise.race([invoke<T>(command), timeout]);
  } finally {
    window.clearTimeout(timer);
  }
}

// ---------------------------------------------------------------------------
// App state
// ---------------------------------------------------------------------------

const MB = 1024 * 1024;
const VIEWS: View[] = ["welcome", "result", "settings", "help", "diagnostics", "recovery"];
const SHEET_VIEWS: View[] = ["settings", "help", "diagnostics", "recovery"];

const demoSettings: SettingsInfo = {
  fps: 10,
  quality: "Balanced",
  cursorEnabled: true,
  clickHighlights: true,
  saveDir: null,
  pauseHotkey: "Ctrl+Alt+Shift+P",
  stopHotkey: "Ctrl+Alt+Shift+S",
  askFirst: false,
  onboardingSeen: false,
};

function demoState(view: View): UiState {
  return {
    version: "preview",
    stateSeq: 1,
    view,
    viewSeq: 1,
    phase: view === "result" ? "result" : "idle",
    encodeStatus: view === "result" ? "ready" : "idle",
    encoding: false,
    framesDone: 0,
    framesTotal: 0,
    result:
      view === "result"
        ? {
            gifPath: "Pictures/CropLoop/preview.gif",
            spoolPath: "preview.spool",
            width: 1280,
            height: 720,
            durationMs: 7200,
            droppedFrames: 2,
            frames: 72,
            sizeBytes: Math.round(1.8 * MB),
            quality: "Balanced",
          }
        : null,
    encodeError: null,
    canRetry: false,
    settings: demoSettings,
    recovery:
      view === "recovery"
        ? [
            {
              spoolPath: "preview-recovery.spool",
              width: 800,
              height: 450,
              frames: 40,
              durationMs: 4000,
              cleanEnd: false,
              truncated: false,
              sizeBytes: 512 * 1024,
            },
          ]
        : [],
    hotkeyError: null,
    recentErrors: [],
    elapsedMs: 0,
    regionWidth: 1280,
    regionHeight: 720,
  };
}

let ui: UiState | null = null;
let currentView: View = "settings";
let appliedViewSeq = 0;
let appliedStateSeq = 0;
let loaded = false;

// Result-card local state (not backend truth).
let resultBusy = false;
let cancelBusy = false;
// Delete asks inline in the card; this is only whether that
// confirm is showing, never a step towards deleting by itself.
let deleteConfirmOpen = false;
// Make-smaller choices expanded in the card, plus any extra
// one-step re-exports still owed by a two-step choice (the
// backend re-exports one step at a time; see startMakeSmaller).
// The baseline is the result the in-flight step started from: a
// step only earns the next one if it actually advanced that
// result (see handleSmallerTransition), because the backend
// keeps the current GIF unchanged when a re-export would not
// shrink it — chaining blindly would just repeat the same step.
interface SmallerBaseline {
  gifPath: string;
  spoolPath: string;
  quality: Quality;
  sizeBytes: number;
  frames: number;
  width: number;
  height: number;
  encodeStatus: EncodeStatus;
}
let smallerOpen = false;
let pendingSmallerSteps = 0;
let smallerBaseline: SmallerBaseline | null = null;
let smallerSawEncoding = false;
// Result signature for which no smaller option remains (a step
// kept the GIF unchanged, or frames were already thinned):
// estimates for it would promise a shrink that cannot happen.
let smallerExhaustedSignature: string | null = null;
let smallerSignature: string | null = null;
let previewSrc = "";

// Gear-sheet settings local state.
let settingsDirty = false;
let settingsSaving = false;
let settingsAppliedOnce = false;
let folderDirty = false;
// Count, not a flag: saving-option saves can queue behind each other.
let gearSaveCount = 0;

// Settings saves are serialised through a queue of field-scoped
// patches (see queueSettingsSave): only the fields a gear-sheet
// control owns are sent, and the backend merges them into the
// controller's current settings, so a save built on a stale
// snapshot can never revert a newer toolbar choice (fps,
// quality, cursor — never patched here). Acknowledged settings
// are what the gear-sheet controls render from, because a state
// snapshot can lag a save this window just made; the toolbar
// fields and onboardingSeen are refreshed from every snapshot,
// as this window never patches them.
type SettingsPatch = Partial<
  Pick<
    SettingsInfo,
    "saveDir" | "askFirst" | "clickHighlights" | "pauseHotkey" | "stopHotkey"
  >
>;
let acknowledgedSettings: SettingsInfo | null = null;
let settingsSaveQueue: Promise<void> = Promise.resolve();

// Diagnostics local state.
let diagnosticsLoaded = false;

// Recovery local state. The list is rebuilt only when the recovery
// data actually changes (signature cache), so state refreshes cannot
// cancel an armed discard or steal focus; armed and busy state live
// here, keyed by spool path, so they also survive a rebuild when
// the data does change.
let recoverySignature: string | null = null;
const recoveryArmed = new Set<string>();
const recoveryBusy = new Set<string>();
const recoveryArmTimers = new Map<string, number>();

// Clock interpolation between backend elapsed updates (~4/s while
// recording): base value + when it arrived; paused freezes it. Only
// used by the minimal recording notice in the result panel — the
// live seconds during capture are on the rectangle and toolbar.
let clockBaseMs = 0;
let clockBaseAt = 0;
let clockPhase: Phase = "idle";

const setGlobalStatus = makeStatus(el<HTMLParagraphElement>("#global-status"));
const setResultStatus = makeStatus(el<HTMLParagraphElement>("#result-status"));
const setSettingsStatus = makeStatus(el<HTMLParagraphElement>("#settings-status"));
const setWelcomeStatus = makeStatus(el<HTMLParagraphElement>("#welcome-status"));
const setDiagnosticsStatus = makeStatus(el<HTMLParagraphElement>("#diagnostics-status"));
const setRecoveryStatus = makeStatus(el<HTMLParagraphElement>("#recovery-status"));

/** Busy while a take/encode/save dialogue owns the session: gear
 * saving options lock, and recovery offers cannot start. Lock on
 * the phase, not just the encoding flag — while the
 * ask-before-saving dialogue is open the phase is already
 * "encoding" but no encode is running yet. */
function sessionBusy(): boolean {
  if (!ui) return false;
  return ui.phase !== "idle" && ui.phase !== "result" ? true : ui.encoding;
}

// ---------------------------------------------------------------------------
// Navigation
// ---------------------------------------------------------------------------

function showView(view: View, focusHeading = false): void {
  currentView = view;
  for (const v of VIEWS) {
    el<HTMLElement>(`#view-${v}`).hidden = v !== view;
  }
  // Section navigation belongs to the gear sections only; the
  // result and welcome prompt are single-purpose surfaces.
  el<HTMLElement>("#sheet-nav").hidden = !SHEET_VIEWS.includes(view);
  document.querySelectorAll<HTMLButtonElement>(".nav-btn").forEach((btn) => {
    const active = btn.dataset.view === view;
    btn.classList.toggle("nav-active", active);
    if (active) btn.setAttribute("aria-current", "page");
    else btn.removeAttribute("aria-current");
  });
  document.title =
    view === "result"
      ? "CropLoop — Recording"
      : view === "welcome"
        ? "CropLoop — Welcome"
        : `CropLoop — ${view[0].toUpperCase()}${view.slice(1)}`;
  if (runningUnderTauri()) {
    // Fire-and-forget: lets the backend respect unsaved settings
    // edits when recording starts.
    void invoke("report_view", { view }).catch(() => undefined);
  }
  if (view === "diagnostics" && !diagnosticsLoaded) {
    void loadDiagnostics(false);
  }
  if (focusHeading || view === "welcome") {
    el<HTMLElement>(`#view-${view} h2`).focus({ preventScroll: true });
  }
  el<HTMLElement>("#stage").scrollTo({ top: 0 });
}

/**
 * Collapse this panel back to the compact toolbar. Collapsing is
 * deliberately not Done: the backend decides what it means (keep
 * expanded for encoding progress, destroy the webview with the
 * take retained, or quit when nothing else is alive), so Esc and
 * the collapse button never discard a take. Requires the
 * window-close permission in the app capability; if it is missing
 * the user is told to use Esc rather than silently doing nothing.
 */
async function closeSurface(): Promise<void> {
  if (!runningUnderTauri()) {
    setGlobalStatus("Browser preview — there is no panel to collapse.", "info", true);
    return;
  }
  // Encoding progress + cancel live in the result panel: go there
  // instead of asking the backend to refuse the close. The phase
  // check also covers the ask-before-saving dialogue, when the
  // phase is "encoding" but no encode is running yet — closing
  // then must not strand the dialogue.
  if ((ui?.encoding || ui?.phase === "encoding") && currentView !== "result") {
    showView("result", true);
    return;
  }
  try {
    await getCurrentWindow().close();
  } catch {
    setGlobalStatus(
      "Could not collapse from here — press Esc or use the collapse button instead.",
      "error",
      true,
    );
  }
}

// ---------------------------------------------------------------------------
// Rendering from backend state
// ---------------------------------------------------------------------------

function applyState(next: UiState): void {
  // Ignore stale payloads (initial fetch resolving after a newer
  // ui-state-changed event, or vice versa).
  if (loaded && next.stateSeq < appliedStateSeq) return;
  appliedStateSeq = Math.max(appliedStateSeq, next.stateSeq);
  const firstLoad = !loaded;
  const previousSeq = appliedViewSeq;
  const previous = ui;
  const wasEncoding = previous?.encoding ?? false;
  ui = next;
  loaded = true;
  // Seed the acknowledged settings once; afterwards the fields
  // this window never patches — the toolbar's fps/quality/cursor
  // and onboardingSeen (owned by the backend command) — are taken
  // from snapshots, so a toolbar change shows up here instead of
  // leaving a stale base behind. Gear-sheet fields keep their
  // acknowledged values, as a snapshot can lag a save this
  // window just made.
  acknowledgedSettings = acknowledgedSettings
    ? {
        ...acknowledgedSettings,
        fps: next.settings.fps,
        quality: next.settings.quality,
        cursorEnabled: next.settings.cursorEnabled,
        onboardingSeen: next.settings.onboardingSeen,
      }
    : { ...next.settings };
  el<HTMLElement>("#loading-panel").hidden = true;
  el<HTMLSpanElement>("#version").textContent = next.version;

  const recoveryBadge = el<HTMLSpanElement>("#recovery-count");
  recoveryBadge.hidden = next.recovery.length === 0;
  recoveryBadge.textContent = String(next.recovery.length);

  // Backend-requested view: apply only when the sequence advances, so
  // local navigation is never overridden by a state refresh.
  if (next.viewSeq > appliedViewSeq || firstLoad) {
    appliedViewSeq = next.viewSeq;
    showView(next.view, previousSeq !== 0);
  }

  clockBaseMs = next.elapsedMs;
  clockBaseAt = performance.now();
  clockPhase = next.phase;
  renderClock();
  renderResult();
  renderSettingsFromState();
  renderRecovery();
  // Busy lock can change without the recovery data changing.
  for (const recovery of next.recovery) paintRecoveryItem(recovery.spoolPath);
  renderRecentErrors();
  el<HTMLInputElement>("#show-welcome").checked = !next.settings.onboardingSeen;
  // Make-smaller chain + result status follow state transitions,
  // not just clicks: the persistent "Making a smaller GIF…"
  // status must not outlive the encode it describes, and a
  // status about a previous take must not greet the next one.
  if (!handleSmallerTransition(next)) {
    const settled =
      wasEncoding &&
      !next.encoding &&
      (next.encodeStatus === "ready" ||
        next.encodeStatus === "cancelled" ||
        next.encodeStatus === "failed");
    const recordingStarted =
      (next.phase === "recording" || next.phase === "paused") &&
      previous?.phase !== "recording" &&
      previous?.phase !== "paused";
    const takeReplaced =
      !!previous?.result &&
      !!next.result &&
      previous.result.spoolPath !== next.result.spoolPath &&
      !next.encoding;
    if (settled || recordingStarted || takeReplaced) setResultStatus("");
  }
  // The welcome "don't show again" checkbox keeps its own state
  // (default ticked); it is persisted on toggle / Get started.
}

/**
 * Make-smaller choices in plain language, with rough estimated
 * sizes. Each step is one backend re-export (one quality step
 * down, or thinning frames at the bottom step); a two-step choice
 * chains them via pendingSmallerSteps. The factors are rough
 * proportions of the current file for each step, labelled with ~
 * wherever shown — the real size depends on the picture. No
 * preset names reach the card.
 */
interface SmallerChoice {
  steps: number;
  factor: number;
  title: string;
  description: string;
}

function smallerChoices(quality: Quality): SmallerChoice[] {
  switch (quality) {
    case "Sharp":
      return [
        {
          steps: 1,
          factor: 0.6,
          title: "A bit smaller",
          description: "Same picture size, a little less fine detail. Still looks crisp.",
        },
        {
          steps: 2,
          factor: 0.6 * 0.35,
          title: "Much smaller",
          description:
            "Half the width and height, with a little less fine detail. Text may look softer.",
        },
      ];
    case "Balanced":
      return [
        {
          steps: 1,
          factor: 0.35,
          title: "Smaller",
          description:
            "Half the width and height. Text may look softer, but it is fine for most sharing.",
        },
        {
          steps: 2,
          factor: 0.35 * 0.6,
          title: "Smallest",
          description:
            "Half the width and height, and fewer frames each second, so motion looks less smooth.",
        },
      ];
    case "Small":
      // Already half picture size; thinning frames is the one
      // step left, and repeating it would remake the same file.
      return [
        {
          steps: 1,
          factor: 0.6,
          title: "Smaller",
          description:
            "Fewer frames each second, so motion looks a little less smooth. The picture size stays the same.",
        },
      ];
  }
}

/** Rough size after the strongest Make smaller choice, for the
 * large-file suggestion. */
function smallestEstimate(result: ResultInfo): number {
  const choices = smallerChoices(result.quality);
  return result.sizeBytes * choices[choices.length - 1].factor;
}

/** Identity of one exact result, for the exhausted check: a new
 * take (different spool) never inherits it, even at the same
 * size and quality. */
function resultSignature(result: ResultInfo): string {
  return JSON.stringify([
    result.gifPath,
    result.spoolPath,
    result.quality,
    result.sizeBytes,
    result.frames,
    result.width,
    result.height,
  ]);
}

function smallerExhausted(result: ResultInfo | null): boolean {
  return !!result && smallerExhaustedSignature === resultSignature(result);
}

function qualityRank(quality: Quality): number {
  return quality === "Sharp" ? 2 : quality === "Balanced" ? 1 : 0;
}

/**
 * Did a re-export step actually advance the result it started
 * from? Progress is a quality step down, fewer frames (the
 * thinning step), or a smaller picture — at no larger a file
 * size. An unchanged result (the backend kept the current GIF
 * because the re-export would not shrink it) and a larger file
 * are both no progress: chaining the next step then would
 * repeat the same step or compound a worse file. Equal size
 * with a quality step down still counts — the next step is a
 * different, stronger encode, not a repeat.
 */
function smallerStepProgressed(base: SmallerBaseline, result: ResultInfo): boolean {
  return (
    result.gifPath === base.gifPath &&
    result.spoolPath === base.spoolPath &&
    result.sizeBytes <= base.sizeBytes &&
    (qualityRank(result.quality) < qualityRank(base.quality) ||
      result.frames < base.frames ||
      result.width < base.width ||
      result.height < base.height)
  );
}

/** The step returned the result it started from, untouched. */
function smallerStepUnchanged(base: SmallerBaseline, result: ResultInfo): boolean {
  return (
    result.gifPath === base.gifPath &&
    result.spoolPath === base.spoolPath &&
    result.quality === base.quality &&
    result.sizeBytes === base.sizeBytes &&
    result.frames === base.frames &&
    result.width === base.width &&
    result.height === base.height
  );
}

/** Drop any in-flight / owed Make smaller step without touching
 * the status line (callers set the message that fits). */
function abandonSmallerChain(): void {
  pendingSmallerSteps = 0;
  smallerBaseline = null;
  smallerSawEncoding = false;
}

/** Rebuild the choice buttons only when what they show changes,
 * so state refreshes cannot drop keyboard focus mid-card. The
 * signature covers the whole result and the exhausted flag, so
 * estimates are rebuilt — or removed — when either changes,
 * not just when quality or size does. */
function renderSmallerChoices(result: ResultInfo | null, disabled: boolean): void {
  const exhausted = smallerExhausted(result);
  const signature = result
    ? `${resultSignature(result)}|${disabled}|${exhausted}`
    : "none";
  if (signature === smallerSignature) return;
  smallerSignature = signature;
  const wrap = el<HTMLDivElement>("#smaller-choices");
  wrap.replaceChildren();
  // No choices (and no estimates) when none can shrink this GIF.
  if (!result || exhausted) return;
  for (const choice of smallerChoices(result.quality)) {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "smaller-choice";
    btn.disabled = disabled;
    const title = document.createElement("span");
    title.className = "smaller-choice-title";
    title.textContent = choice.title;
    const estimate = document.createElement("span");
    estimate.className = "smaller-choice-estimate";
    estimate.textContent = `about ~${formatBytes(result.sizeBytes * choice.factor)}`;
    const description = document.createElement("span");
    description.className = "smaller-choice-desc";
    description.textContent = choice.description;
    btn.append(title, estimate, description);
    btn.addEventListener("click", () => startMakeSmaller(choice.steps));
    wrap.append(btn);
  }
}

/**
 * Start making the GIF smaller by `steps` backend steps. The
 * first runs now; any extra step is owed only if this one
 * actually advances the result (handleSmallerTransition).
 * Progress + Cancel show in this same panel. The baseline also
 * guards the gap before the encoding snapshot arrives, when
 * `ui.encoding` is still false and a second click could
 * otherwise dispatch a duplicate step.
 */
function startMakeSmaller(steps: number): void {
  if (resultBusy || ui?.encoding || !ui?.result || smallerBaseline) return;
  if (steps < 1 || smallerExhausted(ui.result)) return;
  const { result } = ui;
  const baseline: SmallerBaseline = {
    gifPath: result.gifPath,
    spoolPath: result.spoolPath,
    quality: result.quality,
    sizeBytes: result.sizeBytes,
    frames: result.frames,
    width: result.width,
    height: result.height,
    encodeStatus: ui.encodeStatus,
  };
  smallerBaseline = baseline;
  smallerSawEncoding = false;
  smallerOpen = false;
  deleteConfirmOpen = false;
  pendingSmallerSteps = Math.max(0, steps - 1);
  setResultStatus("Making a smaller GIF…", "info", true);
  renderResult();
  void invoke("reexport_smaller").catch((err) => {
    // Only clear our own step; a newer one is not ours to drop.
    if (smallerBaseline !== baseline) return;
    abandonSmallerChain();
    setResultStatus(errorText(err), "error", true);
    renderResult();
  });
}

/**
 * Follow an in-flight Make smaller step through backend state
 * transitions. Returns true when it owned the result status
 * (set or cleared it), so applyState's generic clearing stays
 * out of the way.
 *
 * A step settles on a terminal status with real evidence it ran:
 * encoding was seen, the result advanced past the baseline, or
 * the terminal status differs from the one at dispatch. A ready
 * snapshot with the unchanged result and none of that evidence
 * may predate the dispatch, so it is not mistaken for a
 * no-progress settle. Cancelling or failing drops the rest of
 * the chain — the GIF on disk is whatever the last finished
 * step made, and the cancelled / error sections say so, so the
 * persistent "Making…" status is simply cleared.
 */
function handleSmallerTransition(next: UiState): boolean {
  const base = smallerBaseline;
  if (!base) return false;
  if (next.encoding) smallerSawEncoding = true;

  // A different take (or a new recording) means this chain is
  // obsolete: never chain a step onto a GIF it did not start
  // from, and do not leave its status behind for the new take.
  const result = next.result;
  if (
    next.phase === "recording" ||
    next.phase === "paused" ||
    (result && (result.gifPath !== base.gifPath || result.spoolPath !== base.spoolPath))
  ) {
    abandonSmallerChain();
    setResultStatus("");
    return true;
  }

  const terminal =
    !next.encoding &&
    (next.encodeStatus === "ready" ||
      next.encodeStatus === "cancelled" ||
      next.encodeStatus === "failed");
  if (!terminal) return false;
  const progressed = !!result && smallerStepProgressed(base, result);
  const evidence =
    smallerSawEncoding || progressed || next.encodeStatus !== base.encodeStatus;
  // Still owned: keep the "Making…" status until the step's own
  // settle arrives, rather than letting generic clearing take it.
  if (!evidence) return true;

  const remaining = pendingSmallerSteps;
  abandonSmallerChain();

  if (next.encodeStatus !== "ready" || !result) {
    setResultStatus("");
    renderResult();
    return true;
  }

  if (!progressed) {
    // Same or larger: stop here rather than loop the same step.
    // An unchanged result also proves the estimates wrong for
    // this GIF, so they are removed and the choice disabled; a
    // larger file at a lower quality may still shrink on a
    // manual retry, so only the chain stops.
    if (smallerStepUnchanged(base, result)) {
      smallerExhaustedSignature = resultSignature(result);
      setResultStatus(
        `That didn't make it smaller, so your GIF was kept as it was (${formatBytes(result.sizeBytes)}).`,
        "info",
        true,
      );
    } else {
      setResultStatus(
        `That step made the file larger (${formatBytes(result.sizeBytes)}), so no further step was taken.`,
        "info",
        true,
      );
    }
    renderResult();
    return true;
  }

  // A thinning step (already the bottom quality) is the last
  // one there is: repeating it would remake the same file, so
  // its estimates come off the card with this result.
  if (base.quality === "Small") {
    smallerExhaustedSignature = resultSignature(result);
  }
  if (remaining > 0 && !smallerExhausted(result)) {
    startMakeSmaller(remaining);
  } else {
    setResultStatus(`Smaller GIF ready — now ${formatBytes(result.sizeBytes)}.`, "success");
    renderResult();
  }
  return true;
}

function renderResult(): void {
  if (!ui) return;
  const { result, encoding, encodeStatus, phase } = ui;
  const heading = el<HTMLHeadingElement>("#result-heading");
  const recordingNotice = el<HTMLElement>("#result-recording");
  const previewWrap = el<HTMLDivElement>("#preview-wrap");
  const preview = el<HTMLImageElement>("#preview");
  const previewError = el<HTMLParagraphElement>("#preview-error");
  const empty = el<HTMLDivElement>("#result-empty");
  const emptyText = el<HTMLParagraphElement>("#result-empty-text");
  const facts = el<HTMLParagraphElement>("#result-facts");
  const pathLine = el<HTMLParagraphElement>("#result-path");
  const sizeBadge = el<HTMLParagraphElement>("#size-badge");
  const encodeSection = el<HTMLElement>("#encode-section");
  const cancelledSection = el<HTMLElement>("#cancelled-section");
  const errorSection = el<HTMLElement>("#error-section");
  const hasTake = !!result || encodeStatus === "cancelled" || encodeStatus === "failed";
  // No smaller option can shrink this exact GIF (see
  // smallerExhaustedSignature): estimates come off the card and
  // Make smaller disables instead of offering a futile re-export.
  const exhausted = smallerExhausted(result);

  // Route back to the retained take from the gear panel:
  // collapsing the result panel keeps the take, so "Last
  // recording" reopens
  // it (preview, Copy GIF, Make smaller, Try again). Unavailable when there is
  // no take to show; available while encoding, so progress and
  // Cancel stay reachable from the sheet too.
  const lastRecording = el<HTMLButtonElement>("#nav-last-recording");
  const lastAvailable = hasTake || encoding || phase === "encoding";
  lastRecording.disabled = !lastAvailable;
  lastRecording.title = lastAvailable
    ? "Open the last recording"
    : "No recording yet — record something first";

  heading.textContent = encoding
    ? result
      ? "Making it smaller…"
      : "Making your GIF…"
    : result
      ? "Your GIF is ready"
      : encodeStatus === "cancelled"
        ? "Making the GIF was cancelled"
        : encodeStatus === "failed"
          ? "Something went wrong"
          : phase === "recording" || phase === "paused"
            ? "Recording in progress"
            : "Recording";

  const recording = phase === "recording" || phase === "paused";
  recordingNotice.hidden = !recording;
  if (recording) {
    el<HTMLSpanElement>("#phase-dot").className =
      "phase-dot" + (phase === "recording" ? " phase-recording" : " phase-paused");
    el<HTMLSpanElement>("#result-recording-text").textContent =
      phase === "paused"
        ? `Paused. Resume or stop from the toolbar, or with ${ui.settings.pauseHotkey} / ${ui.settings.stopHotkey}.`
        : `Recording… stop from the toolbar or with ${ui.settings.stopHotkey}; pause with ${ui.settings.pauseHotkey}. The GIF preview will appear here when encoding finishes.`;
  }

  previewWrap.hidden = !result;
  if (result) {
    let src = "";
    try {
      src = convertFileSrc(result.gifPath);
    } catch {
      src = "";
    }
    if (src !== previewSrc) {
      previewSrc = src;
      previewError.hidden = true;
      preview.hidden = !src;
      if (src) preview.src = src;
      else {
        preview.removeAttribute("src");
        previewError.hidden = false;
      }
    }
  } else {
    previewSrc = "";
    preview.removeAttribute("src");
  }

  const showEmpty = !result && !encoding && !recording && !hasTake;
  empty.hidden = !showEmpty;
  if (showEmpty) {
    emptyText.textContent = runningUnderTauri()
      ? "No recording yet. Drag to select an area, then press Record on the floating toolbar — the finished GIF will appear here."
      : "No recording to show. (Browser preview — not running under Tauri.)";
  }

  facts.hidden = !result;
  pathLine.hidden = !result;
  if (result) {
    // Size first — it is what decides whether the GIF can be
    // shared — then picture size and length.
    const size = document.createElement("span");
    size.className = "facts-size";
    size.textContent = formatBytes(result.sizeBytes);
    const rest = document.createElement("span");
    rest.textContent =
      ` · ${result.width}×${result.height} · ${formatDuration(result.durationMs)}` +
      (result.droppedFrames > 0
        ? ` · ${result.droppedFrames} dropped frame${result.droppedFrames === 1 ? "" : "s"}`
        : "");
    facts.replaceChildren(size, rest);
    facts.title = `${result.frames} frames · length ${formatClock(result.durationMs)}`;
    pathLine.textContent = `Saved to ${result.gifPath}`;
    pathLine.title = result.gifPath;
  }

  if (result && !encoding && result.sizeBytes > 5 * MB) {
    // A gentle suggestion, with what Make smaller could reach —
    // not an alarm, and Copy GIF stays right there either way.
    sizeBadge.hidden = false;
    sizeBadge.className = "badge badge-warning";
    // The estimate is only shown while a smaller option exists;
    // once exhausted the warning stands without promising one.
    const estimate = exhausted
      ? null
      : `about ~${formatBytes(smallestEstimate(result))}`;
    sizeBadge.textContent =
      result.sizeBytes > 10 * MB
        ? `This is a very large GIF for sharing — many apps and sites ` +
          `won't accept ${formatBytes(result.sizeBytes)}.` +
          (estimate ? ` Making it smaller could bring it to ${estimate}.` : "")
        : `That's fairly large for sharing.` +
          (estimate
            ? ` If where it's going has a size limit, making it ` +
              `smaller could bring it to ${estimate}.`
            : "");
  } else {
    sizeBadge.hidden = true;
    sizeBadge.textContent = "";
  }

  encodeSection.hidden = !encoding;
  if (encoding) {
    const track = el<HTMLDivElement>("#progress-track");
    const fill = el<HTMLDivElement>("#progress-fill");
    const label = el<HTMLParagraphElement>("#progress-label");
    if (ui.framesTotal > 0) {
      const pct = Math.min(100, Math.round((ui.framesDone / ui.framesTotal) * 100));
      track.classList.remove("indeterminate");
      fill.style.width = `${pct}%`;
      track.setAttribute("aria-valuenow", String(pct));
      label.textContent = `${pct}% done (${ui.framesDone} of ${ui.framesTotal} frames)`;
    } else {
      track.classList.add("indeterminate");
      fill.style.width = "";
      track.removeAttribute("aria-valuenow");
      label.textContent =
        ui.framesDone > 0 ? `Working… ${ui.framesDone} frames so far` : "Working…";
    }
  }
  const cancelButton = el<HTMLButtonElement>("#cancel-encode");
  cancelButton.disabled = cancelBusy;
  cancelButton.textContent = cancelBusy ? "Cancelling…" : "Cancel";

  cancelledSection.hidden = encodeStatus !== "cancelled" || encoding;
  el<HTMLButtonElement>("#retry-encode").disabled = resultBusy || encoding || !ui.canRetry;

  const showError = encodeStatus === "failed" && !!ui.encodeError;
  errorSection.hidden = !showError;
  if (showError) el<HTMLParagraphElement>("#error-message").textContent = ui.encodeError;
  const retryError = el<HTMLButtonElement>("#retry-encode-error");
  retryError.hidden = !ui.canRetry;
  retryError.disabled = resultBusy || encoding;

  const fileActionDisabled = resultBusy || encoding;
  // Sub-sections belong to a settled result; encoding (or losing
  // the take) closes them rather than leaving them stale.
  if (!result || encoding || exhausted) {
    smallerOpen = false;
    if (!result || encoding) deleteConfirmOpen = false;
  }
  const reexport = el<HTMLButtonElement>("#reexport");
  reexport.hidden = !result;
  // Also disabled while a step is in flight but its encoding
  // snapshot has not arrived yet (smallerBaseline), and when no
  // smaller option remains for this GIF.
  reexport.disabled = fileActionDisabled || !!smallerBaseline || exhausted;
  if (exhausted) reexport.title = "No smaller option for this GIF";
  else reexport.removeAttribute("title");
  reexport.setAttribute("aria-expanded", String(smallerOpen));
  el<HTMLElement>("#smaller-section").hidden = !smallerOpen || !result || encoding;
  renderSmallerChoices(result, fileActionDisabled || !!smallerBaseline);
  for (const id of ["#copy-file", "#open-folder"]) {
    const btn = el<HTMLButtonElement>(id);
    btn.hidden = !result;
    btn.disabled = fileActionDisabled;
  }
  el<HTMLButtonElement>("#copy-file").title =
    "Copy the GIF so you can paste it where you want to share it";
  const recordAgain = el<HTMLButtonElement>("#record-again");
  recordAgain.hidden = !hasTake;
  recordAgain.disabled = resultBusy || encoding;
  const done = el<HTMLButtonElement>("#close-result");
  done.hidden = !hasTake;
  done.disabled = resultBusy || encoding;
  const deleteButton = el<HTMLButtonElement>("#delete-take");
  deleteButton.hidden = !hasTake || deleteConfirmOpen;
  deleteButton.disabled = fileActionDisabled;
  // With no GIF written yet this is discarding the kept recording.
  deleteButton.textContent = result ? "Delete" : "Discard";
  const deleteConfirm = el<HTMLElement>("#delete-confirm");
  deleteConfirm.hidden = !deleteConfirmOpen || !hasTake || encoding;
  if (deleteConfirmOpen) {
    el<HTMLParagraphElement>("#delete-confirm-title").textContent = result
      ? "Delete this GIF?"
      : "Discard this recording?";
    el<HTMLParagraphElement>("#delete-confirm-text").textContent = result
      ? "This permanently deletes the GIF file and its temporary " +
        "recording. It can't be undone."
      : "This permanently deletes the kept recording. It can't be undone.";
    el<HTMLButtonElement>("#delete-confirm-btn").textContent = result
      ? "Yes, delete"
      : "Yes, discard";
    el<HTMLButtonElement>("#delete-confirm-btn").disabled = fileActionDisabled;
    el<HTMLButtonElement>("#delete-keep").disabled = fileActionDisabled;
  }
  el<HTMLParagraphElement>("#result-hint").hidden = !result || encoding;
}

/** Elapsed clock in the recording notice; interpolates while
 * recording between backend updates, frozen when paused. */
function renderClock(): void {
  const elapsed =
    clockPhase === "recording"
      ? clockBaseMs + Math.max(0, performance.now() - clockBaseAt)
      : clockBaseMs;
  const text = formatClock(elapsed);
  const node = el<HTMLSpanElement>("#elapsed");
  if (node.textContent !== text) {
    node.textContent = text;
    const totalSeconds = Math.floor(elapsed / 1000);
    node.setAttribute(
      "aria-label",
      `Elapsed recording time ${Math.floor(totalSeconds / 60)} minutes ` +
        `${totalSeconds % 60} seconds`,
    );
  }
}

function renderSettingsFromState(): void {
  if (!ui) return;
  const settings = acknowledgedSettings ?? ui.settings;
  const busy = sessionBusy();
  el<HTMLElement>("#settings-lock-note").hidden = !busy;
  for (const id of [
    "#save-dir",
    "#ask-first",
    "#click-highlights",
    "#pause-hotkey",
    "#stop-hotkey",
  ]) {
    el<HTMLInputElement>(id).disabled = busy;
  }
  el<HTMLButtonElement>("#save-settings").disabled = busy || settingsSaving;

  // Reflect acknowledged saving options without clobbering folder
  // text being typed; never clobber unsaved hotkey edits.
  if (gearSaveCount === 0) {
    el<HTMLInputElement>("#ask-first").checked = settings.askFirst;
    el<HTMLInputElement>("#click-highlights").checked = settings.clickHighlights;
  }
  const folder = el<HTMLInputElement>("#save-dir");
  if (!folderDirty && document.activeElement !== folder) {
    folder.value = settings.saveDir ?? "";
  }
  if (settingsAppliedOnce && settingsDirty) return;
  el<HTMLInputElement>("#pause-hotkey").value = settings.pauseHotkey;
  el<HTMLInputElement>("#stop-hotkey").value = settings.stopHotkey;
  settingsAppliedOnce = true;
}

/** Repaint one recovery item's buttons from the armed/busy sets,
 * without rebuilding the list. */
function paintRecoveryItem(spoolPath: string): void {
  const list = el<HTMLUListElement>("#recovery-list");
  list
    .querySelectorAll<HTMLButtonElement>("button[data-spool-path]")
    .forEach((btn) => {
      if (btn.dataset.spoolPath !== spoolPath) return;
      btn.disabled = recoveryBusy.has(spoolPath) || sessionBusy();
      if (btn.dataset.action === "discard") {
        const armed = recoveryArmed.has(spoolPath);
        btn.textContent = armed ? "Confirm discard" : "Discard";
        btn.classList.toggle("btn-danger-armed", armed);
      }
    });
}

function disarmRecoveryDiscard(spoolPath: string): void {
  window.clearTimeout(recoveryArmTimers.get(spoolPath));
  recoveryArmTimers.delete(spoolPath);
  recoveryArmed.delete(spoolPath);
}

function renderRecovery(): void {
  if (!ui) return;
  // State refreshes arrive constantly (elapsed clock, encode
  // progress, …); rebuilding the buttons for each one would cancel
  // an armed discard and drop keyboard focus. Rebuild only when
  // the recovery data itself changes.
  const signature = JSON.stringify(ui.recovery);
  if (signature === recoverySignature) return;
  recoverySignature = signature;

  const list = el<HTMLUListElement>("#recovery-list");
  el<HTMLDivElement>("#recovery-empty").hidden = ui.recovery.length !== 0;

  // Forget armed/busy state for spools that are no longer offered.
  const present = new Set(ui.recovery.map((r) => r.spoolPath));
  for (const spoolPath of [...recoveryArmed]) {
    if (!present.has(spoolPath)) disarmRecoveryDiscard(spoolPath);
  }
  for (const spoolPath of [...recoveryBusy]) {
    if (!present.has(spoolPath)) recoveryBusy.delete(spoolPath);
  }

  // Remember focus inside the list so a rebuild can restore it to
  // the equivalent button (or the heading if that item is gone).
  const active = document.activeElement as HTMLElement | null;
  const focusSpool =
    active && list.contains(active) ? active.dataset.spoolPath : undefined;
  const focusAction =
    active && list.contains(active) ? active.dataset.action : undefined;

  list.replaceChildren();
  for (const recovery of ui.recovery) {
    const item = document.createElement("li");
    item.className = "recovery-item";
    const details = document.createElement("div");
    details.className = "recovery-details";
    const title = document.createElement("p");
    title.className = "recovery-title";
    title.textContent =
      `${recovery.width}×${recovery.height} · ${formatDuration(recovery.durationMs)} · ` +
      `${recovery.frames} frames · ${formatBytes(recovery.sizeBytes)}`;
    details.append(title);
    const notes: string[] = [];
    if (recovery.truncated) notes.push("Truncated — the end of this recording may be missing.");
    if (!recovery.cleanEnd) notes.push("This recording did not finish cleanly.");
    if (notes.length > 0) {
      const note = document.createElement("p");
      note.className = "recovery-note";
      note.textContent = notes.join(" ");
      details.append(note);
    }
    const actions = document.createElement("div");
    actions.className = "recovery-actions";
    const recoverButton = document.createElement("button");
    recoverButton.type = "button";
    recoverButton.className = "btn btn-primary";
    recoverButton.textContent = "Recover";
    recoverButton.dataset.action = "recover";
    recoverButton.dataset.spoolPath = recovery.spoolPath;
    const discardButton = document.createElement("button");
    discardButton.type = "button";
    discardButton.className = "btn btn-danger-outline";
    discardButton.dataset.action = "discard";
    discardButton.dataset.spoolPath = recovery.spoolPath;
    actions.append(recoverButton, discardButton);

    recoverButton.addEventListener("click", () => {
      if (recoveryBusy.has(recovery.spoolPath) || sessionBusy()) return;
      disarmRecoveryDiscard(recovery.spoolPath);
      recoveryBusy.add(recovery.spoolPath);
      paintRecoveryItem(recovery.spoolPath);
      setRecoveryStatus("Recovering recording…", "info", true);
      // The command resolves only with the actual outcome
      // (encode started), and rejects when recovery does not
      // start — e.g. the ask-before-saving dialogue was
      // cancelled and the offer kept — so busy state is
      // released then, not on mere dispatch.
      void invoke("recover_take", { spoolPath: recovery.spoolPath })
        .then(() => {
          recoveryBusy.delete(recovery.spoolPath);
        })
        .catch((err) => {
          recoveryBusy.delete(recovery.spoolPath);
          paintRecoveryItem(recovery.spoolPath);
          setRecoveryStatus(`Could not recover: ${errorText(err)}`, "error", true);
        });
      // Success also arrives as ui-state-changed switching to
      // the result view, which prunes the offer from the list.
    });
    discardButton.addEventListener("click", () => {
      if (recoveryBusy.has(recovery.spoolPath) || sessionBusy()) return;
      if (!recoveryArmed.has(recovery.spoolPath)) {
        recoveryArmed.add(recovery.spoolPath);
        paintRecoveryItem(recovery.spoolPath);
        recoveryArmTimers.set(
          recovery.spoolPath,
          window.setTimeout(() => {
            disarmRecoveryDiscard(recovery.spoolPath);
            paintRecoveryItem(recovery.spoolPath);
          }, 4_000),
        );
        return;
      }
      disarmRecoveryDiscard(recovery.spoolPath);
      recoveryBusy.add(recovery.spoolPath);
      paintRecoveryItem(recovery.spoolPath);
      void invoke("discard_recovery", { spoolPath: recovery.spoolPath })
        .then(() => setRecoveryStatus("Recording discarded.", "success"))
        .catch((err) => {
          recoveryBusy.delete(recovery.spoolPath);
          paintRecoveryItem(recovery.spoolPath);
          setRecoveryStatus(`Could not discard: ${errorText(err)}`, "error", true);
        });
      // The item leaves the list via ui-state-changed; busy state
      // is pruned then, so the buttons stay disabled until it does.
    });
    item.append(details, actions);
    list.append(item);
    paintRecoveryItem(recovery.spoolPath);
  }

  if (focusSpool && focusAction) {
    const target = Array.from(
      list.querySelectorAll<HTMLButtonElement>("button[data-spool-path]"),
    ).find(
      (btn) => btn.dataset.spoolPath === focusSpool && btn.dataset.action === focusAction,
    );
    if (target && !target.disabled) target.focus({ preventScroll: true });
    else el<HTMLElement>("#view-recovery h2").focus({ preventScroll: true });
  }
}

function renderRecentErrors(): void {
  if (!ui) return;
  const list = el<HTMLUListElement>("#recent-errors");
  el<HTMLParagraphElement>("#recent-errors-empty").hidden = ui.recentErrors.length !== 0;
  list.replaceChildren();
  for (const error of ui.recentErrors) {
    const item = document.createElement("li");
    item.textContent = error;
    list.append(item);
  }
  if (ui.hotkeyError) {
    const item = document.createElement("li");
    item.textContent = `Hotkey problem: ${ui.hotkeyError}`;
    list.append(item);
    el<HTMLParagraphElement>("#recent-errors-empty").hidden = true;
  }
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

/**
 * Queue a settings save. Each route (hotkey form, saving
 * options) submits only the fields it owns as a patch, and the
 * backend merges the patch into the controller's current
 * settings — serialising frontend saves alone could not protect
 * against the native toolbar writer, whose newer fps/quality/
 * cursor choices a whole-record save from this window's stale
 * base would revert. Patches still run one at a time here so
 * overlapping gear-sheet saves settle in order. A failed save
 * leaves the acknowledged settings untouched, so a queued patch
 * behind it still applies cleanly, and they only advance on the
 * definitive outcome of save_settings.
 */
function queueSettingsSave(patch: SettingsPatch): Promise<void> {
  const run = async (): Promise<void> => {
    if (!acknowledgedSettings) throw new Error("Settings have not loaded yet.");
    await invoke("save_settings", { patch });
    // Advance only the patched fields; toolbar fields and
    // onboardingSeen merged from snapshots while this save was
    // in flight are kept.
    acknowledgedSettings = { ...acknowledgedSettings, ...patch };
  };
  const result = settingsSaveQueue.then(run, run);
  // Keep the queue alive after a failure; the caller still sees it
  // through the returned promise.
  settingsSaveQueue = result.catch(() => undefined);
  return result;
}

async function runResultAction(command: string, successMessage: string): Promise<void> {
  if (resultBusy) return;
  deleteConfirmOpen = false;
  smallerOpen = false;
  // Any other card action abandons a chained Make smaller.
  abandonSmallerChain();
  resultBusy = true;
  renderResult();
  try {
    await invoke(command);
    if (successMessage) setResultStatus(successMessage, "success");
  } catch (err) {
    setResultStatus(errorText(err), "error", true);
  } finally {
    resultBusy = false;
    renderResult();
  }
}

async function refreshState(): Promise<void> {
  if (!runningUnderTauri()) return;
  try {
    applyState(await invokeWithTimeout<UiState>("get_ui_state"));
  } catch (err) {
    setGlobalStatus(`Could not refresh: ${errorText(err)}`, "error", true);
  }
}

async function loadDiagnostics(manual: boolean): Promise<void> {
  const text = el<HTMLPreElement>("#diagnostics-text");
  try {
    text.textContent = await invokeWithTimeout<string>("get_diagnostics");
    text.hidden = false;
    diagnosticsLoaded = true;
    if (manual) setDiagnosticsStatus("Diagnostics refreshed.", "success");
  } catch (err) {
    text.hidden = true;
    setDiagnosticsStatus(
      runningUnderTauri()
        ? `Could not get diagnostics: ${errorText(err)} Use Refresh to try again.`
        : "Diagnostics are unavailable outside the app.",
      "error",
      true,
    );
  }
}

function wireEvents(): void {
  document.querySelectorAll<HTMLButtonElement>(".nav-btn").forEach((btn) => {
    btn.addEventListener("click", () => {
      const view = btn.dataset.view as View | undefined;
      if (!view) return;
      if (SHEET_VIEWS.includes(view)) {
        showView(view);
      } else if (view === "result" && !btn.disabled) {
        // "Last recording": reopen the retained take. The button
        // is disabled when no take exists (renderResult), so this
        // can never strand the user on an empty card from here.
        showView("result");
      }
    });
  });
  el<HTMLButtonElement>("#close-window").addEventListener("click", () => {
    void closeSurface();
  });

  // Welcome (minimal prompt)
  const dontShow = el<HTMLInputElement>("#welcome-dont-show");
  dontShow.addEventListener("change", () => {
    void invoke("set_onboarding_seen", { seen: dontShow.checked }).catch((err) => {
      setWelcomeStatus(`Could not remember this: ${errorText(err)}`, "error", true);
    });
  });
  el<HTMLButtonElement>("#welcome-start").addEventListener("click", () => {
    // Browser preview has no backend to invoke; go straight to
    // settings instead of trapping the user on the welcome prompt.
    if (!runningUnderTauri()) {
      showView("settings");
      return;
    }
    void (async () => {
      try {
        await invoke("set_onboarding_seen", { seen: dontShow.checked });
        // Close back to the rectangle + toolbar; if there is no
        // frame the backend keeps us in settings.
        await invoke("dismiss_welcome");
      } catch (err) {
        setWelcomeStatus(errorText(err), "error", true);
      }
    })();
  });

  // Result card
  const preview = el<HTMLImageElement>("#preview");
  preview.addEventListener("load", () => {
    preview.hidden = false;
    el<HTMLParagraphElement>("#preview-error").hidden = true;
  });
  preview.addEventListener("error", () => {
    preview.hidden = true;
    el<HTMLParagraphElement>("#preview-error").hidden = false;
  });
  el<HTMLButtonElement>("#empty-help").addEventListener("click", () => showView("help", true));
  el<HTMLButtonElement>("#empty-settings").addEventListener("click", () =>
    showView("settings", true),
  );
  el<HTMLButtonElement>("#cancel-encode").addEventListener("click", () => {
    if (cancelBusy) return;
    // Cancelling drops any chained Make smaller step, but keeps
    // the baseline so the cancelled settle clears the status.
    pendingSmallerSteps = 0;
    cancelBusy = true;
    renderResult();
    void invoke("cancel_encode")
      .then(() => setResultStatus("Cancelling…"))
      .catch((err) => setResultStatus(errorText(err), "error", true))
      .finally(() => {
        cancelBusy = false;
        renderResult();
        // Terminal state arrives via ui-state-changed; refresh as a
        // belt-and-braces reconcile in case it already fired.
        void refreshState();
      });
  });
  const retry = (): void => {
    void runResultAction("retry_encode", "Making your GIF…");
  };
  el<HTMLButtonElement>("#retry-encode").addEventListener("click", retry);
  el<HTMLButtonElement>("#retry-encode-error").addEventListener("click", retry);
  el<HTMLButtonElement>("#reexport").addEventListener("click", () => {
    if (resultBusy || ui?.encoding || !ui?.result) return;
    smallerOpen = !smallerOpen;
    if (smallerOpen) deleteConfirmOpen = false;
    renderResult();
    if (smallerOpen) {
      el<HTMLDivElement>("#smaller-choices")
        .querySelector<HTMLButtonElement>("button")
        ?.focus({ preventScroll: true });
    }
  });
  el<HTMLButtonElement>("#copy-file").addEventListener("click", () =>
    void runResultAction("copy_file", "GIF copied — paste it where you want to share it."),
  );
  el<HTMLButtonElement>("#open-folder").addEventListener("click", () =>
    void runResultAction("open_folder", "Opened the folder containing the GIF."),
  );
  el<HTMLButtonElement>("#record-again").addEventListener("click", () =>
    void runResultAction("record_again", "Ready — press Record on the toolbar."),
  );
  el<HTMLButtonElement>("#close-result").addEventListener("click", () =>
    void runResultAction("close_result", ""),
  );
  el<HTMLButtonElement>("#delete-take").addEventListener("click", () => {
    if (resultBusy || ui?.encoding) return;
    deleteConfirmOpen = true;
    smallerOpen = false;
    renderResult();
    // Focus the safe choice; deleting takes a deliberate move.
    el<HTMLButtonElement>("#delete-keep").focus({ preventScroll: true });
  });
  el<HTMLButtonElement>("#delete-keep").addEventListener("click", () => {
    deleteConfirmOpen = false;
    renderResult();
    el<HTMLButtonElement>("#delete-take").focus({ preventScroll: true });
  });
  el<HTMLButtonElement>("#delete-confirm-btn").addEventListener("click", () => {
    if (resultBusy || ui?.encoding) return;
    deleteConfirmOpen = false;
    void runResultAction(
      "delete_take",
      ui?.result ? "GIF deleted." : "Recording discarded.",
    );
  });

  // Gear sheet: saving options save immediately, one field per
  // patch so typing a folder cannot be saved by toggling the
  // checkbox, or vice versa.
  const folderInput = el<HTMLInputElement>("#save-dir");
  folderInput.addEventListener("input", () => {
    folderDirty = true;
  });
  folderInput.addEventListener("change", () => {
    if (!ui || sessionBusy()) return;
    if (!runningUnderTauri()) {
      setSettingsStatus("Browser preview — settings are not saved.", "info", true);
      return;
    }
    const saveDir = folderInput.value.trim();
    setSettingsStatus("Saving…", "info", true);
    gearSaveCount += 1;
    void queueSettingsSave({ saveDir: saveDir === "" ? null : saveDir })
      .then(() => {
        // Text typed while this save was queued/in flight is not
        // saved yet; keep it dirty.
        if (folderInput.value.trim() === saveDir) folderDirty = false;
        setSettingsStatus("Saved — applies to the next recording.", "success");
      })
      .catch((err) => {
        setSettingsStatus(`Could not save: ${errorText(err)}`, "error", true);
        void refreshState();
      })
      .finally(() => {
        gearSaveCount -= 1;
        renderSettingsFromState();
      });
  });
  folderInput.addEventListener("keydown", (event) => {
    if (event.key === "Enter") {
      event.preventDefault();
      folderInput.blur(); // change event saves
    }
  });
  el<HTMLInputElement>("#ask-first").addEventListener("change", (event) => {
    const askFirst = (event.target as HTMLInputElement).checked;
    if (!ui || sessionBusy()) return;
    if (!runningUnderTauri()) {
      setSettingsStatus("Browser preview — settings are not saved.", "info", true);
      return;
    }
    setSettingsStatus("Saving…", "info", true);
    gearSaveCount += 1;
    void queueSettingsSave({ askFirst })
      .then(() => setSettingsStatus("Saved — applies to the next recording.", "success"))
      .catch((err) => {
        setSettingsStatus(`Could not save: ${errorText(err)}`, "error", true);
        void refreshState();
      })
      .finally(() => {
        gearSaveCount -= 1;
        renderSettingsFromState();
      });
  });

  el<HTMLInputElement>("#click-highlights").addEventListener("change", (event) => {
    const clickHighlights = (event.target as HTMLInputElement).checked;
    if (!ui || sessionBusy()) return;
    if (!runningUnderTauri()) {
      setSettingsStatus("Browser preview — settings are not saved.", "info", true);
      return;
    }
    setSettingsStatus("Saving…", "info", true);
    gearSaveCount += 1;
    void queueSettingsSave({ clickHighlights })
      .then(() => setSettingsStatus("Saved — applies to the next recording.", "success"))
      .catch((err) => {
        setSettingsStatus(`Could not save: ${errorText(err)}`, "error", true);
        void refreshState();
      })
      .finally(() => {
        gearSaveCount -= 1;
        renderSettingsFromState();
      });
  });

  // Gear sheet: hotkeys form
  const form = el<HTMLFormElement>("#settings-form");
  form.addEventListener("input", () => {
    settingsDirty = true;
    if (!settingsSaving) setSettingsStatus("Unsaved changes.", "info", true);
  });
  form.addEventListener("submit", (event) => {
    event.preventDefault();
    if (settingsSaving || !ui || sessionBusy()) return;
    settingsSaving = true;
    el<HTMLButtonElement>("#save-settings").disabled = true;
    setSettingsStatus("Saving…", "info", true);
    // Hotkeys only, as a patch on the acknowledged settings.
    const pauseHotkey = el<HTMLInputElement>("#pause-hotkey").value.trim();
    const stopHotkey = el<HTMLInputElement>("#stop-hotkey").value.trim();
    void queueSettingsSave({ pauseHotkey, stopHotkey })
      .then(() => {
        // Edits made while this save was queued/in flight are not
        // saved yet; keep them dirty so a state refresh cannot
        // clobber them.
        const stillCurrent =
          el<HTMLInputElement>("#pause-hotkey").value.trim() === pauseHotkey &&
          el<HTMLInputElement>("#stop-hotkey").value.trim() === stopHotkey;
        if (stillCurrent) {
          settingsDirty = false;
          setSettingsStatus("Saved. Applies from the next recording.", "success");
        } else {
          setSettingsStatus("Unsaved changes.", "info", true);
        }
      })
      .catch((err) => setSettingsStatus(`Could not save: ${errorText(err)}`, "error", true))
      .finally(() => {
        settingsSaving = false;
        renderSettingsFromState();
      });
  });
  el<HTMLInputElement>("#show-welcome").addEventListener("change", (event) => {
    const show = (event.target as HTMLInputElement).checked;
    void invoke("set_onboarding_seen", { seen: !show })
      .then(() =>
        setSettingsStatus(
          show ? "Welcome will show on next start." : "Welcome will not show on start.",
          "success",
        ),
      )
      .catch((err) => setSettingsStatus(`Could not save: ${errorText(err)}`, "error", true));
  });

  // Keyboard: Esc collapses the panel; R/P/S where relevant.
  // Held keys auto-repeat; transport actions fire once per press.
  const transport = (command: string): void => {
    if (!runningUnderTauri()) {
      setGlobalStatus("Browser preview — transport needs the app.", "info", true);
      return;
    }
    void invoke(command).catch((err) => setGlobalStatus(errorText(err), "error", true));
  };
  document.addEventListener("keydown", (event) => {
    if (event.repeat) return;
    if (event.metaKey || event.ctrlKey || event.altKey) return;
    const target = event.target as HTMLElement | null;
    const typing =
      !!target &&
      (target.tagName === "INPUT" ||
        target.tagName === "SELECT" ||
        target.tagName === "TEXTAREA" ||
        target.isContentEditable);
    if (event.key === "Escape") {
      // First Esc leaves the field (saving the folder, if edited);
      // a second Esc collapses the panel.
      if (typing) {
        target?.blur();
        return;
      }
      event.preventDefault();
      if (deleteConfirmOpen) {
        // Esc backs out of the inline delete confirm first;
        // a second Esc collapses the panel.
        deleteConfirmOpen = false;
        renderResult();
        el<HTMLButtonElement>("#delete-take").focus({ preventScroll: true });
        return;
      }
      if (recoveryArmed.size > 0) {
        for (const spoolPath of [...recoveryArmed]) {
          disarmRecoveryDiscard(spoolPath);
          paintRecoveryItem(spoolPath);
        }
        return;
      }
      if (currentView === "welcome") {
        el<HTMLButtonElement>("#welcome-start").click();
      } else {
        // Esc collapses this panel only — never cancels. The gear
        // panel can be open while a recording runs (started from
        // the toolbar), and collapsing it must preserve the take,
        // exactly as the collapse button does; discarding a recording
        // is Stop, then Delete/Discard in the result panel — not
        // a side effect of dismissing a sheet. closeSurface also
        // routes to the result panel instead while encoding.
        void closeSurface();
      }
      return;
    }
    if (typing) return;
    if (currentView === "welcome") {
      if (event.key === "Enter") {
        event.preventDefault();
        el<HTMLButtonElement>("#welcome-start").click();
      }
      return;
    }
    const phase = ui?.phase;
    switch (event.key.toLowerCase()) {
      case "r":
        // In the result panel R is Record again only when a
        // finished GIF exists. A cancelled/failed encode's take
        // exists only as a spool — its sole copy — so R must not
        // invoke record_again there (which discards it without
        // the Discard confirmation); it sends record_start
        // instead, and the backend guard rejects it, keeping the
        // unsaved take and reopening this card.
        if (currentView === "result" && !resultBusy && !ui?.encoding) {
          if (ui?.result) {
            event.preventDefault();
            void runResultAction("record_again", "Ready — press Record on the toolbar.");
          } else if (phase === "idle") {
            event.preventDefault();
            transport("record_start");
          }
        }
        break;
      case "p":
        if (phase === "recording") transport("record_pause");
        else if (phase === "paused") transport("record_resume");
        break;
      case "s":
        if (phase === "recording" || phase === "paused") transport("record_stop");
        break;
    }
  });

  // Diagnostics
  el<HTMLButtonElement>("#refresh-diagnostics").addEventListener("click", () =>
    void loadDiagnostics(true),
  );
  el<HTMLButtonElement>("#copy-diagnostics").addEventListener("click", () => {
    const btn = el<HTMLButtonElement>("#copy-diagnostics");
    btn.disabled = true;
    void (async () => {
      try {
        await loadDiagnostics(false);
        await invoke("copy_diagnostics");
        setDiagnosticsStatus(
          "Diagnostics copied. Review before pasting into a bug report.",
          "success",
        );
      } catch {
        setDiagnosticsStatus(
          "Diagnostics shown below — select and copy manually.",
          "info",
          true,
        );
      } finally {
        btn.disabled = false;
      }
    })();
  });

  el<HTMLButtonElement>("#loading-retry").addEventListener("click", () => void init());
}

// ---------------------------------------------------------------------------
// Init: listeners first, then the authoritative state fetch.
// ---------------------------------------------------------------------------

async function init(): Promise<void> {
  const loadingText = el<HTMLParagraphElement>("#loading-text");
  const loadingRetry = el<HTMLButtonElement>("#loading-retry");
  loadingRetry.hidden = true;
  loadingText.textContent = "Reading the current recording and settings.";

  if (!runningUnderTauri()) {
    const override = new URLSearchParams(window.location.search).get("view");
    const view = VIEWS.includes(override as View) ? (override as View) : "result";
    applyState(demoState(view));
    setGlobalStatus("Browser preview — not running under Tauri.", "info", true);
    return;
  }

  try {
    await Promise.all([
      listen<UiState>("ui-state-changed", (event) => applyState(event.payload)),
      listen<EncodeProgress>("encode-progress", (event) => {
        if (!ui) return;
        // Progress is evidence a Make smaller step really ran,
        // even if no full encoding snapshot was seen.
        if (smallerBaseline) smallerSawEncoding = true;
        ui = {
          ...ui,
          encoding: true,
          encodeStatus: "encoding",
          framesDone: event.payload.framesDone,
          framesTotal: event.payload.framesTotal,
        };
        renderResult();
      }),
      listen<string>("session-error", (event) => {
        if (event.payload) setGlobalStatus(event.payload, "error", true);
      }),
    ]);
  } catch {
    // Listener registration failing must not block the state fetch;
    // the fetch below is authoritative on its own.
  }

  try {
    applyState(await invokeWithTimeout<UiState>("get_ui_state"));
  } catch (err) {
    if (!loaded) {
      // Error with a retry, in place of the loading panel — never a
      // bare loading dead-end.
      el<HTMLElement>("#loading-panel").hidden = false;
      loadingText.textContent = `Could not load CropLoop state: ${errorText(err)}`;
      loadingRetry.hidden = false;
      loadingRetry.focus();
    } else {
      setGlobalStatus(`Could not refresh: ${errorText(err)}`, "error", true);
    }
  }
}

wireEvents();
// Smooth mm:ss between backend elapsed updates; cheap text update.
window.setInterval(renderClock, 250);
void init().catch((err: unknown) => {
  console.error("CropLoop UI failed to initialise", err);
  const loadingText = el<HTMLParagraphElement>("#loading-text");
  loadingText.textContent = `CropLoop UI failed to start: ${errorText(err)}`;
  el<HTMLButtonElement>("#loading-retry").hidden = false;
});
