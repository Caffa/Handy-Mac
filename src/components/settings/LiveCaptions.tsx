import React, { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { listen } from "@tauri-apps/api/event";
import { ToggleSwitch } from "../ui/ToggleSwitch";
import { SettingContainer } from "../ui/SettingContainer";
import { Dropdown } from "../ui/Dropdown";
import type { DropdownOption } from "../ui/Dropdown";
import { useSettings } from "../../hooks/useSettings";
import { useModelStore } from "../../stores/modelStore";
import { commands } from "@/bindings";
import type { ModelInfo } from "@/bindings";
import {
  nonStreamingModelLabel,
  storedModelDisplay,
} from "./liveCaptionsModelDisplay";

interface LiveCaptionsProps {
  descriptionMode?: "inline" | "tooltip";
  grouped?: boolean;
}

const MOONSHINE_SMALL_DEFAULT_ID =
  "handy-computer/moonshine-streaming-small-gguf/moonshine-streaming-small-Q8_0.gguf";

export const LiveCaptions: React.FC<LiveCaptionsProps> = React.memo(
  ({ descriptionMode = "tooltip", grouped = false }) => {
    const { t } = useTranslation();
    const { getSetting, updateSetting, isUpdating, refreshSettings } =
      useSettings();
    const enabled = getSetting("live_captions_enabled") ?? false;
    const currentModelId = getSetting("live_captions_model") as
      | string
      | undefined;

    const [models, setModels] = useState<ModelInfo[]>([]);
    const [loadingModels, setLoadingModels] = useState(true);
    const [modelError, setModelError] = useState<string | null>(null);

    // Fetch streaming-capable models on mount
    useEffect(() => {
      let mounted = true;
      const fetchModels = async () => {
        try {
          const result = await commands.getAvailableModels();
          if (result.status === "ok" && mounted) {
            // Filter to streaming models only
            const streamingModels = result.data.filter(
              (m) => m.supports_streaming === true,
            );
            // Sort: downloaded first, then by size ascending
            streamingModels.sort((a, b) => {
              if (a.is_downloaded && !b.is_downloaded) return -1;
              if (!a.is_downloaded && b.is_downloaded) return 1;
              return a.size_mb - b.size_mb;
            });
            setModels(streamingModels);
          } else if (mounted && result.status === "error") {
            setModelError(result.error || "Failed to load models");
          }
        } catch (err) {
          if (mounted) {
            setModelError(String(err));
          }
        } finally {
          if (mounted) {
            setLoadingModels(false);
          }
        }
      };
      fetchModels();
      // A model selected here can be auto-downloaded (see the sherpa
      // live-captions load path), so re-fetch when any download completes to
      // drop its stale "(not downloaded)" label.
      const unlistenDownloadComplete = listen<string>(
        "model-download-complete",
        () => {
          if (mounted) {
            void fetchModels();
          }
        },
      );
      return () => {
        mounted = false;
        unlistenDownloadComplete.then((unlisten) => unlisten());
      };
    }, []);

    const handleToggleChange = (checked: boolean) => {
      console.log(
        "[Live Captions] User toggled live captions in settings:",
        checked,
      );
      updateSetting("live_captions_enabled", checked);
    };

    const handleModelChange = async (modelId: string) => {
      const { toast } = await import("sonner");
      try {
        const result = await commands.changeLiveCaptionsModelSetting(modelId);
        if (result.status === "ok") {
          // Refresh settings to update local state
          await refreshSettings();
        } else {
          toast.error(t("errors.settingsLoadFailed"), {
            description: result.error,
          });
        }
      } catch (err) {
        toast.error(t("errors.settingsLoadFailed"), {
          description: String(err),
        });
      }
    };

    // Build dropdown options: "Same as main transcription model" first, then
    // streaming models, then — if the stored model id is not streaming-
    // capable — the stored id itself, explicitly marked, so the dropdown
    // reflects reality instead of silently swapping in a default.
    const streamingIds = models.map((m) => m.id);
    const listResolved = !loadingModels && modelError === null;
    const storedDisplay = storedModelDisplay(
      currentModelId,
      streamingIds,
      listResolved,
    );
    const nonStreamingOption: DropdownOption | null =
      storedDisplay.kind === "non-streaming"
        ? {
            value: storedDisplay.modelId,
            label: nonStreamingModelLabel(storedDisplay.modelId, t),
            tooltip: t(
              "settings.advanced.liveCaptions.nonStreamingModelDescription",
            ),
          }
        : null;

    const modelOptions: DropdownOption[] = [
      {
        value: "",
        label: t("settings.advanced.liveCaptions.modelUseMainModel"),
        tooltip: t(
          "settings.advanced.liveCaptions.modelUseMainModelDescription",
        ),
      },
      ...models.map((m) => {
        let label = `${m.name} (${m.size_mb} MB)`;
        if (!m.is_downloaded) {
          label += ` ${t("settings.advanced.liveCaptions.notDownloaded")}`;
        }
        if (m.is_downloading) {
          label += ` ${t("settings.advanced.liveCaptions.downloading")}`;
        }
        return {
          value: m.id,
          label,
          tooltip: m.description,
        };
      }),
      ...(nonStreamingOption ? [nonStreamingOption] : []),
    ];

    // Determine selected value:
    // - "" (empty) → "Same as main transcription model" option
    // - known streaming id or honest non-streaming entry → that option
    // - unresolved (list still loading / failed) → Moonshine default placeholder
    const selectedValue =
      storedDisplay.kind === "main-model"
        ? ""
        : storedDisplay.kind === "unresolved"
          ? MOONSHINE_SMALL_DEFAULT_ID
          : storedDisplay.modelId;

    const isModelUpdating = isUpdating("live_captions_model");

    // The backend auto-downloads bundle (sherpa) models on selection; the
    // download-progress events surface in the model store per model id.
    const selectedModelDownloading = useModelStore((state) =>
      currentModelId ? Boolean(state.downloadProgress[currentModelId]) : false,
    );

    return (
      <div className="space-y-2">
        <ToggleSwitch
          checked={enabled}
          onChange={handleToggleChange}
          isUpdating={isUpdating("live_captions_enabled")}
          label={t("settings.advanced.liveCaptions.label")}
          description={t("settings.advanced.liveCaptions.description")}
          descriptionMode={descriptionMode}
          grouped={grouped}
        />
        {enabled && (
          <>
            <SettingContainer
              title={t("settings.advanced.liveCaptions.modelLabel")}
              description={t("settings.advanced.liveCaptions.modelDescription")}
              descriptionMode={descriptionMode}
              grouped={grouped}
              layout="horizontal"
            >
              {loadingModels ? (
                <span className="text-sm text-mid-gray">
                  {t("common.loading")}
                </span>
              ) : modelError ? (
                <span className="text-sm text-red-500">{modelError}</span>
              ) : modelOptions.length === 0 ? (
                <span className="text-sm text-mid-gray">
                  {t("settings.advanced.liveCaptions.noStreamingModels")}
                </span>
              ) : (
                <Dropdown
                  options={modelOptions}
                  selectedValue={selectedValue}
                  onSelect={handleModelChange}
                  disabled={isModelUpdating}
                  placeholder={t(
                    "settings.advanced.liveCaptions.modelPlaceholder",
                  )}
                />
              )}
            </SettingContainer>
            {/* Only meaningful with a dedicated live model: "Same as main"
                has no dedicated stream to finalize. */}
            {selectedValue !== "" && (
              <ToggleSwitch
                checked={getSetting("live_captions_as_transcription") ?? false}
                onChange={(value) =>
                  updateSetting("live_captions_as_transcription", value)
                }
                isUpdating={isUpdating("live_captions_as_transcription")}
                label={t("settings.advanced.liveCaptions.asTranscriptionLabel")}
                description={t(
                  "settings.advanced.liveCaptions.asTranscriptionDescription",
                )}
                descriptionMode={descriptionMode}
                grouped={grouped}
              />
            )}
          </>
        )}
        {enabled && selectedModelDownloading && (
          <span className="text-xs text-mid-gray">
            {t("settings.advanced.liveCaptions.downloadingModel")}
          </span>
        )}
      </div>
    );
  },
);
