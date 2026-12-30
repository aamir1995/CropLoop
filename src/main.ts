// CropLoop frontend: one main window, media-player layout.
//
// The capture frame is native-drawn and never a webview; this code runs
// only in the single lazy main window (label "main"). The stage hosts
// recording result / settings / help / diagnostics / recovery views
// above a bottom control bar (transport, elapsed clock, quick
// settings, resolution preset, view access); welcome is a simple
// dialog over the stage, with no settings in it.
//
// State model (the beta.1 "loading… + Record again" fix): the backend
// snapshot is the single source of truth. The frontend fetches the full
// UiState on load and receives the same payload on every change
// ("ui-state-changed"), including terminal encode states
// (ready / cancelled / failed) and the backend-requested view with a
// sequence number. One-shot events (encode-progress etc.) are only an
// optimisation, so an event fired before this webview registered its
// listeners can no longer strand the UI in an empty state. Every state
// renders real content or an error with a retry — never bare loading.
//
// Browser preview: append ?view=welcome|result|settings|help|
// diagnostics|recovery to the Vite URL; a clearly-labelled demo state
// is used when there is no Tauri backend.

import { convertFileSrc, invoke, isTauri } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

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
  return `${(Math.max(0, durationMs) / 1000).toFixed(1)} s`;
}

/** mm:ss clock (h:mm:ss past an hour), for the control bar and result. */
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
const QUALITIES: Quality[] = ["Small", "Balanced", "Sharp"];
const VIEWS: View[] = ["welcome", "result", "settings", "help", "diagnostics", "recovery"];

const demoSettings: SettingsInfo = {
  fps: 10,
  quality: "Balanced",
  cursorEnabled: true,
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
    phase: "idle",
    encodeStatus: "idle",
    encoding: false,
    framesDone: 0,
    framesTotal: 0,
    result: null,
    encodeError: null,
    canRetry: false,
    settings: demoSettings,
    recovery: [],
    hotkeyError: null,
    recentErrors: [],
    elapsedMs: 0,
    regionWidth: 800,
    regionHeight: 450,
  };
}

let ui: UiState | null = null;
let currentView: View = "settings";
let appliedViewSeq = 0;
let appliedStateSeq = 0;
let loaded = false;

// Result-view local state (not backend truth).
let resultBusy = false;
let cancelBusy = false;
let deleteArmed = false;
let deleteArmTimer: number | undefined;
let previewSrc = "";

// Settings-view local state.
let settingsDirty = false;
let settingsSaving = false;
let settingsAppliedOnce = false;

// Settings saves are serialised through a queue of field-scoped
// patches applied to the last backend-acknowledged settings (see
// queueSettingsSave). This window is the only writer of these
// fields (onboardingSeen is owned by set_onboarding_seen), and a
// state snapshot can lag an acknowledged save, so acknowledged
// settings — not ui.settings — are the base every save builds on
// and what the settings controls render from.
type SettingsPatch = Partial<Omit<SettingsInfo, "onboardingSeen">>;
let acknowledgedSettings: SettingsInfo | null = null;
let settingsSaveQueue: Promise<void> = Promise.resolve();

// Diagnostics local state.
let diagnosticsLoaded = false;

// Control-bar local state. Quick settings save immediately; the
// folder text is the only free-text field, so it alone can be dirty.
// A count, not a flag: several quick-setting saves can be queued.
let barSaveCount = 0;
let folderDirty = false;

// Recovery-view local state. The list is rebuilt only when the
// recovery data actually changes (signature cache), so state
// refreshes cannot cancel an armed discard or steal focus; armed
// and busy state live here, keyed by spool path, so they also
// survive a rebuild when the data does change.
let recoverySignature: string | null = null;
const recoveryArmed = new Set<string>();
const recoveryBusy = new Set<string>();
const recoveryArmTimers = new Map<string, number>();
// Clock interpolation between backend elapsed updates (~4/s while
// recording): base value + when it arrived; paused freezes it.
let clockBaseMs = 0;
let clockBaseAt = 0;
let clockPhase: Phase = "idle";

