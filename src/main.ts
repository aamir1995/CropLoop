// CropLoop frontend: expanded result / gear panel only (beta.6).
//
// Capture is native — the selection rectangle and floating toolbar
// are never a webview — so this code runs only in the single lazy
// borderless panel (label "main") expanded from the toolbar: the
// compact result card once a GIF is ready (preview, size first,
// saved location, Copy GIF, Open folder, Make smaller as a single
// honest choice that makes a copy and always keeps the original,
// Record again, Delete with an inline confirm, Done) or the gear
// sections (settings / help / diagnostics / recovery). Encoding
// progress lives on the toolbar only while a live toolbar
// exists (`toolbarAvailable` in the backend state): nothing
// opens for it, and if an encoding state reaches this panel
// anyway it renders one minimal line, never a progress
// section. Only with no live toolbar — the result card left
// open after the shell closed, or a `--settings` recovery
// encode — does this panel show progress and Cancel itself,
// above whichever section is open, because it is the only
// surface left. Esc collapses the
// panel back to the compact toolbar; the backend decides what a
// collapse means and never discards a take for it. There is no
// main-window capture view and no bottom control bar; quick
// settings (preset, frame rate, quality, cursor, mode, delay)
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
  // Dimensions of the original recording this GIF came from, when
  // the backend provides them. A smaller copy keeps the same
  // source dimensions, which is how the card knows the picture is
  // already at half size and must not offer to halve it again.
  // Optional so an older backend snapshot still renders.
  sourceWidth?: number;
  sourceHeight?: number;
  // Make-smaller mode that produced this exact GIF, recorded
  // by the backend: "gentle" copies must not be offered the
  // gentle choice again (same dimensions, fixed settings —
  // it cannot shrink further), while half may still apply.
  // Null/absent for an original encode.
  smallerMode?: SmallerMode | null;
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

interface SettingsDraft {
  pauseHotkey: string;
  stopHotkey: string;
}

/** Pending / settled make-smaller copy, held by the backend
 * outside this webview so its outcome survives the panel
 * being destroyed for the encode and is restored into the
 * recreated result card. */
interface SmallerCopyState {
  seq: number;
  mode: SmallerMode;
  status: "pending" | "smaller" | "notSmaller" | "larger";
  baseline: {
    gifPath: string;
    spoolPath: string;
    quality: Quality;
    sizeBytes: number;
    frames: number;
    width: number;
    height: number;
  };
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
  // Whether a live toolbar exists to carry encoding progress
  // and Cancel. False: this panel shows them itself.
  toolbarAvailable: boolean;
  smallerCopy: SmallerCopyState | null;
  // Unsaved hotkey edits held by the backend for restore
  // after panel destruction; never applied implicitly.
  settingsDraft: SettingsDraft | null;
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
            sourceWidth: 1280,
            sourceHeight: 720,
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
    toolbarAvailable: true,
    smallerCopy: null,
    settingsDraft: null,
  };
}

let ui: UiState | null = null;
let currentView: View = "settings";
let appliedViewSeq = 0;
let appliedStateSeq = 0;
let loaded = false;

