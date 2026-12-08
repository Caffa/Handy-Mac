/**
 * RecordingOverlay — Main coordinator for the recording overlay window.
 *
 * This component composes extracted hooks and presentational components:
 * - useAppState: Sole source of truth for visibility and state machine.
 *   Listens to `app-state` events from the Rust TranscriptionCoordinator.
 *   Visibility is a pure function of AppState: Idle = hidden, else = visible.
 * - useOverlaySharedState: Shared mutable UI state (transcription preview,
 *   streaming text, mic warnings, etc.) and settings. Does NOT own visibility.
 * - useVisualizer: Audio level bars, mic health warnings
 * - useLiveCaptions: Streaming transcription display
 * - useRouterPreview: Router confirmation/editing flow
 * - useUSBRecovery: USB power cycling state
 *
 * Presentational components:
 * - VisualizerBars, LiveCaptionsBox, MicDeadWarning, USBCyclingProgress, RouterResultDisplay
 *
 * Scope: Coordination only — delegates all logic to hooks.
 * Dependencies: All hooks, all components, icons, i18n, commands.
 */
import React, { useCallback, useEffect, useRef } from "react";
import { useTranslation } from "react-i18next";
import {
  CancelIcon,
  MicrophoneIcon,
  RoutingIcon,
  TranscriptionIcon,
} from "../components/icons";
import "./RecordingOverlay.css";
import { commands } from "@/bindings";
import { useOverlaySharedState } from "./hooks/useOverlayState";
import { useAppState } from "./hooks/useAppState";
import { useOsType } from "@/hooks/useOsType";
import { useVisualizer } from "./hooks/useVisualizer";
import { useLiveCaptions } from "./hooks/useLiveCaptions";
import { useCaptionPanelGrow } from "./hooks/useCaptionPanelGrow";
import { useModelLoadIndicator } from "./hooks/useModelLoadIndicator";
import { useRouterPreview } from "./hooks/useRouterPreview";
import { useUSBRecovery } from "./hooks/useUSBRecovery";
import { useWriteForMe } from "./hooks/useWriteForMe";
import { useRecordingTimeoutWarning } from "./hooks/useRecordingTimeoutWarning";
import {
  deriveOverlayView,
  isBottomCaptionPosition,
  shouldFlipPillForBottom,
  CAPTION_BOX_BOTTOM_OFFSET_PX,
  CAPTION_BOX_TOP_OFFSET_PX,
} from "./lib/overlayView";
import {
  VisualizerBars,
  LiveCaptionsBox,
  MicDeadWarning,
  USBCyclingProgress,
  RouterResultDisplay,
  RecordingTimeoutWarning,
} from "./components";
import type { OverlayState } from "./hooks/useOverlayState";