const setGlobalStatus = makeStatus(el<HTMLParagraphElement>("#global-status"));
const setResultStatus = makeStatus(el<HTMLParagraphElement>("#result-status"));
const setSettingsStatus = makeStatus(el<HTMLParagraphElement>("#settings-status"));
const setWelcomeStatus = makeStatus(el<HTMLParagraphElement>("#welcome-status"));
const setDiagnosticsStatus = makeStatus(el<HTMLParagraphElement>("#diagnostics-status"));
const setRecoveryStatus = makeStatus(el<HTMLParagraphElement>("#recovery-status"));
const setBarStatus = makeStatus(el<HTMLParagraphElement>("#bar-status"));

// ---------------------------------------------------------------------------
// Navigation
// ---------------------------------------------------------------------------

function showView(view: View, focusHeading = false): void {
  currentView = view;
  for (const v of VIEWS) {
    el<HTMLElement>(`#view-${v}`).hidden = v !== view;
  }
  // Welcome is a modal dialog: the control bar and its warnings are
  // not reachable behind it.
  const welcome = view === "welcome";
  el<HTMLElement>("#control-bar").hidden = welcome;
  el<HTMLElement>("#stage").hidden = welcome;
  if (welcome) el<HTMLElement>("#bar-warnings").hidden = true;
  else renderWarnings();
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
  ui = next;
  loaded = true;
  // Seed the acknowledged settings once; afterwards only
  // onboardingSeen (owned by the backend command) is taken from
  // snapshots, which can lag a save this window just made.
  acknowledgedSettings = acknowledgedSettings
    ? { ...acknowledgedSettings, onboardingSeen: next.settings.onboardingSeen }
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
  renderBar();
  renderSettingsFromState();
  renderRecovery();
  renderRecentErrors();
  el<HTMLInputElement>("#show-welcome").checked = !next.settings.onboardingSeen;
  // The welcome "don't show again" checkbox keeps its own state
  // (default ticked); it is persisted on toggle / Get started.
}

