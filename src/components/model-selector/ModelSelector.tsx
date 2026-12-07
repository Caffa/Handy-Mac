import React, { useMemo, useState, useRef, useEffect } from "react";
import { useTranslation } from "react-i18next";
import { listen } from "@tauri-apps/api/event";
import { commands } from "@/bindings";
import { getTranslatedModelName } from "../../lib/utils/modelTranslation";
import { useModelStore } from "../../stores/modelStore";
import {
  areModelsLocked,
  useModelsLocked,
} from "../../stores/transcriptionJobsStore";
import ModelStatusButton from "./ModelStatusButton";
import ModelDropdown from "./ModelDropdown";
import DownloadProgressDisplay from "./DownloadProgressDisplay";
import { ModelVadSelector } from "./ModelVadSelector";

import { ModelStateEvent } from "@/lib/types/events";

type ModelStatus =
  | "ready"
  | "loading"
  | "downloading"
  | "verifying"
  | "error"
  | "unloaded"
  | "none";

// Resolves when an already-in-flight download of `modelId` finishes. The
// store's downloadModel() only returns a promise for downloads it starts
// itself, so transfers begun elsewhere (Models tab, an earlier pick) are
// awaited via the existing lifecycle events. Resolves true when the transfer
// completed, false on failure or cancellation.
const waitForModelDownload = (modelId: string): Promise<boolean> => {
  return new Promise((resolve) => {
    let settled = false;
    const settle = (ok: boolean) => {
      if (settled) return;
      settled = true;
      void unlisten.then((fns) => fns.forEach((fn) => fn()));
      resolve(ok);
    };
    const unlisten = Promise.all([
      listen<string>("model-download-complete", (event) => {
        if (event.payload === modelId) settle(true);
      }),
      listen<{ model_id: string; error: string }>(
        "model-download-failed",
        (event) => {
          if (event.payload.model_id === modelId) settle(false);
        },
      ),
      listen<string>("model-download-cancelled", (event) => {
        if (event.payload === modelId) settle(false);
      }),
    ]);
    // The transfer may finish between the caller's isModelDownloading()
    // check and the listener registration above — re-check the store so the
    // waiter cannot hang. Proceeding is safe: selectModel() fails
    // gracefully if the model still is not usable.
    void unlisten.then(() => {
      if (!useModelStore.getState().isModelDownloading(modelId)) {
        settle(true);
      }
    });
  });
};

interface ModelSelectorProps {
  onError?: (error: string) => void;
}