const RecordingOverlay: React.FC = () => {
  const { t } = useTranslation();

  // ─── Backend-driven state — SOLE source of truth for visibility ──────
  const backendState = useAppState();

  // ─── Shared overlay UI state (NOT visibility) ───────────────────────
  const sharedState = useOverlaySharedState();
  const {
    setIsVisible,
    state: legacyState,
    setState,
    overlayScale,
    overlayPosition,
    direction,
    recordingElapsedSecs,
    // State owned by useOverlaySharedState, shared with sub-hooks
    transcriptionPreview,
    streamingText,
    captionSegments,
    routerResult,
    isEditing,
    editedText,
    countdown,
    isFadingOut,
    micDeadWarning,
    lowAudioWarning,
    usbCycleStage,
    timeoutWarningActive,
    timeoutWarningSeconds,
    timeoutWarningKind,
    liveCaptionsEnabled,
    // State setters needed by sub-hooks
    setTranscriptionPreview,
    setStreamingText,
    setCaptionSegments,
    setRouterResult,
    setIsEditing,
    setEditedText,
    setCountdown,
    setMicDeadWarning,
    setLowAudioWarning,
    setUsbCycleStage,
    setIsFadingOut,
    setTimeoutWarningActive,
    setTimeoutWarningSeconds,
    setTimeoutWarningKind,
    // Refs shared across hooks
    lastLevelTimeRef,
    recordingStartTimeRef,
    lowAudioHistoryRef,
    hadGoodAudioRef,
    smoothedLevelsRef,
    usbCyclingActiveRef,
    transcriptionPreviewRef,
    // Reset function for new recordings
    resetRecordingState,
  } = sharedState;

  // ─── Derived state from backend (sole source of truth) ──────────────
  const state: OverlayState = backendState.overlayState;
  const isRecording = backendState.isRecording;
  const isConfirming = backendState.isConfirming;
  const isUsbCycling = backendState.isUsbCycling;

  // BUGFIX (router regressions from commit 2255ae8):
  // After the router subprocess is spawned, FinishGuard drops immediately,
  // freeing the coordinator and setting backend state to Idle. At that point
  // backendState.isRouter becomes false (binding_id is null for Idle) even
  // though the router result hasn't arrived yet. Use routerResult as a
  // fallback signal — it's only non-null during router flows and persists
  // for the full 10-second display window.
  //
  // Defense in depth: a router result from a *previous* session must never
  // hide the pill/visualizer of a *new* recording. deriveOverlayView enforces
  // "recording wins" while preserving the solo-router result display.
  const { isRouter, isVisible, routerResultActive, showPill } =
    deriveOverlayView({
      backendStateKind: backendState.appState.state,
      backendIsVisible: backendState.isVisible,
      backendIsRouter: backendState.isRouter,
      routerResult,
    });

  // ─── Sync backend visibility to legacy setIsVisible ─────────────────
  // Sub-hooks like useUSBRecovery and useRouterPreview still use
  // setIsVisible for edge cases (USB cycling flash, router result timeout).
  // Keep it in sync with the backend authority.
  useEffect(() => {
    setIsVisible(backendState.isVisible);
  }, [backendState.isVisible, setIsVisible]);

  // ─── Bottom-anchored layout (macOS) ─────────────────────────────────
  // In OverlayPosition::Bottom|None the backend pins the window's BOTTOM
  // edge (overlay_window_y in src-tauri/src/overlay.rs), so the frontend
  // renders flipped: the pill at the window's bottom edge and the caption
  // box above it, growth extending upward. The router's tall preview
  // canvas (confirming/processing) keeps the legacy top-anchored window
  // and must NOT flip (shouldFlipPillForBottom). macOS only: the overlay
  // geometry constants are macOS-owned in this fork; other platforms keep
  // today's layout.
  const osType = useOsType();
  const isMacOS = osType === "macos";
  const flipPill =
    shouldFlipPillForBottom(overlayPosition, state, isRouter) && isMacOS;
  const bottomCaptions = isBottomCaptionPosition(overlayPosition) && isMacOS;

  // ─── Sync backend state to legacy setState ───────────────────────────
  // Sub-hooks like useUSBRecovery and useRouterPreview still use setState
  // for USB cycling transitions and router result timeout. Keep it in
  // sync with the backend authority.
  useEffect(() => {
    setState(backendState.overlayState);
  }, [backendState.overlayState, setState]);

  // ─── Recording timeout warning state ───────────────────────────────────
  const {
    active: timeoutWarningHookActive,
    secondsRemaining: timeoutWarningSecondsRemaining,
    kind: timeoutWarningHookKind,
    extend: handleExtendRecording,
  } = useRecordingTimeoutWarning();

  // Sync the hook's state into useOverlaySharedState so it is reset alongside
  // other mutable UI state when a new recording starts.
  useEffect(() => {
    setTimeoutWarningActive(timeoutWarningHookActive);
    setTimeoutWarningSeconds(timeoutWarningSecondsRemaining);
    setTimeoutWarningKind(timeoutWarningHookKind);
  }, [
    timeoutWarningHookActive,
    timeoutWarningSecondsRemaining,
    timeoutWarningHookKind,
    setTimeoutWarningActive,
    setTimeoutWarningSeconds,
    setTimeoutWarningKind,
  ]);

  // ─── Force click-through during non-interactive overlay phases ─────────
  // When the router is filing (Processing state) or showing results, the
  // overlay has nothing the user needs to interact with. Force click-through
  // so the NSTrackingArea doesn't disable ignoresMouseEvents and steal clicks.
  // Non-interactive transcribe states ("transcribing", "processing",
  // "usb-cycling") keep the fixed 800x280 canvas click-through so the
  // transparent region never eats clicks. Must stay in sync with
  // show_overlay_state_main in src-tauri/src/overlay.rs.
  // When the timeout warning is active, keep click-through OFF so the Extend
  // button is clickable on macOS.
  useEffect(() => {
    const forceClickThrough =
      // Filing... — nothing to interact with
      (state === "processing" && isRouter) ||
      // Router result displayed — just visual cards, no interaction
      routerResultActive ||
      // Non-interactive transcribe states keep the panel click-through.
      (!isRouter &&
        (state === "transcribing" ||
          state === "processing" ||
          state === "usb-cycling"));
    // Timeout warning has an interactive Extend button; explicitly disable
    // forced click-through so the button receives clicks.
    const effectiveForceClickThrough =
      forceClickThrough && !timeoutWarningActive;
    commands
      .setOverlayForceClickThrough(effectiveForceClickThrough)
      .catch(() => {});
  }, [state, isRouter, routerResultActive, timeoutWarningActive]);

  // ─── Write-for-me fast path progress (generating / pasting countdown) ──
  // Declared before the reset effect below, which clears it on new recordings.
  const {
    phase: writeForMePhase,
    msRemaining: writeForMeMsRemaining,
    reset: resetWriteForMe,
  } = useWriteForMe();

  // ─── Reset on new recording ──────────────────────────────────────────
  // When the backend transitions to Recording from any other state,
  // reset all mutable UI state (streaming text, warnings, etc.).
  const prevStateRef = useRef(backendState.appState.state);
  useEffect(() => {
    const currentState = backendState.appState.state;
    const prevState = prevStateRef.current;
    prevStateRef.current = currentState;

    if (currentState === "Recording" && prevState !== "Recording") {
      resetRecordingState();
      resetWriteForMe();
    }
  }, [backendState.appState.state, resetRecordingState, resetWriteForMe]);

  // ─── Visualizer (audio levels + mic warnings) ──────────────────────────
  const { levels } = useVisualizer({
    state,
    isVisible,
    isRecording,
    lastLevelTimeRef,
    recordingStartTimeRef,
    lowAudioHistoryRef,
    hadGoodAudioRef,
    smoothedLevelsRef,
    setMicDeadWarning,
    setLowAudioWarning,
  });

  // ─── Live caption panel growth state ──────────────────────────────────
  // Declared before useLiveCaptions so the options can read the ref.
  const captionBoxRef = useRef<HTMLDivElement | null>(null);
  const captionWordLimitRef = useRef<number | null>(null);
  const handleCaptionCapChange = useCallback((cap: number | null) => {
    captionWordLimitRef.current = cap;
  }, []);

  // ─── Live captions (streaming transcription) ──────────────────────────
  const { streaming } = useLiveCaptions({
    state,
    isVisible,
    isRecording,
    liveCaptionsEnabled,
    micDeadWarning,
    lowAudioWarning,
    captionWordLimitRef,
    streamingText,
    setStreamingText,
    setCaptionSegments,
  });

  // ─── Live caption panel growth ─────────────────────────────────────────
  // The caption box measures its own content height; this hook reports it
  // to the backend so the NSPanel grows with speech (words stay visible
  // instead of scrolling out of the fixed 280px canvas). Same gate as the
  // LiveCaptionsBox render below. The word cap the hook derives is fed to
  // useLiveCaptions via captionWordLimitRef.
  useCaptionPanelGrow({
    boxRef: captionBoxRef,
    active:
      isVisible &&
      backendState.appState.state === "Recording" &&
      liveCaptionsEnabled &&
      !routerResultActive,
    overlayScale,
    // Both layouts need the box's window-edge offset in the grow request:
    // top-anchored — the box hangs 80·s below the window's top edge, and
    // the base 280·s canvas only covers the box while measured <= 200·s;
    // bottom-anchored — 292·s above the window's bottom edge. Non-macOS
    // always takes the top branch (bottomCaptions is macOS-gated).
    boxReservePx: bottomCaptions
      ? CAPTION_BOX_BOTTOM_OFFSET_PX
      : CAPTION_BOX_TOP_OFFSET_PX,
    onCapChange: handleCaptionCapChange,
  });

  // ─── Model load indicator (upstream 20a6685e + 417dc6ac) ───────────────
  // Recording kicks the model load in the background; label the wait as
  // loading instead of a stuck "Transcribing..." (post-stop) or an empty
  // live preview (during recording, after the load runs >2s).
  const { modelLoading, modelLoadSlow } = useModelLoadIndicator();

  // ─── Router preview (confirmation, editing, result) ───────────────────
  const {
    handleTranscriptionClick,
    handleSendEdited,
    handleCancelEdit,
    handleEditedTextChange,
    textareaRef,
  } = useRouterPreview({
    state,
    isVisible,
    setState,
    setIsVisible,
    isRouter,
    isConfirming,
    isRecording,
    transcriptionPreview,
    transcriptionPreviewRef,
    routerResult,
    isEditing,
    editedText,
    countdown,
    isFadingOut,
    setTranscriptionPreview,
    setRouterResult,
    setIsEditing,
    setEditedText,
    setCountdown,
    setIsFadingOut,
  });

  // ─── USB recovery (power cycling state) ───────────────────────────────
  const { usbCyclingElapsed } = useUSBRecovery({
    state,
    setState,
    setIsVisible,
    isUsbCycling,
    setMicDeadWarning,
    setLowAudioWarning,
    setUsbCycleStage,
    usbCyclingActiveRef,
    smoothedLevelsRef,
    recordingStartTimeRef,
    lowAudioHistoryRef,
    hadGoodAudioRef,
  });

  // ─── Cancel handler ───────────────────────────────────────────────────
  // Send cancel to the backend. The backend will emit AppState::Idle,
  // which useAppState will pick up and set isVisible=false.
  // No need to set visibility locally — the state machine handles it.
  const handleCancel = useCallback(async () => {
    try {
      await commands.cancelOperation();
    } catch (err) {
      console.error("[Overlay] cancelOperation command failed:", err);
    }
    // Reset local UI state as a precaution, but do NOT set visibility.
    // The backend's cancelOperation will emit AppState::Idle which
    // useAppState will receive, setting isVisible=false.
    setStreamingText("");
    setTranscriptionPreview("");
  }, [setStreamingText, setTranscriptionPreview]);

  // ─── Icon selection ───────────────────────────────────────────────────
  const getIcon = () => {
    if (isRouter) {
      const iconColor = "#3b82f6";
      return <RoutingIcon color={iconColor} width={30} height={30} />;
    }
    if (state === "recording") {
      return <MicrophoneIcon width={30} height={30} />;
    }
    return <TranscriptionIcon width={30} height={30} />;
  };

  // ─── Overlay class names ──────────────────────────────────────────────
  const getOverlayClassNames = (): string => {
    const classes = ["recording-overlay"];
    if (isVisible) classes.push("fade-in");
    if (isRouter) classes.push("routing-mode");
    if (flipPill) classes.push("overlay-position-bottom");
    if ((micDeadWarning || lowAudioWarning) && state === "recording")
      classes.push("mic-dead-overlay");
    if (state === "usb-cycling") classes.push("usb-cycling-overlay");
    if (isEditing && state === "confirming") classes.push("editing-overlay");
    return classes.join(" ");
  };

  // ─── Render ────────────────────────────────────────────────────────────
  // Upstream 16caad7a: render nothing while hidden. The backend hides the
  // NSPanel via orderOut when Idle, but the WebView kept its DOM (and CSS
  // animations) alive underneath; rendering null while hidden avoids stale
  // painted content resurfacing after monitor/DPI changes. All hooks above
  // still run (listeners stay registered), only the DOM output is dropped.
  // Router results still display: isVisible already includes the
  // routerResult fallback for the FinishGuard race.
  if (!isVisible) return null;

  return (
    <>
      {showPill && (
        <div
          dir={direction}
          className={getOverlayClassNames()}
          style={{ "--overlay-scale": overlayScale } as React.CSSProperties}
        >
          <div className="overlay-left">{getIcon()}</div>

          <div className="overlay-middle">
            {/* Timeout warning banner — replaces visualizer when active */}
            {backendState.appState.state === "Recording" &&
              timeoutWarningActive && (
                <RecordingTimeoutWarning
                  active={timeoutWarningActive}
                  secondsRemaining={timeoutWarningSeconds}
                  kind={timeoutWarningKind}
                  onExtend={handleExtendRecording}
                />
              )}
            {/* Mic dead or low audio warning - only show during recording */}
            {!timeoutWarningActive &&
              backendState.appState.state === "Recording" && (
                <MicDeadWarning
                  micDeadWarning={micDeadWarning}
                  lowAudioWarning={lowAudioWarning}
                />
              )}
            {/* Only show warning or visualizer, not both */}
            {!timeoutWarningActive &&
              (!(micDeadWarning || lowAudioWarning) ||
                backendState.appState.state !== "Recording") &&
              backendState.appState.state === "Recording" && (
                <VisualizerBars levels={levels} isRouter={isRouter} />
              )}
            {/* Processing state: "Writing..."/"Pasting..." for the write-for-me
                fast path, "Filing..." for router, "Loading model..."/
                "Processing..." for normal. Post-stop, any in-flight load IS
                the wait (upstream 20a6685e), so switch the label immediately. */}
            {state === "processing" && (
              <div
                className={`transcribing-text${isRouter ? " routing-text" : ""}`}
              >
                {writeForMePhase === "generating"
                  ? t("overlay.writeGenerating")
                  : writeForMePhase === "pasting"
                    ? t("overlay.writePasting", {
                        seconds: Math.max(
                          1,
                          Math.ceil(writeForMeMsRemaining / 1000),
                        ),
                      })
                    : isRouter
                      ? t("overlay.filing")
                      : modelLoading
                        ? t("overlay.loadingModel")
                        : t("overlay.processing")}
              </div>
            )}
            {state === "usb-cycling" && (
              <USBCyclingProgress
                usbCycleStage={usbCycleStage}
                usbCyclingElapsed={usbCyclingElapsed}
              />
            )}
            {/* Confirming state */}
            {state === "confirming" && !routerResultActive && (
              <div className="confirming-text">
                {isEditing
                  ? t("overlay.editing", "Edit text:")
                  : t("overlay.confirming", "Sending in")}
                {!isEditing && countdown > 0 && (
                  <span className="countdown-timer">
                    {`${Math.ceil(countdown / 1000)}s`}
                  </span>
                )}
              </div>
            )}
          </div>

          <div className="overlay-right">
            {backendState.appState.state === "Recording" && (
              <div
                className="cancel-button"
                onClick={handleCancel}
                role="button"
                aria-label={t("tray.cancel")}
              >
                <CancelIcon
                  width={33}
                  height={33}
                  color={isRouter ? "#3b82f6" : undefined}
                />
              </div>
            )}
          </div>
        </div>
      )}

      {/* Live captions — decoupled from mic warnings: captions and mic warnings
          are independent concerns. The MicDeadWarning component is already
          rendered separately above, so removing these gates here does NOT
          suppress the mic warning. Previously, lowAudioWarning (triggered
          during 2+ second speech pauses) would kill captions even though
          transcription was still producing text.
          Hide when router result is showing — the handler cards replace them.
          Upstream 417dc6ac: while recording with no text yet, a slow model
          load (>2s) opens the panel with a "Loading model..." notice, so
          speech that isn't transcribing yet doesn't look ignored. Warm loads
          never flash it. Both branches share one LiveCaptionsBox type in the
          same tree position, so React reuses the DOM node across the
          notice→text swap and captionBoxRef (observed by useCaptionPanelGrow)
          stays attached — the notice site therefore carries the ref too. */}
      {isVisible &&
        backendState.appState.state === "Recording" &&
        liveCaptionsEnabled &&
        !routerResultActive &&
        (streamingText?.trim() ? (
          <LiveCaptionsBox
            ref={captionBoxRef}
            text={streamingText}
            segments={captionSegments}
            direction={direction}
            overlayScale={overlayScale}
            isRouter={isRouter}
            streaming={streaming}
            flipForBottom={bottomCaptions}
          />
        ) : (
          modelLoadSlow && (
            <LiveCaptionsBox
              ref={captionBoxRef}
              notice={t("overlay.loadingModel")}
              direction={direction}
              overlayScale={overlayScale}
              isRouter={isRouter}
              flipForBottom={bottomCaptions}
            />
          )
        ))}

      {/* Router result display / transcription preview */}
      {isRouter &&
        (routerResultActive ||
          (transcriptionPreview && state === "confirming")) && (
          <RouterResultDisplay
            routerResult={routerResult}
            isEditing={isEditing}
            isFadingOut={isFadingOut}
            transcriptionPreview={transcriptionPreview}
            editedText={editedText}
            countdown={countdown}
            direction={direction}
            overlayScale={overlayScale}
            textareaRef={textareaRef}
            onTranscriptionClick={handleTranscriptionClick}
            onSendEdited={handleSendEdited}
            onCancelEdit={handleCancelEdit}
            onEditedTextChange={handleEditedTextChange}
          />
        )}
    </>
  );
};

export default RecordingOverlay;