function reexportLabel(quality: Quality): string {
  switch (quality) {
    case "Sharp":
      return "Re-export smaller (Sharp → Balanced)";
    case "Balanced":
      return "Re-export smaller (Balanced → Small)";
    case "Small":
      return "Re-export smaller (half frame rate)";
  }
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
  const meta = el<HTMLParagraphElement>("#result-meta");
  const pathLine = el<HTMLParagraphElement>("#result-path");
  const sizeBadge = el<HTMLParagraphElement>("#size-badge");
  const encodeSection = el<HTMLElement>("#encode-section");
  const cancelledSection = el<HTMLElement>("#cancelled-section");
  const errorSection = el<HTMLElement>("#error-section");
  const hasTake = !!result || encodeStatus === "cancelled" || encodeStatus === "failed";

  heading.textContent = encoding
    ? "Encoding…"
    : result
      ? "Recording ready"
      : encodeStatus === "cancelled"
        ? "Encoding cancelled"
        : encodeStatus === "failed"
          ? "Something went wrong"
          : phase === "recording" || phase === "paused"
            ? "Recording in progress"
            : "Recording";

  const recording = phase === "recording" || phase === "paused";
  recordingNotice.hidden = !recording;
  if (recording) {
    el<HTMLParagraphElement>("#result-recording-text").textContent =
      phase === "paused"
        ? `Paused at ${formatClock(ui.elapsedMs)}. Resume or stop from the control bar or frame toolbar, or with ${ui.settings.pauseHotkey} / ${ui.settings.stopHotkey}.`
        : `Recording… the control-bar clock shows the recorded time. Stop from the control bar, the frame toolbar or with ${ui.settings.stopHotkey}; pause with ${ui.settings.pauseHotkey}. The GIF preview will appear here when encoding finishes.`;
  }

  const durationChip = el<HTMLParagraphElement>("#result-duration");
  durationChip.hidden = !result;
  if (result) {
    durationChip.textContent = `Duration ${formatClock(result.durationMs)}`;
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
      ? "No recording yet. Position the frame over what you want to show, then press Record in the control bar below or on the frame toolbar — the finished GIF will appear here."
      : "No recording to show. (Browser preview — not running under Tauri.)";
  }

  meta.hidden = !result;
  pathLine.hidden = !result;
  if (result) {
    meta.textContent = [
      `${result.width}×${result.height}`,
      `${formatClock(result.durationMs)} (${formatDuration(result.durationMs)})`,
      formatBytes(result.sizeBytes),
      `${result.frames} frames`,
      result.droppedFrames > 0
        ? `${result.droppedFrames} dropped frame${result.droppedFrames === 1 ? "" : "s"}`
        : "no dropped frames",
      `${result.quality} quality`,
    ].join(" · ");
    pathLine.textContent = result.gifPath;
    pathLine.title = result.gifPath;
  }

  if (result && result.sizeBytes > 10 * MB) {
    sizeBadge.hidden = false;
    sizeBadge.className = "badge badge-danger";
    sizeBadge.textContent =
      `Very large GIF (${formatBytes(result.sizeBytes)}) — many apps and ` +
      "sites will reject a file this size. Re-export smaller is strongly recommended.";
  } else if (result && result.sizeBytes > 5 * MB) {
    sizeBadge.hidden = false;
    sizeBadge.className = "badge badge-warning";
    sizeBadge.textContent =
      `Large GIF (${formatBytes(result.sizeBytes)}) — consider Re-export smaller ` +
      "before sharing.";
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
      label.textContent = `Encoding… ${pct}% (${ui.framesDone}/${ui.framesTotal} frames)`;
    } else {
      track.classList.add("indeterminate");
      fill.style.width = "";
      track.removeAttribute("aria-valuenow");
      label.textContent =
        ui.framesDone > 0 ? `Encoding… ${ui.framesDone} frames` : "Encoding…";
    }
  }
  el<HTMLButtonElement>("#cancel-encode").disabled = cancelBusy;

  cancelledSection.hidden = encodeStatus !== "cancelled" || encoding;
  el<HTMLButtonElement>("#retry-encode").disabled = resultBusy || encoding || !ui.canRetry;

  const showError = encodeStatus === "failed" && !!ui.encodeError;
  errorSection.hidden = !showError;
  if (showError) el<HTMLParagraphElement>("#error-message").textContent = ui.encodeError;
  const retryError = el<HTMLButtonElement>("#retry-encode-error");
  retryError.hidden = !ui.canRetry;
  retryError.disabled = resultBusy || encoding;

  const fileActionDisabled = resultBusy || encoding;
  const reexport = el<HTMLButtonElement>("#reexport");
  reexport.hidden = !result;
  if (result) reexport.textContent = reexportLabel(result.quality);
  reexport.disabled = fileActionDisabled;
  for (const id of ["#copy-file", "#open-folder", "#copy-path"]) {
    const btn = el<HTMLButtonElement>(id);
    btn.hidden = !result;
    btn.disabled = fileActionDisabled;
  }
  const recordAgain = el<HTMLButtonElement>("#record-again");
  recordAgain.hidden = !hasTake;
  recordAgain.disabled = resultBusy || encoding;
  const done = el<HTMLButtonElement>("#close-result");
  done.hidden = !hasTake;
  done.disabled = resultBusy || encoding;
  const deleteButton = el<HTMLButtonElement>("#delete-take");
  deleteButton.hidden = !hasTake;
  deleteButton.disabled = fileActionDisabled;
  deleteButton.textContent = deleteArmed ? "Confirm delete" : "Delete";
  deleteButton.classList.toggle("btn-danger-armed", deleteArmed);
  el<HTMLParagraphElement>("#result-hint").hidden = !result || encoding;
}

function qualityDescription(quality: Quality): string {
  switch (quality) {
    case "Small":
      return "Small: strongest compression — output scaled to half size (1080p → 540p), capped at 10 fps (8 fps on busy screens). Best for sharing and busy screens; fine detail and gradients may soften.";
    case "Balanced":
      return "Balanced: the recommended default — full resolution, sharp UI text, moderate file size, capped at 15 fps (12 fps on busy screens).";
    case "Sharp":
      return "Sharp: maximum detail and colour fidelity at full frame rate, with the largest files. Re-export smaller can step down afterwards.";
  }
}