// Result-card local state (not backend truth).
let resultBusy = false;
// Delete asks inline in the card; this is only whether that
// confirm is showing, never a step towards deleting by itself.
let deleteConfirmOpen = false;
// Make-smaller choice expanded in the card. One choice, one
// backend re-export, one new copy — never a chain of steps, and
// the original file is always kept. The baseline is the result
// the in-flight copy started from: it only counts as progress
// if the copy that comes back is actually smaller (see
// handleSmallerTransition), because the backend keeps the
// current GIF unchanged when a copy would not shrink it.
type SmallerMode = "gentle" | "half";
interface SmallerBaseline {
  mode: SmallerMode;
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
let selectedSmallerMode: SmallerMode | null = null;
let smallerBaseline: SmallerBaseline | null = null;
let smallerSawEncoding = false;
// Modes proven not to shrink one exact result (a copy came back
// unchanged or larger): that mode's estimate comes off the card
// for that result instead of promising a shrink that cannot
// happen. The other mode may still work, so this is per mode,
// keyed by result signature — a new take never inherits it.
const smallerExhaustedModes = new Set<string>();
let smallerSignature: string | null = null;
// Backend smaller-copy record applied in this webview
// instance: each outcome is explained once here, while a
// recreated panel (fresh instance) restores it on load.
let appliedSmallerOutcomeSeq = 0;
let restoredSmallerPendingSeq = 0;
// No-toolbar panel Cancel pressed; reset when encoding ends.
let encodeCancelRequested = false;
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
 * deliberately not Done: the backend decides what it means
 * (destroy the webview with the take retained, or quit when
 * nothing else is alive), so Esc and the collapse button never
 * discard a take. Encoding is no exception while a live
 * toolbar exists — its progress and Cancel live there, so
 * collapsing during an encode just hands the user back to
 * that strip; with no live toolbar the backend keeps this
 * panel as the only progress / Cancel surface instead.
 * Requires the
 * window-close permission in the app capability; if it is missing
 * the user is told to use Esc rather than silently doing nothing.
 */
async function closeSurface(): Promise<void> {
  if (!runningUnderTauri()) {
    setGlobalStatus("Browser preview — there is no panel to collapse.", "info", true);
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
  // Unsaved hotkey draft held by the backend: restore it as
  // unsaved changes in a recreated panel (never saved
  // implicitly). No-op while this panel already has edits.
  restoreSettingsDraft(next);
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
  // Backend smaller-copy record first: a restored outcome
  // (exhausted mode, explanation) must shape the card's
  // first paint, not arrive after it.
  const backendOutcomeApplied = handleBackendSmallerCopy(next);
  renderEncodingFallback();
  renderResult();
  renderSettingsFromState();
  renderRecovery();
  // Busy lock can change without the recovery data changing.
  for (const recovery of next.recovery) paintRecoveryItem(recovery.spoolPath);
  renderRecentErrors();
  el<HTMLInputElement>("#show-welcome").checked = !next.settings.onboardingSeen;
  // Make-smaller copy + result status follow state transitions,
  // not just clicks: the persistent "Making a smaller copy…"
  // status must not outlive the encode it describes, and a
  // status about a previous take must not greet the next one.
  if (backendOutcomeApplied) {
    // The backend outcome already explained this settle;
    // the local baseline (panel kept open, no toolbar) must
    // not explain it a second time.
    abandonSmallerCopy();
  } else if (!handleSmallerTransition(next)) {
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
 * sizes. There are only ever two, and each is a single backend
 * re-export that writes a new copy and keeps the original:
 *
 * - "gentle": same dimensions, same quality look, motion a
 *   little less smooth — roughly 0.7x the current file, or
 *   roughly 0.87x from a Small original, which is already
 *   gently compressed (measured 0.85–0.91x, docs/ENCODER.md).
 * - "half": half the width and height — roughly 0.35x, or
 *   roughly 0.5x from a Small original (measured 0.39–0.71x;
 *   roughly 0.58x, measured 0.46–0.80x, from a gentle copy,
 *   which is also labelled Small). Only offered while the
 *   result would stay readable, and never when the picture
 *   is already at half the recorded size, so a GIF is never
 *   halved twice or pushed below readable quality.
 *
 * A GIF that is itself a gentle copy (backend-recorded
 * `smallerMode`) is never offered gentle again: same
 * dimensions and fixed settings cannot shrink it further.
 * Half is still offered from it while readable, since that
 * re-encodes from the spool at half dimensions.
 *
 * The factors are rough proportions of the current file, shown
 * with ~ and a range wherever they appear — the real size
 * depends on the picture. No preset names reach the card.
 */
interface SmallerChoice {
  mode: SmallerMode;
  factor: number;
  range: [number, number];
  title: string;
  description: string;
  width: number;
  height: number;
}

function halfDimension(value: number): number {
  return Math.max(1, Math.round(value / 2));
}

/** Is this GIF already at half the recorded picture size?
 * Source dimensions decide (beta.6 Small is full-size, and
 * smaller copies share its label, so quality says nothing
 * about dimensions). Without source dimensions, assume not. */
function alreadyHalfDimensions(result: ResultInfo): boolean {
  const { sourceWidth, sourceHeight } = result;
  if (
    sourceWidth !== undefined &&
    sourceHeight !== undefined &&
    sourceWidth > 0 &&
    sourceHeight > 0
  ) {
    return (
      result.width * 2 <= sourceWidth + 1 &&
      result.height * 2 <= sourceHeight + 1 &&
      (result.width < sourceWidth || result.height < sourceHeight)
    );
  }
  return false;
}

function smallerChoices(result: ResultInfo): SmallerChoice[] {
  // Already half dimensions: gentle re-encodes from the spool
  // at full size, so it cannot shrink this copy, and halving
  // again would break the readable floor. No choices.
  if (alreadyHalfDimensions(result)) return [];
  const choices: SmallerChoice[] = [];
  // A Small original is already gently compressed, so both
  // copies save proportionally less against it than against
  // Balanced/Sharp; the generic factors would promise sizes
  // the benchmarks do not reach (docs/ENCODER.md).
  const fromSmall = result.quality === "Small";
  if (result.smallerMode !== "gentle") {
    const factor = fromSmall ? 0.87 : 0.7;
    const range: [number, number] = fromSmall ? [0.8, 0.95] : [0.55, 0.85];
    choices.push({
      mode: "gentle",
      factor,
      range,
      title: "A bit smaller, same quality look",
      description:
        `Same size ${result.width}×${result.height}, motion a little less smooth. ` +
        `Roughly ${formatBytes(result.sizeBytes * range[0])}–` +
        `${formatBytes(result.sizeBytes * range[1])}.`,
      width: result.width,
      height: result.height,
    });
  }
  const halfWidth = halfDimension(result.width);
  const halfHeight = halfDimension(result.height);
  // Readable floor for the halved picture: at least a 320×180
  // area with no side under 160px, so portrait regions are not
  // ruled out by a landscape-shaped threshold.
  const halfStaysReadable =
    halfWidth * halfHeight >= 320 * 180 &&
    Math.min(halfWidth, halfHeight) >= 160;
  if (!alreadyHalfDimensions(result) && halfStaysReadable) {
    // A gentle copy is labelled Small too, and halving it
    // saves less again because it is already thinned.
    const factor =
      result.smallerMode === "gentle" ? 0.58 : fromSmall ? 0.5 : 0.35;
    const range: [number, number] =
      result.smallerMode === "gentle"
        ? [0.45, 0.85]
        : fromSmall
          ? [0.35, 0.75]
          : [0.25, 0.5];
    choices.push({
      mode: "half",
      factor,
      range,
      title: "Half the dimensions, much smaller",
      description:
        `${halfWidth}×${halfHeight}. Text will look ` +
        `softer. Roughly ${formatBytes(result.sizeBytes * range[0])}–` +
        `${formatBytes(result.sizeBytes * range[1])}.`,
      width: halfWidth,
      height: halfHeight,
    });
  }
  return choices;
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
    result.sourceWidth ?? null,
    result.sourceHeight ?? null,
    result.smallerMode ?? null,
  ]);
}

function availableSmallerChoices(result: ResultInfo | null): SmallerChoice[] {
  if (!result) return [];
  const signature = resultSignature(result);
  return smallerChoices(result).filter(
    (choice) => !smallerExhaustedModes.has(`${signature}|${choice.mode}`),
  );
}

/** No smaller copy can shrink this exact GIF (every offered
 * mode was tried and came back no smaller). */
function noSmallerChoices(result: ResultInfo | null): boolean {
  return !!result && availableSmallerChoices(result).length === 0;
}

/** Rough size after the strongest available Make smaller
 * choice, for the large-file suggestion; null when no choice
 * remains, so the suggestion never promises one. */
function smallestEstimate(result: ResultInfo): number | null {
  const choices = availableSmallerChoices(result);
  if (choices.length === 0) return null;
  return result.sizeBytes * Math.min(...choices.map((choice) => choice.factor));
}

/**
 * Did a smaller copy actually progress? Progress is a smaller
 * file from the same recording (same spool). The GIF path is
 * expected to change — the copy is a new file and the original
 * is kept — so it is deliberately not required to match. An
 * unchanged result (the backend kept the current GIF because
 * the copy would not shrink it) and a larger file are both no
 * progress.
 */
function smallerCopyProgressed(base: SmallerBaseline, result: ResultInfo): boolean {
  return result.spoolPath === base.spoolPath && result.sizeBytes < base.sizeBytes;
}

/** The copy returned the result it started from, untouched. */
function smallerCopyUnchanged(base: SmallerBaseline, result: ResultInfo): boolean {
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

/** Drop any in-flight Make smaller copy without touching the
 * status line (callers set the message that fits). */
function abandonSmallerCopy(): void {
  smallerBaseline = null;
  smallerSawEncoding = false;
}

/** Paint the selected choice in place, so picking one never
 * rebuilds the buttons and drops keyboard focus. */
function paintSmallerSelection(): void {
  el<HTMLDivElement>("#smaller-choices")
    .querySelectorAll<HTMLButtonElement>(".smaller-choice")
    .forEach((btn) => {
      const selected = btn.dataset.mode === selectedSmallerMode;
      btn.classList.toggle("smaller-choice-selected", selected);
      btn.setAttribute("aria-pressed", String(selected));
    });
}

/** Rebuild the choice buttons only when what they show changes,
 * so state refreshes cannot drop keyboard focus mid-card. The
 * signature covers the whole result and which modes remain
 * available, so estimates are rebuilt — or removed — when
 * either changes. Selection is painted in place, not rebuilt. */
function renderSmallerChoices(result: ResultInfo | null, disabled: boolean): void {
  const choices = availableSmallerChoices(result);
  if (!choices.some((choice) => choice.mode === selectedSmallerMode)) {
    selectedSmallerMode = choices[0]?.mode ?? null;
  }
  const signature = result
    ? `${resultSignature(result)}|${disabled}|${choices.map((c) => c.mode).join(",")}`
    : "none";
  if (signature === smallerSignature) {
    paintSmallerSelection();
    return;
  }
  smallerSignature = signature;
  const wrap = el<HTMLDivElement>("#smaller-choices");
  wrap.replaceChildren();
  // No choices (and no estimates) when none can shrink this GIF.
  for (const choice of choices) {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "smaller-choice";
    btn.dataset.mode = choice.mode;
    btn.disabled = disabled;
    const title = document.createElement("span");
    title.className = "smaller-choice-title";
    title.textContent = choice.title;
    const estimate = document.createElement("span");
    estimate.className = "smaller-choice-estimate";
    estimate.textContent =
      `~${formatBytes(result!.sizeBytes * choice.factor)} · ` +
      `${choice.width}×${choice.height}`;
    const description = document.createElement("span");
    description.className = "smaller-choice-desc";
    description.textContent = choice.description;
    btn.append(title, estimate, description);
    btn.addEventListener("click", () => {
      selectedSmallerMode = choice.mode;
      paintSmallerSelection();
      renderResult();
    });
    wrap.append(btn);
  }
  paintSmallerSelection();
}

/**
 * Make one smaller copy in the chosen mode. Progress shows on
 * the toolbar only while a live toolbar exists; this panel
 * renders a minimal line if it happens to be open, and its
 * own progress + Cancel only when there is no toolbar. The
 * baseline also guards the gap before
 * the encoding snapshot arrives, when `ui.encoding` is still
 * false and a second click could otherwise dispatch a
 * duplicate copy.
 */
function startMakeSmaller(mode: SmallerMode): void {
  if (
    resultBusy ||
    ui?.encoding ||
    !ui?.result ||
    smallerBaseline ||
    ui.smallerCopy?.status === "pending"
  ) {
    return;
  }
  if (!availableSmallerChoices(ui.result).some((choice) => choice.mode === mode)) {
    return;
  }
  const { result } = ui;
  const baseline: SmallerBaseline = {
    mode,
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
  setResultStatus(
    ui.toolbarAvailable
      ? "Making a smaller copy — progress is on the toolbar."
      : "Making a smaller copy…",
    "info",
    true,
  );
  renderResult();
  void invoke("reexport_smaller", { mode }).catch((err) => {
    // Only clear our own copy; a newer one is not ours to drop.
    if (smallerBaseline !== baseline) return;
    abandonSmallerCopy();
    setResultStatus(errorText(err), "error", true);
    renderResult();
  });
}

/**
 * Follow an in-flight smaller copy through backend state
 * transitions. Returns true when it owned the result status
 * (set or cleared it), so applyState's generic clearing stays
 * out of the way.
 *
 * A copy settles on a terminal status with real evidence it
 * ran: encoding was seen, the result progressed past the
 * baseline, the GIF path changed to the copy, or the terminal
 * status differs from the one at dispatch. A ready snapshot
 * with the unchanged result and none of that evidence may
 * predate the dispatch, so it is not mistaken for a
 * no-progress settle. Cancelling or failing simply clears the
 * persistent status — the GIF on disk is unchanged, and the
 * cancelled / error sections say so.
 */
function handleSmallerTransition(next: UiState): boolean {
  const base = smallerBaseline;
  if (!base) return false;
  if (next.encoding) smallerSawEncoding = true;

  // A different take (or a new recording) means this copy is
  // obsolete: never settle it against a GIF it did not start
  // from, and do not leave its status behind for the new take.
  // A changed GIF path alone is not a different take — that is
  // the copy itself, from the same spool.
  const result = next.result;
  if (
    next.phase === "recording" ||
    next.phase === "paused" ||
    (result && result.spoolPath !== base.spoolPath)
  ) {
    abandonSmallerCopy();
    setResultStatus("");
    return true;
  }

  const terminal =
    !next.encoding &&
    (next.encodeStatus === "ready" ||
      next.encodeStatus === "cancelled" ||
      next.encodeStatus === "failed");
  if (!terminal) return false;
  const progressed = !!result && smallerCopyProgressed(base, result);
  const evidence =
    smallerSawEncoding ||
    progressed ||
    next.encodeStatus !== base.encodeStatus ||
    (!!result && result.gifPath !== base.gifPath);
  // Still owned: keep the "Making…" status until the copy's own
  // settle arrives, rather than letting generic clearing take it.
  if (!evidence) return true;

  abandonSmallerCopy();

  if (next.encodeStatus !== "ready" || !result) {
    setResultStatus("");
    renderResult();
    return true;
  }

  if (!progressed) {
    // No smaller copy: that mode's estimate comes off the card
    // for this result instead of promising a shrink that cannot
    // happen. The other mode may still work and stays offered.
    smallerExhaustedModes.add(`${resultSignature(result)}|${base.mode}`);
    setResultStatus(
      smallerCopyUnchanged(base, result)
        ? `That copy wouldn't be smaller, so none was made. ` +
          `Your GIF is unchanged (${formatBytes(result.sizeBytes)}).`
        : `That copy came out larger (${formatBytes(result.sizeBytes)}), ` +
          `so it was not kept as the smaller option. Your original is kept.`,
      "info",
      true,
    );
    renderResult();
    return true;
  }

  setResultStatus(
    `Smaller copy ready — now ${formatBytes(result.sizeBytes)}. ` +
      `Your original is kept.`,
    "success",
  );
  renderResult();
  return true;
}

/**
 * Restore the backend-held smaller-copy record into this
 * webview. The panel is normally destroyed for the encode,
 * so the local baseline / exhausted set / status that
 * dispatched the copy are gone when the result card is
 * recreated; the backend record (pending mode + baseline,
 * then the settled outcome) is what survives. Returns true
 * when a settled outcome was applied here, so the local
 * transition logic does not explain the same settle twice.
 * Each outcome is applied once per webview instance (seq);
 * a recreated panel applies it again on load, which is how
 * the explanation and the exhausted mode come back with it.
 * With a live toolbar this changes nothing visible during
 * the encode — progress and Cancel stay toolbar-only; only
 * the settled card carries the outcome.
 */
function handleBackendSmallerCopy(next: UiState): boolean {
  const copy = next.smallerCopy;
  if (!copy) return false;
  const { baseline } = copy;
  if (copy.status === "pending") {
    if (copy.seq === restoredSmallerPendingSeq) return false;
    // Only a running encode has a pending copy to restore;
    // a stale pending record must not strand the card.
    if (!next.encoding && next.phase !== "encoding") return false;
    restoredSmallerPendingSeq = copy.seq;
    const localMatches =
      smallerBaseline?.mode === copy.mode &&
      smallerBaseline.spoolPath === baseline.spoolPath &&
      smallerBaseline.gifPath === baseline.gifPath;
    if (!localMatches) {
      smallerBaseline = {
        mode: copy.mode,
        gifPath: baseline.gifPath,
        spoolPath: baseline.spoolPath,
        quality: baseline.quality,
        sizeBytes: baseline.sizeBytes,
        frames: baseline.frames,
        width: baseline.width,
        height: baseline.height,
        encodeStatus: next.encodeStatus,
      };
      smallerSawEncoding = next.encoding;
      setResultStatus(
        next.toolbarAvailable
          ? "Making a smaller copy — progress is on the toolbar."
          : "Making a smaller copy…",
        "info",
        true,
      );
    }
    return false;
  }
  if (copy.seq === appliedSmallerOutcomeSeq) return false;
  const result = next.result;
  // The outcome only applies to the exact result it settled
  // on; anything else is a superseded take, not this copy.
  if (!result || result.spoolPath !== baseline.spoolPath || next.encoding) {
    return false;
  }
  const matches =
    copy.status === "smaller"
      ? result.sizeBytes < baseline.sizeBytes
      : copy.status === "notSmaller"
        ? result.gifPath === baseline.gifPath &&
          result.sizeBytes === baseline.sizeBytes
        : result.sizeBytes > baseline.sizeBytes;
  if (!matches) return false;
  appliedSmallerOutcomeSeq = copy.seq;
  if (copy.status === "smaller") {
    setResultStatus(
      `Smaller copy ready — now ${formatBytes(result.sizeBytes)}. ` +
        `Your original is kept.`,
      "success",
    );
  } else {
    // No smaller copy: that mode's estimate comes off the
    // card for this exact result instead of promising a
    // shrink that cannot happen, restored here even though
    // the panel that dispatched the copy was destroyed.
    smallerExhaustedModes.add(`${resultSignature(result)}|${copy.mode}`);
    setResultStatus(
      copy.status === "notSmaller"
        ? `That copy wouldn't be smaller, so none was made. ` +
          `Your GIF is unchanged (${formatBytes(result.sizeBytes)}).`
        : `That copy came out larger (${formatBytes(result.sizeBytes)}), ` +
          `so it was not kept as the smaller option. Your original is kept.`,
      "info",
      true,
    );
  }
  return true;
}

/**
 * Restore unsaved hotkey edits the backend held across panel
 * destruction, as unsaved changes — never saved implicitly.
 * A draft equal to the saved hotkeys is not unsaved work
 * (e.g. a report that landed after its save), and a panel
 * that already has edits of its own is never overwritten.
 */
function restoreSettingsDraft(next: UiState): void {
  const draft = next.settingsDraft;
  if (!draft || settingsDirty) return;
  const saved = acknowledgedSettings ?? next.settings;
  if (
    draft.pauseHotkey.trim() === saved.pauseHotkey &&
    draft.stopHotkey.trim() === saved.stopHotkey
  ) {
    return;
  }
  el<HTMLInputElement>("#pause-hotkey").value = draft.pauseHotkey;
  el<HTMLInputElement>("#stop-hotkey").value = draft.stopHotkey;
  settingsDirty = true;
  settingsAppliedOnce = true;
  setSettingsStatus("Unsaved changes.", "info", true);
}

/** Report the current hotkey edits to the backend draft
 * backup (or clear it when they match the saved values), so
 * destroying this panel cannot discard them. Fire-and-forget:
 * the edits themselves stay in the inputs either way. */
function reportSettingsDraft(): void {
  if (!runningUnderTauri()) return;
  const pauseHotkey = el<HTMLInputElement>("#pause-hotkey").value;
  const stopHotkey = el<HTMLInputElement>("#stop-hotkey").value;
  const saved = acknowledgedSettings;
  const draft =
    saved &&
    pauseHotkey.trim() === saved.pauseHotkey &&
    stopHotkey.trim() === saved.stopHotkey
      ? null
      : { pauseHotkey, stopHotkey };
  void invoke("report_settings_draft", { draft }).catch(() => undefined);
}

/**
 * Encoding progress + Cancel in this panel, only when no
 * live toolbar exists to carry them. With a toolbar this
 * section never shows — encoding stays toolbar-only and
 * nothing here duplicates the strip.
 */
function renderEncodingFallback(): void {
  const section = el<HTMLElement>("#encoding-fallback");
  if (!ui) {
    section.hidden = true;
    return;
  }
  if (!ui.encoding) encodeCancelRequested = false;
  const show = ui.encoding && !ui.toolbarAvailable;
  section.hidden = !show;
  if (!show) return;
  const progress = el<HTMLProgressElement>("#encoding-progress");
  const text = el<HTMLParagraphElement>("#encoding-fallback-text");
  if (ui.framesTotal > 0) {
    const fraction = Math.min(1, Math.max(0, ui.framesDone / ui.framesTotal));
    progress.value = fraction;
    text.textContent =
      `Making your GIF… ${Math.round(fraction * 100)}% ` +
      `(${ui.framesDone} of ${ui.framesTotal} frames)`;
  } else {
    progress.removeAttribute("value");
    text.textContent = "Making your GIF…";
  }
  const cancel = el<HTMLButtonElement>("#cancel-encode");
  cancel.disabled = encodeCancelRequested;
  cancel.textContent = encodeCancelRequested ? "Cancelling…" : "Cancel";
}

function renderResult(): void {
  if (!ui) return;
  const { result, encodeStatus, phase } = ui;
  // The phase covers the ask-before-saving gap, when the phase
  // is already "encoding" but no encode is running yet: the
  // panel stays minimal then too, never an empty card.
  const encoding = ui.encoding || phase === "encoding";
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
  const encodingNote = el<HTMLElement>("#encoding-note");
  const cancelledSection = el<HTMLElement>("#cancelled-section");
  const errorSection = el<HTMLElement>("#error-section");
  const hasTake = !!result || encodeStatus === "cancelled" || encodeStatus === "failed";
  // No smaller copy can shrink this exact GIF: estimates come
  // off the card and Make smaller disables instead of offering
  // a futile re-export.
  const exhausted = noSmallerChoices(result);

  // Route back to the retained take from the gear panel:
  // collapsing the result panel keeps the take, so "Last
  // recording" reopens it (preview, Copy GIF, Make smaller,
  // Try again). Unavailable when there is no take to show —
  // encoding alone does not enable it, because encoding
  // progress lives on the toolbar, not in this panel.
  const lastRecording = el<HTMLButtonElement>("#nav-last-recording");
  const lastAvailable = hasTake;
  lastRecording.disabled = !lastAvailable;
  lastRecording.title = lastAvailable
    ? "Open the last recording"
    : "No recording yet — record something first";

  // Encoding renders minimal here while a live toolbar
  // exists — one line pointing at the toolbar strip, no
  // progress, no card underneath it. With no live toolbar
  // the fallback section above the views carries progress
  // and Cancel instead, so the line (which would point at a
  // toolbar that is not there) stays hidden. The compact
  // card appears only once the GIF is ready (or the encode
  // settles cancelled / failed).
  encodingNote.hidden = !encoding || !ui.toolbarAvailable;
  heading.textContent = encoding
    ? "Recording"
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
        : `Recording… stop from the toolbar or with ${ui.settings.stopHotkey}; pause with ${ui.settings.pauseHotkey}. Encoding progress shows on the toolbar; the GIF preview will appear here when it is ready.`;
  }

  previewWrap.hidden = !result || encoding;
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

  facts.hidden = !result || encoding;
  pathLine.hidden = !result || encoding;
  if (result && !encoding) {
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
    const smallest = smallestEstimate(result);
    const estimate =
      smallest === null ? null : `about ~${formatBytes(smallest)}`;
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

  cancelledSection.hidden = encodeStatus !== "cancelled" || encoding;
  el<HTMLButtonElement>("#retry-encode").disabled = resultBusy || encoding || !ui.canRetry;

  const showError = encodeStatus === "failed" && !!ui.encodeError;
  errorSection.hidden = !showError;
  if (showError) el<HTMLParagraphElement>("#error-message").textContent = ui.encodeError;
  const retryError = el<HTMLButtonElement>("#retry-encode-error");
  retryError.hidden = !ui.canRetry;
  retryError.disabled = resultBusy || encoding;

  const fileActionDisabled = resultBusy || encoding;
  // A backend-pending smaller copy disables Make smaller
  // even if this webview has no local baseline for it.
  const smallerPending = ui.smallerCopy?.status === "pending";
  // Sub-sections belong to a settled result; encoding (or losing
  // the take) closes them rather than leaving them stale.
  if (!result || encoding || exhausted) {
    smallerOpen = false;
    if (!result || encoding) deleteConfirmOpen = false;
  }
  const reexport = el<HTMLButtonElement>("#reexport");
  reexport.hidden = !result || encoding;
  // Also disabled while a copy is in flight but its encoding
  // snapshot has not arrived yet (smallerBaseline), and when no
  // smaller option remains for this GIF.
  reexport.disabled =
    fileActionDisabled || !!smallerBaseline || smallerPending || exhausted;
  if (exhausted) reexport.title = "No smaller option for this GIF";
  else reexport.removeAttribute("title");
  reexport.setAttribute("aria-expanded", String(smallerOpen));
  el<HTMLElement>("#smaller-section").hidden = !smallerOpen || !result || encoding;
  renderSmallerChoices(
    result,
    fileActionDisabled || !!smallerBaseline || smallerPending,
  );
  const makeCopy = el<HTMLButtonElement>("#make-copy");
  makeCopy.disabled =
    fileActionDisabled ||
    !!smallerBaseline ||
    smallerPending ||
    !selectedSmallerMode;
  for (const id of ["#copy-file", "#open-folder"]) {
    const btn = el<HTMLButtonElement>(id);
    btn.hidden = !result || encoding;
    btn.disabled = fileActionDisabled;
  }
  el<HTMLButtonElement>("#copy-file").title =
    "Copy the GIF so you can paste it where you want to share it";
  const recordAgain = el<HTMLButtonElement>("#record-again");
  recordAgain.hidden = !hasTake || encoding;
  recordAgain.disabled = resultBusy || encoding;
  const done = el<HTMLButtonElement>("#close-result");
  done.hidden = !hasTake || encoding;
  done.disabled = resultBusy || encoding;
  const deleteButton = el<HTMLButtonElement>("#delete-take");
  deleteButton.hidden = !hasTake || deleteConfirmOpen || encoding;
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
      ? "This permanently deletes the GIF shown here and its " +
        "temporary recording. It can't be undone. Any original or " +
        "smaller copy made earlier is kept."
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
  // Unsaved edits (typed here, or restored from the backend
  // draft) are never clobbered by a state refresh.
  if (settingsDirty) {
    settingsAppliedOnce = true;
    return;
  }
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
  // Any other card action abandons an in-flight smaller copy.
  abandonSmallerCopy();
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
  const retry = (): void => {
    void runResultAction(
      "retry_encode",
      ui?.toolbarAvailable
        ? "Encoding — progress is on the toolbar."
        : "Encoding…",
    );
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
  el<HTMLButtonElement>("#make-copy").addEventListener("click", () => {
    if (selectedSmallerMode) startMakeSmaller(selectedSmallerMode);
  });
  // Panel Cancel, shown only with no live toolbar (see
  // renderEncodingFallback); mirrors the toolbar Cancel by
  // cancelling the encode and keeping the recording.
  el<HTMLButtonElement>("#cancel-encode").addEventListener("click", () => {
    if (!ui?.encoding || ui.toolbarAvailable || encodeCancelRequested) return;
    if (!runningUnderTauri()) {
      setGlobalStatus("Browser preview — there is no encode to cancel.", "info", true);
      return;
    }
    encodeCancelRequested = true;
    renderEncodingFallback();
    void invoke("cancel_encode").catch((err) => {
      encodeCancelRequested = false;
      renderEncodingFallback();
      setGlobalStatus(errorText(err), "error", true);
    });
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
    // Back the edits up outside this webview, so destroying
    // the panel (encoding, collapse) cannot discard them.
    // This never saves them — only Save hotkeys does.
    reportSettingsDraft();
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
        // Clear the draft backup when saved, or refresh it
        // with the newer edits made during the save.
        reportSettingsDraft();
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
        // a side effect of dismissing a sheet. While encoding
        // with a live toolbar, collapsing hands back to the
        // toolbar strip where the progress and Cancel live;
        // with no live toolbar the backend keeps this panel
        // open as the only progress / Cancel surface.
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
        // Progress is evidence a smaller copy really ran, even
        // if no full encoding snapshot was seen. The numbers
        // are rendered here only with no live toolbar (the
        // fallback section); otherwise progress is
        // toolbar-only and renderResult shows one minimal line.
        if (smallerBaseline) smallerSawEncoding = true;
        ui = {
          ...ui,
          encoding: true,
          encodeStatus: "encoding",
          framesDone: event.payload.framesDone,
          framesTotal: event.payload.framesTotal,
        };
        renderEncodingFallback();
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
