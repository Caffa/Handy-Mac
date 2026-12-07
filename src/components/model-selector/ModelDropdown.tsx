import React from "react";
import { useTranslation } from "react-i18next";
import type { ModelInfo } from "@/bindings";
import { useModelStore } from "../../stores/modelStore";
import {
  getTranslatedModelName,
  getTranslatedModelDescription,
} from "../../lib/utils/modelTranslation";

interface ModelDropdownProps {
  models: ModelInfo[];
  currentModelId: string;
  // A file is transcribing: show the models, but don't let them be picked.
  locked?: boolean;
  onModelSelect: (modelId: string) => void;
}

const ModelDropdown: React.FC<ModelDropdownProps> = ({
  models,
  currentModelId,
  locked = false,
  onModelSelect,
}) => {
  const { t } = useTranslation();
  const downloadingModels = useModelStore((state) => state.downloadingModels);

  // Undownloaded models are offered too (selecting one downloads it before
  // use, mirroring the Live Captions dropdown), but downloaded ones still
  // sort first. The sort is stable, so each group keeps the catalog order.
  const sortedModels = [...models].sort((a, b) => {
    if (a.is_downloaded && !b.is_downloaded) return -1;
    if (!a.is_downloaded && b.is_downloaded) return 1;
    return 0;
  });

  const handleModelClick = (modelId: string) => {
    if (locked) return;
    onModelSelect(modelId);
  };

  return (
    <div className="absolute bottom-full start-0 mb-2 w-64 max-h-[60vh] overflow-y-auto bg-background border border-mid-gray/20 rounded-lg shadow-lg py-2 z-50">
      {locked && (
        <div className="px-3 pb-2 mb-1 text-xs text-text/60 border-b border-mid-gray/20">
          {t("modelSelector.lockedWhileTranscribing")}
        </div>
      )}
      {sortedModels.length > 0 ? (
        <div>
          {sortedModels.map((model) => {
            const isDownloading =
              model.id in downloadingModels || model.is_downloading;
            return (
              <div
                key={model.id}
                onClick={() => handleModelClick(model.id)}
                onKeyDown={(e) => {
                  if (e.key === "Enter" || e.key === " ") {
                    e.preventDefault();
                    handleModelClick(model.id);
                  }
                }}
                tabIndex={locked ? -1 : 0}
                role="button"
                aria-disabled={locked}
                className={`w-full px-3 py-2 text-start transition-colors focus:outline-none ${
                  locked
                    ? "opacity-50 cursor-not-allowed"
                    : "hover:bg-mid-gray/10 cursor-pointer"
                } ${
                  currentModelId === model.id
                    ? "bg-logo-primary/10 text-logo-primary"
                    : ""
                }`}
              >
                <div className="flex items-center justify-between">
                  <div>
                    <div className="text-sm text-text/80">
                      {getTranslatedModelName(model, t)}
                      {model.is_custom && (
                        <span className="ms-1.5 text-[10px] font-medium text-text/40 uppercase">
                          {t("modelSelector.custom")}
                        </span>
                      )}
                      {!model.is_downloaded && (
                        <span className="ms-1.5 text-[10px] text-text/40">
                          {isDownloading
                            ? t("settings.advanced.liveCaptions.downloading")
                            : t("settings.advanced.liveCaptions.notDownloaded")}
                        </span>
                      )}
                    </div>
                    <div className="text-xs text-text/40 italic pe-4">
                      {getTranslatedModelDescription(model, t)}
                    </div>
                  </div>
                  {currentModelId === model.id && (
                    <div className="text-xs text-logo-primary">
                      {t("modelSelector.active")}
                    </div>
                  )}
                </div>
              </div>
            );
          })}
        </div>
      ) : (
        <div className="px-3 py-2 text-sm text-text/60">
          {t("modelSelector.noModelsAvailable")}
        </div>
      )}
    </div>
  );
};

export default ModelDropdown;