const ModelSelector: React.FC<ModelSelectorProps> = ({ onError }) => {
  const { t } = useTranslation();
  const {
    models,
    currentModel,
    downloadProgress,
    downloadStats,
    verifyingModels,
    selectModel,
    downloadModel,
  } = useModelStore();
  const modelsLocked = useModelsLocked();

  const [modelStatus, setModelStatus] = useState<ModelStatus>("unloaded");
  const [modelError, setModelError] = useState<string | null>(null);
  const [showModelDropdown, setShowModelDropdown] = useState(false);
  // Track pending model switch for optimistic display
  const [pendingModelId, setPendingModelId] = useState<string | null>(null);
  // Track when the current model load started for elapsed time display
  const [loadingStartTime, setLoadingStartTime] = useState<number | null>(null);
  const [elapsedTime, setElapsedTime] = useState<number>(0);

  const dropdownRef = useRef<HTMLDivElement>(null);
  // Latest model the user picked in the dropdown. An earlier pick's
  // download-then-select must never override a newer choice made while the
  // download ran — the last choice wins.
  const latestSelectionRef = useRef<string | null>(null);

  // Update elapsed time display every second while a model is loading
  useEffect(() => {
    if (loadingStartTime && modelStatus === "loading") {
      const interval = setInterval(() => {
        setElapsedTime(Math.floor((Date.now() - loadingStartTime) / 1000));
      }, 1000);
      return () => clearInterval(interval);
    } else {
      setElapsedTime(0);
    }
  }, [loadingStartTime, modelStatus]);

  const displayModelId = pendingModelId || currentModel;

  // Check model status when currentModel changes
  useEffect(() => {
    const checkStatus = async () => {
      if (currentModel) {
        try {
          const statusResult = await commands.getTranscriptionModelStatus();
          if (statusResult.status === "ok") {
            setModelStatus(
              statusResult.data === currentModel ? "ready" : "unloaded",
            );
          }
        } catch {
          setModelStatus("error");
          setModelError("Failed to check model status");
        }
      } else {
        setModelStatus("none");
      }
    };
    checkStatus();
  }, [currentModel]);

  useEffect(() => {
    // Listen for model loading lifecycle events
    const modelStateUnlisten = listen<ModelStateEvent>(
      "model-state-changed",
      (event) => {
        const { event_type, error } = event.payload;
        switch (event_type) {
          case "loading_started":
            setModelStatus("loading");
            setModelError(null);
            setLoadingStartTime(Date.now());
            break;
          case "loading_queued":
            // Another load is in progress, this one is queued.
            setModelStatus("loading");
            setModelError(null);
            // Keep pendingModelId set so UI shows the queued model.
            // Don't reset the timer so the queued display continues
            // counting elapsed time.
            break;
          case "loading_completed":
            setModelStatus("ready");
            setModelError(null);
            setPendingModelId(null);
            setLoadingStartTime(null);
            break;
          case "loading_failed":
            setModelStatus("error");
            setModelError(error || "Failed to load model");
            setPendingModelId(null);
            setLoadingStartTime(null);
            break;
          case "unloaded":
            setModelStatus("unloaded");
            setModelError(null);
            break;
        }
      },
    );

    // Auto-select model when download completes, but only if the user hasn't
    // deliberately chosen a different model. During onboarding there's no
    // current model yet, so auto-select is appropriate. If the user is
    // already using a model they chose, don't override their choice.
    const downloadCompleteUnlisten = listen<string>(
      "model-download-complete",
      (event) => {
        const modelId = event.payload;
        setTimeout(async () => {
          try {
            const isRecording = await commands.isRecording();
            // A file job holds the current model until it's done.
            if (!isRecording && !areModelsLocked()) {
              const current = useModelStore.getState().currentModel;
              // Only auto-switch if no model is currently active (onboarding)
              // or if the downloaded model IS the current model (re-download).
              // Don't override a deliberate user choice.
              if (!current || current === modelId) {
                setPendingModelId(modelId);
                setModelError(null);
                setShowModelDropdown(false);
                const success = await selectModel(modelId);
                if (!success) {
                  setPendingModelId(null);
                }
              }
            }
          } catch {
            // Ignore errors in auto-select
          }
        }, 500);
      },
    );

    // Click outside to close dropdown
    const handleClickOutside = (event: MouseEvent) => {
      if (
        dropdownRef.current &&
        !dropdownRef.current.contains(event.target as Node)
      ) {
        setShowModelDropdown(false);
      }
    };

    document.addEventListener("mousedown", handleClickOutside);

    return () => {
      document.removeEventListener("mousedown", handleClickOutside);
      modelStateUnlisten.then((fn) => fn());
      downloadCompleteUnlisten.then((fn) => fn());
    };
  }, [selectModel]);

  const handleModelSelect = async (modelId: string) => {
    latestSelectionRef.current = modelId;
    setPendingModelId(modelId);
    setModelError(null);
    setShowModelDropdown(false);

    const model = models.find((m) => m.id === modelId);

    // Undownloaded models: the backend rejects setActiveModel until the
    // files exist ("Model not downloaded"), so fetch first, then select —
    // the pick-to-download flow the Live Captions dropdown uses.
    if (model && !model.is_downloaded) {
      // A transfer for this model is already running (Models tab or an
      // earlier pick) — never start a duplicate download, wait for it.
      const downloadOk = useModelStore.getState().isModelDownloading(modelId)
        ? await waitForModelDownload(modelId)
        : await downloadModel(modelId);
      // A newer selection supersedes this one while the download ran.
      if (latestSelectionRef.current !== modelId) return;
      if (!downloadOk) {
        // Failure reasons surface via the central model-download-failed
        // toast in modelStore — just reset the pending display here.
        setPendingModelId(null);
        return;
      }
    }

    const success = await selectModel(modelId);
    if (!success) {
      setPendingModelId(null);
      setModelStatus("error");
      setModelError("Failed to switch model");
      onError?.("Failed to switch model");
    }
  };

  const getModelDisplayText = (): string => {
    const verifyingKeys = Object.keys(verifyingModels);
    if (verifyingKeys.length > 0) {
      if (verifyingKeys.length === 1) {
        const modelId = verifyingKeys[0];
        const model = models.find((m) => m.id === modelId);
        const modelName = model
          ? getTranslatedModelName(model, t)
          : t("modelSelector.verifyingGeneric").replace("...", "");
        return t("modelSelector.verifying", { modelName });
      } else {
        return t("modelSelector.verifyingGeneric");
      }
    }

    const progressValues = Object.values(downloadProgress);
    if (progressValues.length > 0) {
      if (progressValues.length === 1) {
        const progress = progressValues[0];
        const percentage = Math.max(
          0,
          Math.min(100, Math.round(progress.percentage)),
        );
        return t("modelSelector.downloading", { percentage });
      } else {
        return t("modelSelector.downloadingMultiple", {
          count: progressValues.length,
        });
      }
    }

    const currentModelInfo = models.find((m) => m.id === displayModelId);

    switch (modelStatus) {
      case "ready":
        return currentModelInfo
          ? getTranslatedModelName(currentModelInfo, t)
          : t("modelSelector.modelReady");
      case "loading": {
        const timeStr = elapsedTime > 0 ? ` (${elapsedTime}s)` : "";
        const baseText = currentModelInfo
          ? t("modelSelector.loading", {
              modelName: getTranslatedModelName(currentModelInfo, t),
            })
          : t("modelSelector.loadingGeneric");

        if (pendingModelId && pendingModelId !== displayModelId) {
          const pendingModel = models.find((m) => m.id === pendingModelId);
          const pendingName = pendingModel
            ? getTranslatedModelName(pendingModel, t)
            : t("modelSelector.loadingAnotherModel");
          return t("modelSelector.loadingWithQueued", {
            baseText: `${baseText}${timeStr}`,
            pendingModelName: pendingName,
          });
        }
        return baseText + timeStr;
      }
      case "error":
        return modelError || t("modelSelector.modelError");
      case "unloaded":
        return currentModelInfo
          ? getTranslatedModelName(currentModelInfo, t)
          : t("modelSelector.modelUnloaded");
      case "none":
        return t("modelSelector.noModelDownloadRequired");
      default:
        return currentModelInfo
          ? getTranslatedModelName(currentModelInfo, t)
          : t("modelSelector.modelUnloaded");
    }
  };

  // Derive display status from model status + store state
  const getDisplayStatus = (): ModelStatus => {
    if (Object.keys(verifyingModels).length > 0) return "verifying";
    if (Object.keys(downloadProgress).length > 0) return "downloading";
    return modelStatus;
  };

  const currentModelInfo = models.find((m) => m.id === displayModelId);
  const showVadSelector =
    currentModelInfo?.is_downloaded === true &&
    currentModelInfo.is_downloading === false;

  return (
    <>
      <div className="flex items-center gap-3">
        {/* Model Status and Switcher */}
        <div className="relative" ref={dropdownRef}>
          <ModelStatusButton
            status={getDisplayStatus()}
            displayText={getModelDisplayText()}
            isDropdownOpen={showModelDropdown}
            busy={modelsLocked}
            onClick={() => setShowModelDropdown(!showModelDropdown)}
          />

          {/* Model Dropdown */}
          {showModelDropdown && (
            <ModelDropdown
              models={models}
              currentModelId={displayModelId}
              locked={modelsLocked}
              onModelSelect={handleModelSelect}
            />
          )}
        </div>

        {/* Per-model VAD sensitivity */}
        {showVadSelector && currentModelInfo && (
          <ModelVadSelector model={currentModelInfo} compact />
        )}
      </div>

      {/* Download Progress Bar for Models */}
      <DownloadProgressDisplay
        downloadProgress={downloadProgress}
        downloadStats={downloadStats}
      />
    </>
  );
};

export default ModelSelector;