const RESOLUTION_PRESETS: Array<[number, number]> = [
  [640, 360],
  [800, 450],
  [1280, 720],
  [1920, 1080],
];

/** Region the warnings should reason about: the frame's actual size
 * when known, otherwise the selected preset. */
function warningRegion(): { width: number; height: number } | null {
  if (ui && ui.regionWidth > 0 && ui.regionHeight > 0) {
    return { width: ui.regionWidth, height: ui.regionHeight };
  }
  const value = el<HTMLSelectElement>("#resolution").value;
  const match = /^(\d+)x(\d+)$/.exec(value);
  return match ? { width: Number(match[1]), height: Number(match[2]) } : null;
}

interface BarWarning {
  kind: "warn" | "note";
  text: string;
}

/** Contextual warnings above the control bar: large-file risk for
 * big region / high fps / Sharp combinations, and the degraded
 * quality Small's downscale causes. Ratios are picture-data rates
 * against 800×450 at 10 fps — arithmetic, not a size promise, since
 * content decides the final file. */
function computeWarnings(): BarWarning[] {
  const warnings: BarWarning[] = [];
  const fps = Number(el<HTMLSelectElement>("#fps").value);
  const quality = el<HTMLSelectElement>("#quality").value as Quality;
  const region = warningRegion();
  if (region) {
    const { width, height } = region;
    const pixels = width * height;
    const ratio = (pixels * fps) / (800 * 450 * 10);
    const large =
      ratio >= 4 ||
      pixels >= 1920 * 1080 ||
      (quality === "Sharp" && fps >= 15 && pixels >= 1280 * 720);
    if (large) {
      warnings.push({
        kind: "warn",
        text:
          `Large file risk: ${width}×${height} at ${fps} fps` +
          `${quality === "Sharp" ? " with Sharp quality" : ""} is about ` +
          `${ratio.toFixed(1)}× the picture data of 800×450 at 10 fps. ` +
          "Busy content can reach tens of megabytes, which many apps " +
          "reject. A smaller region, lower frame rate or Balanced/Small " +
          "quality will be far smaller.",
      });
    } else if (ratio >= 2.5) {
      warnings.push({
        kind: "note",
        text:
          `Size note: ${width}×${height} at ${fps} fps is about ` +
          `${ratio.toFixed(1)}× the picture data of 800×450 at 10 fps, ` +
          "so expect a noticeably larger GIF.",
      });
    }
    if (quality === "Small") {
      const outW = Math.round(width / 2);
      const outH = Math.round(height / 2);
      warnings.push({
        kind: "warn",
        text:
          `Small downscales the output to about ${outW}×${outH} and caps ` +
          "the frame rate at 10 fps — fine text and gradients may soften. " +
          "Balanced keeps full resolution if detail matters.",
      });
    }
  } else if (quality === "Small") {
    warnings.push({
      kind: "warn",
      text:
        "Small downscales the output to half size and caps the " +
        "frame rate at 10 fps — fine text and gradients may soften.",
    });
  }
  if (quality === "Small" && fps > 10) {
    warnings.push({
      kind: "note",
      text: `Small caps recording at 10 fps; the selected ${fps} fps will not be used.`,
    });
  } else if (quality === "Balanced" && fps > 15) {
    warnings.push({
      kind: "note",
      text: `Balanced caps recording at 15 fps; the selected ${fps} fps will not be used. Use Sharp for the full rate, at a larger file size.`,
    });
  } else if (quality === "Sharp" && fps >= 15 && warnings.length === 0) {
    warnings.push({
      kind: "warn",
      text:
        `Sharp at ${fps} fps gives maximum detail and the largest files. ` +
        "Re-export smaller can step down afterwards.",
    });
  }
  return warnings.slice(0, 3);
}

