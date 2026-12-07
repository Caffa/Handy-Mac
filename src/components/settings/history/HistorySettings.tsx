import React, {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { convertFileSrc } from "@tauri-apps/api/core";
import { save } from "@tauri-apps/plugin-dialog";
import { readFile } from "@tauri-apps/plugin-fs";
import {
  Check,
  Copy,
  Download,
  FileAudio,
  FilePlus,
  FolderOpen,
  RotateCcw,
  Star,
  Trash2,
  Search,
  X,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import {
  commands,
  events,
  type HistoryEntry,
  type HistoryUpdate,
} from "@/bindings";
import { useOsType } from "@/hooks/useOsType";
import {
  useTranscriptionJobsStore,
  type ActiveJobStatus,
} from "@/stores/transcriptionJobsStore";
import { formatDateTime } from "@/utils/dateFormat";
import { AudioPlayer } from "../../ui/AudioPlayer";
import Badge from "../../ui/Badge";
import { Button } from "../../ui/Button";
import { Input } from "../../ui/Input";
import { RetryQueue } from "./RetryQueue";
import { copyToClipboard } from "./clipboard";
import {
  pickAndTranscribeFiles,
  useFileReadsStore,
  type FileRead,
} from "./transcribeFiles";

const IconButton: React.FC<{
  onClick: () => void;
  title: string;
  disabled?: boolean;
  active?: boolean;
  children: React.ReactNode;
}> = ({ onClick, title, disabled, active, children }) => (
  <button
    onClick={onClick}
    disabled={disabled}
    className={`p-1.5 rounded-md flex items-center justify-center transition-colors cursor-pointer disabled:cursor-not-allowed disabled:text-text/20 ${
      active
        ? "text-logo-primary hover:text-logo-primary/80"
        : "text-text/50 hover:text-logo-primary"
    }`}
    title={title}
  >
    {children}
  </button>
);

const PAGE_SIZE = 30;

// Long text folds to this many lines until "Show more".
const FOLDED_LINES = 4;

// The pulse of an entry's text while it's being transcribed.
const TRANSCRIBE_PULSE = {
  animation: "transcribe-pulse 3s ease-in-out infinite",
};

const TranscribePulseKeyframes: React.FC = () => (
  <style>{`
    @keyframes transcribe-pulse {
      0%, 100% { color: color-mix(in srgb, var(--color-text) 40%, transparent); }
      50% { color: color-mix(in srgb, var(--color-text) 90%, transparent); }
    }
  `}</style>
);

// A dropped or picked file while its audio is read, before it's an entry.
const FileReadRow: React.FC<{ read: FileRead }> = ({ read }) => {
  const { t } = useTranslation();
  return (
    <div className="px-4 py-2 pb-5 flex flex-col gap-3">
      <span
        className="flex items-center gap-1 min-w-0 h-7 text-sm text-text/40"
        title={read.name}
      >
        <FileAudio width={14} height={14} className="shrink-0" />
        <span className="truncate">{read.name}</span>
      </span>
      <p className="italic text-sm w-full" style={TRANSCRIBE_PULSE}>
        <TranscribePulseKeyframes />
        {t("settings.history.readingFile")}
      </p>
    </div>
  );
};

// Safe JSON parse for routing_result
const parseRoutingResult = (
  json: string | null,
): Array<{
  status: string;
  handler: string;
  classification: string;
  file_path: string | null;
}> | null => {
  if (!json) return null;
  try {
    const parsed = JSON.parse(json);
    return Array.isArray(parsed) ? parsed : null;
  } catch (e) {
    console.error("Failed to parse routing_result:", json, e);
    return null;
  }
};

interface HeaderButtonProps {
  onClick: () => void;
  label: string;
  icon: React.ComponentType<{ className?: string }>;
}

const HeaderButton: React.FC<HeaderButtonProps> = ({
  onClick,
  label,
  icon: Icon,
}) => (
  <Button
    onClick={onClick}
    variant="secondary"
    size="sm"
    className="flex items-center gap-2"
    title={label}
  >
    <Icon className="w-4 h-4" />
    <span>{label}</span>
  </Button>
);

export const HistorySettings: React.FC = () => {
  const { t } = useTranslation();
  const jobs = useTranscriptionJobsStore((state) => state.jobs);
  const reads = useFileReadsStore((state) => state.reads);
  const [entries, setEntries] = useState<HistoryEntry[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [hasMore, setHasMore] = useState(true);
  const [searchQuery, setSearchQuery] = useState("");
  const sentinelRef = useRef<HTMLDivElement>(null);
  const entriesRef = useRef<HistoryEntry[]>([]);
  const loadingRef = useRef(false);
  const abortControllerRef = useRef<AbortController | null>(null);

  // Keep ref in sync for use in IntersectionObserver callback
  useEffect(() => {
    entriesRef.current = entries;
  }, [entries]);

  const loadPage = useCallback(async (cursor?: number) => {
    const isFirstPage = cursor === undefined;
    if (!isFirstPage && loadingRef.current) return;

    // Abort previous load if this is a new first-page load
    if (isFirstPage && abortControllerRef.current) {
      abortControllerRef.current.abort();
    }
    abortControllerRef.current = new AbortController();
    const abortController = abortControllerRef.current;

    loadingRef.current = true;

    if (isFirstPage) {
      setLoading(true);
      setError(null); // Clear previous errors
    }

    try {
      const result = await commands.getHistoryEntries(
        cursor ?? null,
        PAGE_SIZE,
      );

      // Check if aborted
      if (abortController.signal.aborted) return;

      if (result.status === "ok") {
        const { entries: newEntries, has_more } = result.data;
        setEntries((prev) =>
          isFirstPage ? newEntries : [...prev, ...newEntries],
        );
        setHasMore(has_more);
      } else {
        // Show error message instead of silent empty state
        const errorMsg = result.error || "Failed to load history";
        console.error("History load error:", errorMsg);
        if (isFirstPage) {
          setError(errorMsg);
        }
      }
    } catch (error) {
      if (!abortController.signal.aborted) {
        console.error("Failed to load history entries:", error);
        if (isFirstPage) {
          setError(error instanceof Error ? error.message : String(error));
        }
      }
    } finally {
      if (!abortController.signal.aborted) {
        setLoading(false);
        loadingRef.current = false;
      }
    }
  }, []);

  // Filter entries by search query
  const filteredEntries = useMemo(() => {
    if (!searchQuery.trim()) return entries;
    const query = searchQuery.toLowerCase();
    return entries.filter((entry) =>
      entry.transcription_text.toLowerCase().includes(query) ||
      (entry.delivered_text ?? "").toLowerCase().includes(query),
    );
  }, [entries, searchQuery]);

  // Initial load
  useEffect(() => {
    loadPage();
  }, [loadPage]);

  // Infinite scroll via IntersectionObserver
  useEffect(() => {
    if (loading) return;

    const sentinel = sentinelRef.current;
    if (!sentinel || !hasMore) return;

    const observer = new IntersectionObserver(
      (observerEntries) => {
        const first = observerEntries[0];
        if (first.isIntersecting) {
          const lastEntry = entriesRef.current[entriesRef.current.length - 1];
          if (lastEntry) {
            loadPage(lastEntry.id);
          }
        }
      },
      { threshold: 0 },
    );

    observer.observe(sentinel);
    return () => observer.disconnect();
  }, [loading, hasMore, loadPage]);

  // Listen for new entries added from the transcription pipeline
  useEffect(() => {
    const unlisten = events.historyUpdate.listen((event) => {
      const payload: HistoryUpdate = event.payload;
      if (payload.action === "added") {
        setEntries((prev) => [payload.entry, ...prev]);
      } else if (payload.action === "updated") {
        setEntries((prev) =>
          prev.map((e) => (e.id === payload.entry.id ? payload.entry : e)),
        );
      }
      // "deleted" and "toggled" are handled by optimistic updates only,
      // so we intentionally ignore them here to avoid double-mutation.
    });

    return () => {
      unlisten.then((fn) => fn());
    };
  }, []);

  const toggleSaved = async (id: number) => {
    // Optimistic update
    setEntries((prev) =>
      prev.map((e) => (e.id === id ? { ...e, saved: !e.saved } : e)),
    );
    try {
      const result = await commands.toggleHistoryEntrySaved(id);
      if (result.status !== "ok") {
        // Revert on failure
        setEntries((prev) =>
          prev.map((e) => (e.id === id ? { ...e, saved: !e.saved } : e)),
        );
      }
    } catch (error) {
      console.error("Failed to toggle saved status:", error);
      // Revert on failure
      setEntries((prev) =>
        prev.map((e) => (e.id === id ? { ...e, saved: !e.saved } : e)),
      );
    }
  };

  const deleteAudioEntry = async (id: number) => {
    // Optimistically remove
    setEntries((prev) => prev.filter((e) => e.id !== id));
    try {
      const result = await commands.deleteHistoryEntry(id);
      if (result.status !== "ok") {
        throw new Error(String(result.error));
      }
    } catch (error) {
      console.error("Failed to delete entry:", error);
      loadPage();
      throw error;
    }
  };

  const transcribeFile = async () => {
    try {
      await pickAndTranscribeFiles();
    } catch (error) {
      console.error("Failed to pick a file to transcribe:", error);
      toast.error(t("settings.history.transcribeFailed"));
    }
  };

  const openRecordingsFolder = async () => {
    try {
      const result = await commands.openRecordingsFolder();
      if (result.status !== "ok") {
        throw new Error(String(result.error));
      }
    } catch (error) {
      console.error("Failed to open recordings folder:", error);
    }
  };

  // Update metadata (quality, speech_speed, ground_truth)
  const updateMetadata = async (
    id: number,
    ground_truth?: string,
    quality?: string,
    speech_speed?: string,
  ) => {
    // Optimistic update
    setEntries((prev) =>
      prev.map((e) => {
        if (e.id !== id) return e;
        return {
          ...e,
          ...(ground_truth !== undefined && { ground_truth }),
          ...(quality !== undefined && { quality }),
          ...(speech_speed !== undefined && { speech_speed }),
        };
      }),
    );

    try {
      const result = await commands.updateHistoryEntryMetadata(
        id,
        ground_truth ?? null,
        quality ?? null,
        speech_speed ?? null,
      );
      if (result.status !== "ok") {
        console.error("Failed to update metadata:", result.error);
        // Reload to revert on failure
        loadPage();
      }
    } catch (e) {
      console.error("Failed to update metadata:", e);
      // Reload to revert on failure
      loadPage();
    }
  };

  let content: React.ReactNode;

  if (loading) {
    content = (
      <div className="px-4 py-3 text-center text-text/60">
        {t("settings.history.loading")}
      </div>
    );
  } else if (error) {
    // Show error message instead of silent empty state
    content = (
      <div className="px-4 py-3 text-center">
        <div className="text-red-500 mb-2">
          {t("settings.history.error", "Failed to load history")}
        </div>
        <div className="text-text/60 text-sm mb-3">{error}</div>
        <button
          onClick={() => loadPage()}
          className="px-3 py-1.5 text-sm bg-accent/10 text-accent rounded hover:bg-accent/20 transition-colors"
        >
          {t("settings.history.retry", "Retry")}
        </button>
      </div>
    );
  } else if (entries.length === 0 && reads.length === 0) {
    content = (
      <div className="px-4 py-3 text-center text-text/60">
        {t("settings.history.empty")}
      </div>
    );
  } else if (filteredEntries.length === 0) {
    content = (
      <div className="px-4 py-3 text-center text-text/60">
        {t("settings.history.noResults")}
      </div>
    );
  } else {
    content = (
      <>
        <div className="divide-y divide-mid-gray/20">
          {reads.map((read) => (
            <FileReadRow key={`read-${read.id}`} read={read} />
          ))}
          {filteredEntries.map((entry) => (
            <HistoryEntryComponent
              key={entry.id}
              entry={entry}
              job={jobs[entry.id]}
              onToggleSaved={() => toggleSaved(entry.id)}
              onCopyText={() =>
                copyToClipboard(entry.delivered_text ?? entry.transcription_text)
              }
              deleteAudio={deleteAudioEntry}
              retryTranscription={commands.retryHistoryEntryTranscription}
              cancelTranscription={commands.cancelHistoryEntryTranscription}
              onUpdateMetadata={(gt, q, ss) =>
                updateMetadata(entry.id, gt, q, ss)
              }
            />
          ))}
        </div>
        {/* Sentinel for infinite scroll - only show when not searching */}
        {searchQuery.trim() === "" && <div ref={sentinelRef} className="h-1" />}
      </>
    );
  }

  return (
    <div className="max-w-3xl w-full mx-auto space-y-6">
      {/* Retry Queue - Failed transcriptions */}
      <RetryQueue className="space-y-2" />

      <div className="space-y-2">
        <div className="px-4 flex items-center justify-between">
          <div>
            <h2 className="text-xs font-medium text-mid-gray uppercase tracking-wide">
              {t("settings.history.title")}
            </h2>
          </div>
          <div className="flex items-center gap-2">
            <HeaderButton
              onClick={transcribeFile}
              label={t("settings.history.transcribeFile")}
              icon={FilePlus}
            />
            <HeaderButton
              onClick={openRecordingsFolder}
              label={t("settings.history.openFolder")}
              icon={FolderOpen}
            />
          </div>
        </div>
        {/* Search bar */}
        <div className="px-4">
          <div className="relative">
            <Search className="absolute left-3 top-1/2 -translate-y-1/2 w-4 h-4 text-text/40" />
            <Input
              type="text"
              placeholder={t("settings.history.search")}
              value={searchQuery}
              onChange={(e) => setSearchQuery(e.target.value)}
              className="w-full pl-9"
            />
          </div>
        </div>
        <div className="bg-background border border-mid-gray/20 rounded-lg overflow-visible">
          {content}
        </div>
      </div>
    </div>
  );
};

interface HistoryEntryProps {
  entry: HistoryEntry;
  job?: ActiveJobStatus;
  onToggleSaved: () => void;
  onCopyText: () => Promise<boolean>;
  deleteAudio: (id: number) => Promise<void>;
  retryTranscription: (id: number) => Promise<void>;
  cancelTranscription: (id: number) => Promise<void>;
  onUpdateMetadata: (
    ground_truth?: string,
    quality?: string,
    speech_speed?: string,
  ) => Promise<void>;
}

const HistoryEntryComponent: React.FC<HistoryEntryProps> = ({
  entry,
  job,
  onToggleSaved,
  onCopyText,
  deleteAudio,
  retryTranscription,
  cancelTranscription,
  onUpdateMetadata,
}) => {
  const { t, i18n } = useTranslation();
  const osType = useOsType();
  const [showCopied, setShowCopied] = useState(false);
  // Pressed cancel: a running job stops after its current chunk.
  const [cancelling, setCancelling] = useState(false);
  const [expanded, setExpanded] = useState(false);
  const [overflows, setOverflows] = useState(false);
  const textRef = useRef<HTMLParagraphElement>(null);
  const [editingGroundTruth, setEditingGroundTruth] = useState(false);
  const [groundTruth, setGroundTruth] = useState(
    entry.ground_truth || entry.transcription_text,
  );
  const [audioMode, setAudioMode] = useState<"raw" | "vad">("raw");
  const [audioSrc, setAudioSrc] = useState<string | null>(null);
  const [audioLoading, setAudioLoading] = useState(false);

  // Queued or being transcribed in the background.
  const retrying = job !== undefined;
  useEffect(() => {
    if (!retrying) setCancelling(false);
  }, [retrying]);

  // Delivered text = what was actually pasted (includes voice-insert tokens);
  // falls back to the raw transcription when no tokens were spliced.
  const displayText = entry.delivered_text ?? entry.transcription_text;

  const hasTranscription = displayText.trim().length > 0;
  const folded = hasTranscription && !retrying && !expanded;

  // Offer "Show more" only when the folded text is actually cut off.
  useLayoutEffect(() => {
    const el = textRef.current;
    if (!el || !folded) return;
    const measure = () => setOverflows(el.scrollHeight > el.clientHeight + 1);
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(el);
    return () => observer.disconnect();
  }, [folded, displayText]);

  // Load audio source when audioMode changes
  useEffect(() => {
    let cancelled = false;

    const load = async () => {
      const fileName =
        audioMode === "vad" ? entry.file_name_vad : entry.file_name;
      if (!fileName) {
        setAudioSrc(null);
        return;
      }
      try {
        setAudioLoading(true);
        const result = await commands.getAudioFilePath(fileName);
        if (cancelled) return;
        if (result.status === "ok") {
          if (osType === "linux") {
            const fileData = await readFile(result.data);
            const blob = new Blob([fileData], { type: "audio/wav" });
            setAudioSrc(URL.createObjectURL(blob));
          } else {
            setAudioSrc(convertFileSrc(result.data, "asset"));
          }
        } else {
          setAudioSrc(null);
        }
      } catch (error) {
        if (!cancelled) {
          console.error("Failed to load audio source:", error);
          setAudioSrc(null);
        }
      } finally {
        if (!cancelled) setAudioLoading(false);
      }
    };

    load();

    return () => {
      cancelled = true;
    };
  }, [audioMode, entry.file_name, entry.file_name_vad, osType]);

  const handleCopyText = async () => {
    if (!hasTranscription) {
      return;
    }

    const copied = await onCopyText();
    if (!copied) {
      toast.error(t("settings.history.copyError"));
      return;
    }

    setShowCopied(true);
    setTimeout(() => setShowCopied(false), 2000);
  };

  const handleDeleteEntry = async () => {
    try {
      await deleteAudio(entry.id);
    } catch (error) {
      console.error("Failed to delete entry:", error);
      toast.error(t("settings.history.deleteError"));
    }
  };

  const formattedDate = formatDateTime(String(entry.timestamp), i18n.language);

  // Parse routing result JSON if present (with safe parsing)
  const routingResult = parseRoutingResult(entry.routing_result);

  let progressText = t("settings.history.transcribing");
  if (job?.state === "queued") {
    progressText = t("settings.history.waiting");
  } else if (job?.state === "running" && job.percent > 0) {
    progressText = t("settings.history.transcribingPercent", {
      percent: job.percent,
    });
  }

  return (
    <div className="px-4 py-2 pb-5 flex flex-col gap-3">
      <div className="flex justify-between items-center gap-3">
        <div className="flex items-center gap-2 min-w-0">
          <p className="text-sm font-medium shrink-0">{formattedDate}</p>
          <span className="text-xs text-text/40 font-mono shrink-0">
            #{entry.id}
          </span>
          {entry.source_name && (
            <span
              className="flex items-center gap-1 min-w-0 text-sm text-text/40"
              title={entry.source_name}
            >
              <FileAudio width={14} height={14} className="shrink-0" />
              <span className="truncate">{entry.source_name}</span>
            </span>
          )}
        </div>
        <div className="flex items-center gap-1 shrink-0">
          {/* Routing status tag */}
          {entry.routed && routingResult && (
            <Badge variant="success" className="mr-1">
              {t("settings.history.routed")}
            </Badge>
          )}
          <IconButton
            onClick={handleCopyText}
            disabled={!hasTranscription || retrying}
            title={t("settings.history.copyToClipboard")}
          >
            {showCopied ? (
              <Check width={16} height={16} />
            ) : (
              <Copy width={16} height={16} />
            )}
          </IconButton>
          <IconButton
            onClick={onToggleSaved}
            active={entry.saved}
            title={
              entry.saved
                ? t("settings.history.unsave")
                : t("settings.history.save")
            }
          >
            <Star
              width={16}
              height={16}
              fill={entry.saved ? "currentColor" : "none"}
            />
          </IconButton>
          {retrying ? (
            <IconButton
              onClick={() => {
                setCancelling(true);
                void cancelTranscription(entry.id);
              }}
              disabled={cancelling}
              title={t("settings.history.cancelTranscription")}
            >
              <X width={16} height={16} />
            </IconButton>
          ) : (
            <IconButton
              onClick={() => retryTranscription(entry.id)}
              title={t("settings.history.retranscribe")}
            >
              <RotateCcw width={16} height={16} />
            </IconButton>
          )}
          <IconButton
            onClick={handleDeleteEntry}
            title={t("settings.history.delete")}
          >
            <Trash2 width={16} height={16} />
          </IconButton>
        </div>
      </div>

      {/* Transcription text */}
      <div className="flex flex-col items-start gap-1 pb-2">
        <p
          ref={textRef}
          className={`italic text-sm w-full ${
            retrying
              ? ""
              : hasTranscription
                ? "text-text/90 select-text cursor-text whitespace-pre-wrap break-words"
                : "text-text/40"
          }`}
          style={
            retrying
              ? TRANSCRIBE_PULSE
              : folded
                ? {
                    display: "-webkit-box",
                    WebkitLineClamp: FOLDED_LINES,
                    WebkitBoxOrient: "vertical",
                    overflow: "hidden",
                  }
                : undefined
          }
        >
          {retrying && <TranscribePulseKeyframes />}
          {retrying
            ? progressText
            : hasTranscription
              ? displayText
              : entry.source_name
                ? // Cancelled, interrupted by a quit, or failed.
                  t("settings.history.notTranscribed")
                : t("settings.history.transcriptionFailed")}
        </p>
        {hasTranscription && !retrying && (expanded || overflows) && (
          <button
            type="button"
            onClick={() => setExpanded(!expanded)}
            className="text-xs font-medium text-text/40 hover:text-logo-primary cursor-pointer"
          >
            {expanded
              ? t("settings.history.showLess")
              : t("settings.history.showMore")}
          </button>
        )}
      </div>

      {/* Quality and speed tags for saved entries */}
      {entry.saved && (
        <div className="space-y-2">
          {/* Ground truth editing */}
          {editingGroundTruth ? (
            <div className="space-y-2">
              <textarea
                className="w-full p-2 border border-border rounded bg-surface text-text text-sm"
                value={groundTruth}
                onChange={(e) => setGroundTruth(e.target.value)}
                rows={2}
                placeholder="What did you actually say?"
              />
              <div className="flex gap-2">
                <Button
                  size="sm"
                  onClick={() => {
                    onUpdateMetadata(groundTruth, undefined, undefined);
                    setEditingGroundTruth(false);
                  }}
                >
                  <Check className="w-3 h-3 mr-1" />
                  Save
                </Button>
                <Button
                  size="sm"
                  variant="secondary"
                  onClick={() => {
                    setGroundTruth(
                      entry.ground_truth || entry.transcription_text,
                    );
                    setEditingGroundTruth(false);
                  }}
                >
                  <X className="w-3 h-3 mr-1" />
                  Cancel
                </Button>
              </div>
            </div>
          ) : (
            <div
              className="cursor-pointer"
              onClick={() => setEditingGroundTruth(true)}
            >
              <p className="text-xs text-text/60">
                Ground Truth:{" "}
                <span className="text-text">
                  {entry.ground_truth || "Click to edit"}
                </span>
              </p>
            </div>
          )}

          {/* Quality tags */}
          <div className="flex gap-2 flex-wrap">
            <div className="flex items-center gap-1">
              <span className="text-xs text-text/60">Quality:</span>
              {(["good", "okay", "bad"] as const).map((q) => (
                <button
                  key={q}
                  className={`px-2 py-0.5 rounded text-xs ${
                    entry.quality === q
                      ? "bg-primary text-white"
                      : "bg-surface-secondary text-text/70 hover:text-text"
                  }`}
                  onClick={() => onUpdateMetadata(undefined, q, undefined)}
                >
                  {q.charAt(0).toUpperCase() + q.slice(1)}
                </button>
              ))}
            </div>

            <div className="flex items-center gap-1">
              <span className="text-xs text-text/60">Speed:</span>
              {(["fast", "normal", "slow"] as const).map((s) => (
                <button
                  key={s}
                  className={`px-2 py-0.5 rounded text-xs ${
                    entry.speech_speed === s
                      ? "bg-primary text-white"
                      : "bg-surface-secondary text-text/70 hover:text-text"
                  }`}
                  onClick={() => onUpdateMetadata(undefined, undefined, s)}
                >
                  {s.charAt(0).toUpperCase() + s.slice(1)}
                </button>
              ))}
            </div>
          </div>
        </div>
      )}

      {/* Routing result details */}
      {entry.routed && routingResult && routingResult.length > 0 && (
        <div className="flex flex-wrap gap-1">
          {routingResult.map((result, idx) => (
            <Badge key={idx} variant="secondary" className="text-xs">
              {result.status} {result.handler}
              {result.classification && ` → ${result.classification}`}
            </Badge>
          ))}
        </div>
      )}

      <div className="flex flex-col gap-2">
        <div className="flex items-center gap-2">
          <span className="text-xs text-text/60">
            {t("settings.history.audioSource")}:
          </span>
          <button
            onClick={() => setAudioMode("raw")}
            className={`px-2 py-0.5 rounded text-xs cursor-pointer ${
              audioMode === "raw"
                ? "bg-primary text-white"
                : "bg-surface-secondary text-text/70 hover:text-text"
            }`}
            disabled={audioLoading}
          >
            {t("settings.history.rawAudio")}
          </button>
          <button
            onClick={() => setAudioMode("vad")}
            className={`px-2 py-0.5 rounded text-xs cursor-pointer ${
              audioMode === "vad"
                ? "bg-primary text-white"
                : "bg-surface-secondary text-text/70 hover:text-text"
            }`}
            disabled={audioLoading || !entry.file_name_vad}
            title={
              !entry.file_name_vad
                ? t("settings.history.vadNotAvailable")
                : undefined
            }
          >
            {t("settings.history.vadAudio")}
          </button>
        </div>
        <AudioPlayer src={audioSrc ?? undefined} className="w-full" />
      </div>
    </div>
  );
};
