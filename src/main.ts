// CropLoop frontend: one main window, six views.
//
// The capture frame is native-drawn and never a webview; this code runs
// only in the single lazy main window (label "main"). Welcome, recording
// result, settings, help, diagnostics and recovery are views here.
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

// Diagnostics local state.
let diagnosticsLoaded = false;

const setGlobalStatus = makeStatus(el<HTMLParagraphElement>("#global-status"));
const setResultStatus = makeStatus(el<HTMLParagraphElement>("#result-status"));
const setSettingsStatus = makeStatus(el<HTMLParagraphElement>("#settings-status"));
const setWelcomeStatus = makeStatus(el<HTMLParagraphElement>("#welcome-status"));
const setDiagnosticsStatus = makeStatus(el<HTMLParagraphElement>("#diagnostics-status"));
const setRecoveryStatus = makeStatus(el<HTMLParagraphElement>("#recovery-status"));

// ---------------------------------------------------------------------------
// Navigation
// ---------------------------------------------------------------------------

function showView(view: View, focusHeading = false): void {
  currentView = view;
  for (const v of VIEWS) {
    el<HTMLElement>(`#view-${v}`).hidden = v !== view;
  }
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
  if (focusHeading) {
    el<HTMLElement>(`#view-${view} h2`).focus({ preventScroll: true });
  }
  window.scrollTo({ top: 0 });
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

  renderResult();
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
        ? `Paused. Resume or stop from the frame toolbar, or with ${ui.settings.pauseHotkey} / ${ui.settings.stopHotkey}.`
        : `Recording… Stop from the frame toolbar or with ${ui.settings.stopHotkey}; pause with ${ui.settings.pauseHotkey}. This window will show the GIF when encoding finishes.`;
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
      ? "No recording yet. Position the frame over what you want to show and press Record on its toolbar — the finished GIF will appear here."
      : "No recording to show. (Browser preview — not running under Tauri.)";
  }

  meta.hidden = !result;
  pathLine.hidden = !result;
  if (result) {
    meta.textContent = [
      `${result.width}×${result.height}`,
      formatDuration(result.durationMs),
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
      return "Small: strongest compression — output scaled to two-thirds (1080p → 720p), capped at 10 fps. Best for sharing and busy screens; fine detail and gradients may soften.";
    case "Balanced":
      return "Balanced: the recommended default — full resolution, sharp UI text, moderate file size, capped at 15 fps.";
    case "Sharp":
      return "Sharp: maximum detail and colour fidelity at full frame rate, with the largest files. Re-export smaller can step down afterwards.";
  }
}

function updateSizeHint(): void {
  const fps = Number(el<HTMLSelectElement>("#fps").value);
  const quality = el<HTMLSelectElement>("#quality").value as Quality;
  el<HTMLParagraphElement>("#quality-desc").textContent = qualityDescription(quality);
  const hint = el<HTMLDivElement>("#size-hint");
  const risky = quality === "Sharp" && fps >= 15;
  hint.classList.toggle("size-hint-warn", risky);
  hint.textContent = risky
    ? `Size warning: at ${fps} fps${quality === "Sharp" ? " with Sharp quality" : ""}, ` +
      "large regions produce very large GIFs — a 1920×1080 region at 20 fps can " +
      "reach tens of megabytes for busy content, which many apps reject. " +
      "For sharing, keep the region as small as possible; 800×450 at 10 fps " +
      "with Balanced is a good starting point."
    : "Size guide: file size grows with region area, frame rate and how much " +
      "changes on screen. 800×450 at 10 fps is a good sharing size; a " +
      "1920×1080 region has about six times the pixels and will be far larger.";
}

function renderSettingsFromState(): void {
  if (!ui) return;
  // Never clobber unsaved edits with a state refresh.
  if (settingsAppliedOnce && settingsDirty) return;
  const settings = ui.settings;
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
  el<HTMLInputElement>("#save-dir").value = settings.saveDir ?? "";
  el<HTMLInputElement>("#pause-hotkey").value = settings.pauseHotkey;
  el<HTMLInputElement>("#stop-hotkey").value = settings.stopHotkey;
  el<HTMLInputElement>("#ask-first").checked = settings.askFirst;
  settingsAppliedOnce = true;
  updateSizeHint();
}