function renderWarnings(): void {
  const strip = el<HTMLDivElement>("#bar-warnings");
  if (currentView === "welcome" || !loaded) {
    strip.hidden = true;
    return;
  }
  const warnings = computeWarnings();
  strip.hidden = warnings.length === 0;
  strip.replaceChildren();
  for (const warning of warnings) {
    const line = document.createElement("p");
    line.className = warning.kind === "warn" ? "bar-warning" : "bar-note";
    line.textContent = warning.text;
    strip.append(line);
  }
  el<HTMLParagraphElement>("#quality-desc").textContent = qualityDescription(
    el<HTMLSelectElement>("#quality").value as Quality,
  );
}

/** Elapsed clock in the control bar; interpolates while recording
 * between backend updates, frozen when paused/encoding/finished. */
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
    el<HTMLParagraphElement>(".clock").setAttribute(
      "aria-label",
      `Elapsed recording time ${Math.floor(totalSeconds / 60)} minutes ` +
        `${totalSeconds % 60} seconds`,
    );
  }
}

function renderBar(): void {
  if (!ui) return;
  const { phase, encoding } = ui;
  const recording = phase === "recording";
  const paused = phase === "paused";
  // Lock on the phase, not just the encoding flag: while the
  // ask-before-saving dialogue is open the phase is already
  // "encoding" but no encode is running yet, and Record then
  // would discard the finished, unsaved take.
  const encodingPhase = phase === "encoding" || encoding;
  const busy = recording || paused || encodingPhase;

  const record = el<HTMLButtonElement>("#transport-record");
  record.disabled = busy;
  record.title = ui.result
    ? "Record a new take (R) — the current GIF stays saved"
    : "Record (R)";
  const pause = el<HTMLButtonElement>("#transport-pause");
  pause.disabled = !(recording || paused);
  pause.textContent = paused ? "Resume" : "Pause";
  pause.setAttribute("aria-label", paused ? "Resume recording" : "Pause recording");
  el<HTMLButtonElement>("#transport-stop").disabled = !(recording || paused);
  el<HTMLButtonElement>("#transport-cancel").disabled = !(recording || paused);

  const dot = el<HTMLSpanElement>("#phase-dot");
  dot.className =
    "phase-dot" +
    (recording ? " phase-recording" : paused ? " phase-paused" : encodingPhase ? " phase-encoding" : "");
  el<HTMLSpanElement>("#phase-label").textContent = recording
    ? "Recording"
    : paused
      ? "Paused"
      : encodingPhase
        ? "Encoding…"
        : phase === "result"
          ? "Ready — take shown above"
          : "Ready";

  // Quick settings lock while a take/encode is in progress: they
  // apply to the next recording, and changing them mid-take would
  // only confuse which settings the take used.
  for (const id of ["#fps", "#quality", "#resolution", "#cursor-enabled", "#ask-first", "#save-dir"]) {
    (el<HTMLElement>(id) as HTMLInputElement | HTMLSelectElement).disabled = busy;
  }

  // Reflect acknowledged settings, without clobbering a queued or
  // in-flight save or the folder text being typed.
  if (barSaveCount === 0) {
    const settings = acknowledgedSettings ?? ui.settings;
    const fpsSelect = el<HTMLSelectElement>("#fps");
    if (!Array.from(fpsSelect.options).some((o) => Number(o.value) === settings.fps)) {
      const option = document.createElement("option");
      option.value = String(settings.fps);
      option.textContent = `${settings.fps} fps`;
      fpsSelect.append(option);
    }
    fpsSelect.value = String(settings.fps);
    el<HTMLSelectElement>("#quality").value = QUALITIES.includes(settings.quality)
      ? settings.quality
      : "Balanced";
    el<HTMLInputElement>("#cursor-enabled").checked = settings.cursorEnabled;
    el<HTMLInputElement>("#ask-first").checked = settings.askFirst;
    const folder = el<HTMLInputElement>("#save-dir");
    if (!folderDirty && document.activeElement !== folder) {
      folder.value = settings.saveDir ?? "";
    }
  }

  // Resolution dropdown mirrors the frame's actual region; a size
  // that matches no preset shows as Custom (W×H).
  if (ui.regionWidth > 0 && ui.regionHeight > 0) {
    const select = el<HTMLSelectElement>("#resolution");
    const custom = el<HTMLOptionElement>("#resolution-custom");
    const preset = RESOLUTION_PRESETS.some(
      ([w, h]) => w === ui!.regionWidth && h === ui!.regionHeight,
    );
    if (preset) {
      custom.hidden = true;
      select.value = `${ui.regionWidth}x${ui.regionHeight}`;
    } else {
      custom.hidden = false;
      custom.textContent = `Custom ${ui.regionWidth}×${ui.regionHeight}`;
      select.value = "custom";
    }
  }
  renderWarnings();
}

function renderSettingsFromState(): void {
  if (!ui) return;
  // Never clobber unsaved hotkey edits with a state refresh.
  // (Quick settings live in the control bar; see renderBar.)
  if (settingsAppliedOnce && settingsDirty) return;
  const settings = acknowledgedSettings ?? ui.settings;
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
      btn.disabled = recoveryBusy.has(spoolPath);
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
      if (recoveryBusy.has(recovery.spoolPath)) return;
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
      if (recoveryBusy.has(recovery.spoolPath)) return;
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
 * Queue a settings save. The backend replaces the whole settings
 * record, so each route (hotkey form, control-bar quick settings)
 * submits only the fields it owns as a patch; patches run one at a
 * time, each built on the settings the previous save had
 * acknowledged. Overlapping saves therefore cannot overwrite each
 * other with a stale copy of ui.settings, whichever order the
 * events arrived in. A failed save leaves the acknowledged base
 * untouched, so a queued patch behind it still applies cleanly.
 */
function queueSettingsSave(patch: SettingsPatch): Promise<void> {
  const run = async (): Promise<void> => {
    if (!acknowledgedSettings) throw new Error("Settings have not loaded yet.");
    const settings: SettingsInfo = { ...acknowledgedSettings, ...patch };
    await invoke("save_settings", { settings });
    // Keep any onboardingSeen merged from a snapshot while this
    // save was in flight; the backend owns that field.
    acknowledgedSettings = {
      ...settings,
      onboardingSeen: acknowledgedSettings.onboardingSeen,
    };
  };
  const result = settingsSaveQueue.then(run, run);
  // Keep the queue alive after a failure; the caller still sees it
  // through the returned promise.
  settingsSaveQueue = result.catch(() => undefined);
  return result;
}

function disarmDelete(): void {
  window.clearTimeout(deleteArmTimer);
  deleteArmed = false;
}

async function runResultAction(command: string, successMessage: string): Promise<void> {
  if (resultBusy) return;
  disarmDelete();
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
      if (view && VIEWS.includes(view)) showView(view);
    });
  });

  // Welcome
  const dontShow = el<HTMLInputElement>("#welcome-dont-show");
  dontShow.addEventListener("change", () => {
    void invoke("set_onboarding_seen", { seen: dontShow.checked }).catch((err) => {
      setWelcomeStatus(`Could not remember this: ${errorText(err)}`, "error", true);
    });
  });
  el<HTMLButtonElement>("#welcome-start").addEventListener("click", () => {
    // Browser preview has no backend to invoke; go straight to
    // settings instead of trapping the user on the welcome dialog.
    if (!runningUnderTauri()) {
      showView("settings");
      return;
    }
    void (async () => {
      try {
        await invoke("set_onboarding_seen", { seen: dontShow.checked });
        // Close the window back to the frame; if there is no frame
        // (non-Windows / --settings) the backend keeps us in settings.
        await invoke("dismiss_welcome");
      } catch (err) {
        setWelcomeStatus(errorText(err), "error", true);
      }
    })();
  });

  // Result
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
    void runResultAction("retry_encode", "Retrying encode…");
  };
  el<HTMLButtonElement>("#retry-encode").addEventListener("click", retry);
  el<HTMLButtonElement>("#retry-encode-error").addEventListener("click", retry);
  el<HTMLButtonElement>("#reexport").addEventListener("click", () =>
    void runResultAction("reexport_smaller", "Re-exporting smaller…"),
  );
  el<HTMLButtonElement>("#copy-file").addEventListener("click", () =>
    void runResultAction("copy_file", "File copied to the clipboard."),
  );
  el<HTMLButtonElement>("#open-folder").addEventListener("click", () =>
    void runResultAction("open_folder", "Opened the folder containing the GIF."),
  );
  el<HTMLButtonElement>("#copy-path").addEventListener("click", () =>
    void runResultAction("copy_path", "Path copied to the clipboard."),
  );
  el<HTMLButtonElement>("#record-again").addEventListener("click", () =>
    void runResultAction("record_again", "Ready — press Record on the frame."),
  );
  el<HTMLButtonElement>("#close-result").addEventListener("click", () =>
    void runResultAction("close_result", ""),
  );
  el<HTMLButtonElement>("#delete-take").addEventListener("click", () => {
    if (resultBusy || ui?.encoding) return;
    if (!deleteArmed) {
      deleteArmed = true;
      setResultStatus(
        ui?.result
          ? "Click Confirm delete to permanently delete this GIF and its recording."
          : "Click Confirm delete to permanently delete this recording.",
        "info",
        true,
      );
      renderResult();
      deleteArmTimer = window.setTimeout(() => {
        disarmDelete();
        renderResult();
      }, 4_000);
      return;
    }
    disarmDelete();
    void runResultAction("delete_take", "Recording deleted.");
  });

  // Settings
  const form = el<HTMLFormElement>("#settings-form");
  form.addEventListener("input", () => {
    settingsDirty = true;
    if (!settingsSaving) setSettingsStatus("Unsaved changes.", "info", true);
  });
  form.addEventListener("submit", (event) => {
    event.preventDefault();
    if (settingsSaving || !ui) return;
    settingsSaving = true;
    el<HTMLButtonElement>("#save-settings").disabled = true;
    setSettingsStatus("Saving…", "info", true);
    // Hotkeys only, as a patch on the acknowledged settings: quick
    // settings are owned by the control bar, and a queued save from
    // either route must not overwrite the other's fields.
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
        el<HTMLButtonElement>("#save-settings").disabled = false;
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

  // Control bar: transport
  const transport = (command: string): void => {
    if (!runningUnderTauri()) {
      setBarStatus("Browser preview — transport needs the app.", "info", true);
      return;
    }
    void invoke(command).catch((err) =>
      setBarStatus(errorText(err), "error", true),
    );
  };
  el<HTMLButtonElement>("#transport-record").addEventListener("click", () =>
    transport("record_start"),
  );
  el<HTMLButtonElement>("#transport-pause").addEventListener("click", () =>
    transport(ui?.phase === "paused" ? "record_resume" : "record_pause"),
  );
  el<HTMLButtonElement>("#transport-stop").addEventListener("click", () =>
    transport("record_stop"),
  );
  el<HTMLButtonElement>("#transport-cancel").addEventListener("click", () =>
    transport("record_cancel"),
  );

  // Control bar: quick settings save immediately (next recording).
  const saveBarSettings = (): void => {
    renderWarnings();
    if (!ui) return;
    if (!runningUnderTauri()) {
      setBarStatus("Browser preview — settings are not saved.", "info", true);
      return;
    }
    const saveDir = el<HTMLInputElement>("#save-dir").value.trim();
    // Quick-setting fields only, as a patch on the acknowledged
    // settings: the hotkeys are owned by the settings form, and a
    // queued save from either route must not overwrite the other's
    // fields with a stale copy.
    const patch: SettingsPatch = {
      fps: Number(el<HTMLSelectElement>("#fps").value),
      quality: el<HTMLSelectElement>("#quality").value as Quality,
      cursorEnabled: el<HTMLInputElement>("#cursor-enabled").checked,
      askFirst: el<HTMLInputElement>("#ask-first").checked,
      saveDir: saveDir === "" ? null : saveDir,
    };
    barSaveCount += 1;
    void queueSettingsSave(patch)
      .then(() => {
        // Folder text typed while this save was queued/in flight
        // is not saved yet; keep it dirty.
        if (el<HTMLInputElement>("#save-dir").value.trim() === saveDir) {
          folderDirty = false;
        }
        setBarStatus("Saved — applies to the next recording.", "success");
      })
      .catch((err) => {
        setBarStatus(`Could not save: ${errorText(err)}`, "error", true);
        void refreshState();
      })
      .finally(() => {
        barSaveCount -= 1;
        renderBar();
      });
  };
  for (const id of ["#fps", "#quality", "#cursor-enabled", "#ask-first"]) {
    el<HTMLElement>(id).addEventListener("change", saveBarSettings);
  }
  const folderInput = el<HTMLInputElement>("#save-dir");
  folderInput.addEventListener("input", () => {
    folderDirty = true;
  });
  folderInput.addEventListener("change", saveBarSettings);
  folderInput.addEventListener("keydown", (event) => {
    if (event.key === "Enter") {
      event.preventDefault();
      folderInput.blur(); // change event saves
    }
  });

  // Control bar: resolution preset resizes the frame region; the
  // applied (clamped) size returns in the next state snapshot.
  el<HTMLSelectElement>("#resolution").addEventListener("change", (event) => {
    const value = (event.target as HTMLSelectElement).value;
    const match = /^(\d+)x(\d+)$/.exec(value);
    renderWarnings();
    if (!match) return; // Custom: informational only
    if (!runningUnderTauri()) {
      setBarStatus("Browser preview — the frame is not resized.", "info", true);
      return;
    }
    void invoke("set_region_preset", {
      width: Number(match[1]),
      height: Number(match[2]),
    })
      .then(() =>
        // The frame may clamp the region to fit the screen; the
        // applied size arrives in the next state snapshot and is
        // what the dropdown then shows, so only claim the request.
        setBarStatus(
          `Frame resize to ${match[1]}×${match[2]} requested — it may be ` +
            "clamped to fit the screen; the size shown updates once applied.",
          "success",
        ),
      )
      .catch((err) => {
        setBarStatus(errorText(err), "error", true);
        void refreshState();
      });
  });

  // Window shortcuts (never while typing in a field): R record,
  // P pause/resume, S stop, Esc cancel / dismiss welcome.
  document.addEventListener("keydown", (event) => {
    // Held keys auto-repeat; transport actions fire once per press.
    if (event.repeat) return;
    if (event.metaKey || event.ctrlKey || event.altKey) return;
    const target = event.target as HTMLElement | null;
    if (
      target &&
      (target.tagName === "INPUT" ||
        target.tagName === "SELECT" ||
        target.tagName === "TEXTAREA" ||
        target.isContentEditable)
    ) {
      return;
    }
    if (currentView === "welcome") {
      if (event.key === "Escape" || event.key === "Enter") {
        event.preventDefault();
        el<HTMLButtonElement>("#welcome-start").click();
      }
      return;
    }
    const phase = ui?.phase;
    switch (event.key.toLowerCase()) {
      case "r":
        if (phase === "idle" || phase === "result") {
          event.preventDefault();
          transport("record_start");
        }
        break;
      case "p":
        if (phase === "recording") transport("record_pause");
        else if (phase === "paused") transport("record_resume");
        break;
      case "s":
        if (phase === "recording" || phase === "paused") transport("record_stop");
        break;
      case "escape":
        if (phase === "recording" || phase === "paused") transport("record_cancel");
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
    const view = VIEWS.includes(override as View) ? (override as View) : "welcome";
    applyState(demoState(view));
    setGlobalStatus("Browser preview — not running under Tauri.", "info", true);
    return;
  }

  try {
    await Promise.all([
      listen<UiState>("ui-state-changed", (event) => applyState(event.payload)),
      listen<EncodeProgress>("encode-progress", (event) => {
        if (!ui) return;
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