function renderRecovery(): void {
  if (!ui) return;
  const list = el<HTMLUListElement>("#recovery-list");
  el<HTMLDivElement>("#recovery-empty").hidden = ui.recovery.length !== 0;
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
    const discardButton = document.createElement("button");
    discardButton.type = "button";
    discardButton.className = "btn btn-danger-outline";
    discardButton.textContent = "Discard";
    actions.append(recoverButton, discardButton);

    let discardArmed = false;
    let discardTimer: number | undefined;
    recoverButton.addEventListener("click", () => {
      recoverButton.disabled = true;
      discardButton.disabled = true;
      setRecoveryStatus("Recovering recording…", "info", true);
      void invoke("recover_take", { spoolPath: recovery.spoolPath }).catch((err) => {
        setRecoveryStatus(`Could not recover: ${errorText(err)}`, "error", true);
        recoverButton.disabled = false;
        discardButton.disabled = false;
      });
      // Success arrives as ui-state-changed switching to the result view.
    });
    discardButton.addEventListener("click", () => {
      if (!discardArmed) {
        discardArmed = true;
        discardButton.textContent = "Confirm discard";
        discardButton.classList.add("btn-danger-armed");
        discardTimer = window.setTimeout(() => {
          discardArmed = false;
          discardButton.textContent = "Discard";
          discardButton.classList.remove("btn-danger-armed");
        }, 4_000);
        return;
      }
      window.clearTimeout(discardTimer);
      recoverButton.disabled = true;
      discardButton.disabled = true;
      void invoke("discard_recovery", { spoolPath: recovery.spoolPath })
        .then(() => setRecoveryStatus("Recording discarded.", "success"))
        .catch((err) => {
          setRecoveryStatus(`Could not discard: ${errorText(err)}`, "error", true);
          recoverButton.disabled = false;
          discardButton.disabled = false;
          discardButton.textContent = "Discard";
          discardButton.classList.remove("btn-danger-armed");
        });
    });
    item.append(details, actions);
    list.append(item);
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
    void (async () => {
      try {
        await invoke("set_onboarding_seen", { seen: dontShow.checked });
        // Close the window back to the frame; if there is no frame
        // (non-Windows / --settings) the backend keeps us in settings.
        await invoke("dismiss_welcome");
        if (!runningUnderTauri()) showView("settings");
      } catch (err) {
        setWelcomeStatus(errorText(err), "error", true);
      }
    })();
  });
  el<HTMLButtonElement>("#welcome-settings").addEventListener("click", () =>
    showView("settings", true),
  );
  el<HTMLButtonElement>("#welcome-help").addEventListener("click", () =>
    showView("help", true),
  );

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
    updateSizeHint();
    if (!settingsSaving) setSettingsStatus("Unsaved changes.", "info", true);
  });
  form.addEventListener("submit", (event) => {
    event.preventDefault();
    if (settingsSaving || !ui) return;
    settingsSaving = true;
    el<HTMLButtonElement>("#save-settings").disabled = true;
    setSettingsStatus("Saving…", "info", true);
    const saveDir = el<HTMLInputElement>("#save-dir").value.trim();
    const settings: SettingsInfo = {
      fps: Number(el<HTMLSelectElement>("#fps").value),
      quality: el<HTMLSelectElement>("#quality").value as Quality,
      cursorEnabled: el<HTMLInputElement>("#cursor-enabled").checked,
      saveDir: saveDir === "" ? null : saveDir,
      pauseHotkey: el<HTMLInputElement>("#pause-hotkey").value.trim(),
      stopHotkey: el<HTMLInputElement>("#stop-hotkey").value.trim(),
      askFirst: el<HTMLInputElement>("#ask-first").checked,
      onboardingSeen: ui.settings.onboardingSeen,
    };
    void invoke("save_settings", { settings })
      .then(() => {
        settingsDirty = false;
        setSettingsStatus("Saved. Applies from the next recording.", "success");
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
void init().catch((err: unknown) => {
  console.error("CropLoop UI failed to initialise", err);
  const loadingText = el<HTMLParagraphElement>("#loading-text");
  loadingText.textContent = `CropLoop UI failed to start: ${errorText(err)}`;
  el<HTMLButtonElement>("#loading-retry").hidden = false;
});
