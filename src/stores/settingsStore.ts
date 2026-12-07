import { create } from "zustand";
import { subscribeWithSelector } from "zustand/middleware";
import { listen } from "@tauri-apps/api/event";
import { toast } from "sonner";
import i18n from "@/i18n";
import type {
  AppSettings as Settings,
  AudioDevice,
  PostProcessApiFormat,
  TranscribeAcceleratorSetting,
  ShortcutActivation,
  ShortcutBinding,
  WordReplacement,
  VadBackend,
} from "@/bindings";
import { commands } from "@/bindings";

interface SettingsStore {
  settings: Settings | null;
  defaultSettings: Settings | null;
  isLoading: boolean;
  error: string | null;
  isUpdating: Record<string, boolean>;
  audioDevices: AudioDevice[];
  outputDevices: AudioDevice[];
  customSounds: { start: boolean; stop: boolean };
  postProcessModelOptions: Record<string, string[]>;

  // Actions
  initialize: () => Promise<void>;
  setModelVadSensitivity: (
    modelId: string,
    sensitivity: string | null,
  ) => Promise<void>;
  loadDefaultSettings: () => Promise<void>;
  updateSetting: <K extends keyof Settings>(
    key: K,
    value: Settings[K],
  ) => Promise<void>;
  resetSetting: (key: keyof Settings) => Promise<void>;
  refreshSettings: () => Promise<void>;
  retryLoadSettings: () => Promise<void>;
  resetToDefaults: () => Promise<void>;
  refreshAudioDevices: () => Promise<void>;
  refreshOutputDevices: () => Promise<void>;
  updateBinding: (id: string, binding: string) => Promise<void>;
  resetBinding: (id: string) => Promise<void>;
  getSetting: <K extends keyof Settings>(key: K) => Settings[K] | undefined;
  isUpdatingKey: (key: string) => boolean;
  playTestSound: (soundType: "start" | "stop") => Promise<void>;
  checkCustomSounds: () => Promise<void>;
  setPostProcessProvider: (providerId: string) => Promise<void>;
  updatePostProcessSetting: (
    settingType: "base_url" | "api_key" | "model",
    providerId: string,
    value: string,
  ) => Promise<void>;
  updatePostProcessBaseUrl: (
    providerId: string,
    baseUrl: string,
  ) => Promise<void>;
  updatePostProcessApiFormat: (
    providerId: string,
    apiFormat: PostProcessApiFormat,
  ) => Promise<void>;
  updatePostProcessApiKey: (
    providerId: string,
    apiKey: string,
  ) => Promise<void>;
  updatePostProcessModel: (providerId: string, model: string) => Promise<void>;
  fetchPostProcessModels: (providerId: string) => Promise<string[]>;
  setPostProcessModelOptions: (providerId: string, models: string[]) => void;

  // Internal state setters
  setSettings: (settings: Settings | null) => void;
  setDefaultSettings: (defaultSettings: Settings | null) => void;
  setLoading: (loading: boolean) => void;
  setError: (error: string | null) => void;
  setUpdating: (key: string, updating: boolean) => void;
  setAudioDevices: (devices: AudioDevice[]) => void;
  setOutputDevices: (devices: AudioDevice[]) => void;
  setCustomSounds: (sounds: { start: boolean; stop: boolean }) => void;

  // Event listener cleanup — prevents listener accumulation if initialize()
  // were called multiple times (useSettings() guards against this, but
  // storing the unlisten function is good practice for long-lived stores).
  _unlistenSettingsEvent?: () => void;
  _unlistenDeviceChangeEvent?: () => void;
  _unlistenShortcutConflictEvent?: () => void;
}

// Note: Default settings are now fetched from Rust via commands.getDefaultSettings()
// This ensures platform-specific defaults (like overlay_position, shortcuts, paste_method) work correctly

const DEFAULT_AUDIO_DEVICE: AudioDevice = {
  index: "default",
  name: "Default",
  is_default: true,
};

const settingUpdaters: {
  [K in keyof Settings]?: (value: Settings[K]) => Promise<unknown>;
} = {
  always_on_microphone: (value) =>
    commands.updateMicrophoneMode(value as boolean),
  audio_feedback: (value) =>
    commands.changeAudioFeedbackSetting(value as boolean),
  audio_feedback_volume: (value) =>
    commands.changeAudioFeedbackVolumeSetting(value as number),
  sound_theme: (value) => commands.changeSoundThemeSetting(value as string),
  start_hidden: (value) => commands.changeStartHiddenSetting(value as boolean),
  autostart_enabled: (value) =>
    commands.changeAutostartSetting(value as boolean),
  update_checks_enabled: (value) =>
    commands.changeUpdateChecksSetting(value as boolean),
  shortcut_activation: (value) =>
    commands.changeShortcutActivationSetting(value as ShortcutActivation),
  hold_threshold_ms: (value) =>
    commands.changeHoldThresholdMsSetting(value as number),
  selected_microphone: (value) =>
    commands.setSelectedMicrophone(
      (value as string) === "Default" || value === null
        ? "default"
        : (value as string),
    ),
  selected_channel: async (value) => {
    const result = await commands.setSelectedChannel(
      (value as number | null | undefined) ?? null,
    );
    if (result.status === "error") {
      throw new Error(result.error);
    }
  },
  clamshell_microphone: (value) =>
    commands.setClamshellMicrophone(
      (value as string) === "Default" ? "default" : (value as string),
    ),
  selected_output_device: (value) =>
    commands.setSelectedOutputDevice(
      (value as string) === "Default" || value === null
        ? "default"
        : (value as string),
    ),
  recording_retention_period: (value) =>
    commands.updateRecordingRetentionPeriod(value as string),
  translate_to_english: (value) =>
    commands.changeTranslateToEnglishSetting(value as boolean),
  convert_us_to_british: (value) =>
    commands.changeConvertUsToBritishSetting(value as boolean),
  convert_number_words_to_digits: (value) =>
    commands.changeConvertNumberWordsToDigitsSetting(value as boolean),
  selected_language: (value) =>
    commands.changeSelectedLanguageSetting(value as string),
  overlay_position: (value) =>
    commands.changeOverlayPositionSetting(value as string),
  overlay_screen_target: (value) =>
    commands.changeOverlayScreenTargetSetting(value as string),
  debug_mode: (value) => commands.changeDebugModeSetting(value as boolean),
  custom_words: (value) => commands.updateCustomWords(value as string[]),
  custom_filler_words: (value) =>
    commands.updateCustomFillerWords(value as string[]),
  filler_word_removal_enabled: (value) =>
    commands.changeFillerWordRemovalEnabledSetting(value as boolean),
  chinese_script: (value) =>
    commands.changeChineseScriptSetting(
      value as import("@/bindings").ChineseScript,
    ),
  advanced_custom_words: (value) =>
    commands.updateAdvancedCustomWords(value as any[]),
  word_replacements: (value) =>
    commands.updateWordReplacements(value as WordReplacement[]),
  word_correction_mode: (value) =>
    commands.changeWordCorrectionMode(
      value as import("@/bindings").WordCorrectionMode,
    ),
  use_advanced_custom_words: (value) =>
    commands.changeUseAdvancedCustomWordsSetting(value as boolean),
  word_correction_threshold: (value) =>
    commands.changeWordCorrectionThresholdSetting(value as number),
  paste_delay_ms: (value) =>
    commands.changePasteDelayMsSetting(value as number),
  delayed_paste_enabled: (value) =>
    commands.changeDelayedPasteEnabledSetting(value as boolean),
  paste_method: (value) => commands.changePasteMethodSetting(value as string),
  typing_tool: (value) => commands.changeTypingToolSetting(value as string),
  external_script_path: (value) =>
    commands.changeExternalScriptPathSetting(value as string | null),
  clipboard_handling: (value) =>
    commands.changeClipboardHandlingSetting(value as string),
  auto_submit: (value) => commands.changeAutoSubmitSetting(value as boolean),
  auto_submit_key: (value) =>
    commands.changeAutoSubmitKeySetting(value as string),
  history_limit: (value) => commands.updateHistoryLimit(value as number),
  post_process_enabled: (value) =>
    commands.changePostProcessEnabledSetting(value as boolean),
  post_process_selected_prompt_id: (value) =>
    commands.setPostProcessSelectedPrompt(value as string),
  write_for_me_model: (value) =>
    commands.changeWriteForMeModelSetting(value as string),
  write_for_me_system_prompt: (value) =>
    commands.changeWriteForMeSystemPromptSetting(value as string),
  write_for_me_api_key: (value) =>
    commands.setWriteForMeApiKey(value as string),
  mute_while_recording: (value) =>
    commands.changeMuteWhileRecordingSetting(value as boolean),
  append_trailing_space: (value) =>
    commands.changeAppendTrailingSpaceSetting(value as boolean),
  log_level: (value) => commands.setLogLevel(value as any),
  app_language: (value) => commands.changeAppLanguageSetting(value as string),
  experimental_enabled: (value) =>
    commands.changeExperimentalEnabledSetting(value as boolean),
  lazy_stream_close: (value) =>
    commands.changeLazyStreamCloseSetting(value as boolean),
  airpods_mode: async (value) => {
    const result = await commands.changeAirpodsModeSetting(value as boolean);
    if (result.status === "error") {
      // Rejected changes (e.g. mid-recording) roll the toggle back via the
      // throw below.
      throw new Error(result.error);
    }
  },
  show_tray_icon: (value) =>
    commands.changeShowTrayIconSetting(value as boolean),
  transcribe_accelerator: (value) =>
    commands.changeTranscribeAcceleratorSetting(
      value as TranscribeAcceleratorSetting,
    ),
  transcribe_gpu_device: (value) =>
    commands.changeTranscribeGpuDevice(value as string | null),
  extra_recording_buffer_ms: (value) =>
    commands.changeExtraRecordingBufferSetting(value as number),
  pre_recording_buffer_ms: (value) =>
    commands.changePreRecordingBufferSetting(value as number),
  usb_watchdog_enabled: (value) =>
    commands.changeUsbWatchdogEnabledSetting(value as boolean),
  usb_watchdog_device_name: (value) =>
    commands.changeUsbWatchdogDeviceNameSetting(value as string),
  usb_watchdog_cycle_on_wake: (value) =>
    commands.changeUsbWatchdogCycleOnWakeSetting(value as boolean),
  vad_sensitivity: (value) =>
    commands.changeVadSensitivitySetting(value as string),
  vad_backend: (value) => commands.changeVadBackendSetting(value as VadBackend),
  long_form_chunking: (value) =>
    commands.changeLongFormChunkingSetting(value as boolean),
  live_captions_enabled: (value) =>
    commands.changeLiveCaptionsEnabledSetting(value as boolean),
  live_captions_as_transcription: (value) =>
    commands.changeLiveCaptionsAsTranscriptionSetting(value as boolean),
  trigger_phrase_fallback_enabled: (value) =>
    commands.changeTriggerPhraseFallbackEnabledSetting(value as boolean),
  trigger_scan_model: (value) =>
    commands.changeTriggerScanModelSetting(value as string),
  trigger_scan_seconds: (value) =>
    commands.changeTriggerScanSecondsSetting(value as number),
  overlay_scale: (value) => commands.changeOverlayScaleSetting(value as number),
  noise_suppression_enabled: (value) =>
    commands.changeNoiseSuppressionEnabledSetting(value as boolean),
  noise_suppression_level: (value) =>
    commands.changeNoiseSuppressionLevelSetting(value as string),
  voice_insert_enabled: (value) =>
    commands.changeVoiceInsertEnabledSetting(value as boolean),
  voice_insert_port: (value) =>
    commands.changeVoiceInsertPortSetting(value as number),
};

export const useSettingsStore = create<SettingsStore>()(
  subscribeWithSelector((set, get) => ({
    settings: null,
    defaultSettings: null,
    isLoading: true,
    error: null,
    isUpdating: {},
    audioDevices: [],
    outputDevices: [],
    customSounds: { start: false, stop: false },
    postProcessModelOptions: {},

    // Internal setters
    setSettings: (settings) => set({ settings }),
    setDefaultSettings: (defaultSettings) => set({ defaultSettings }),
    setLoading: (isLoading) => set({ isLoading }),
    setError: (error) => set({ error }),
    setUpdating: (key, updating) =>
      set((state) => ({
        isUpdating: { ...state.isUpdating, [key]: updating },
      })),
    setAudioDevices: (audioDevices) => set({ audioDevices }),
    setOutputDevices: (outputDevices) => set({ outputDevices }),
    setCustomSounds: (customSounds) => set({ customSounds }),

    // Getters
    getSetting: (key) => get().settings?.[key],
    isUpdatingKey: (key) => get().isUpdating[key] || false,

    // Load settings from store
    refreshSettings: async () => {
      try {
        const result = await commands.getAppSettings();
        if (result.status === "ok") {
          const settings = result.data;
          const normalizedSettings: Settings = {
            ...settings,
            always_on_microphone: settings.always_on_microphone ?? false,
            selected_microphone: settings.selected_microphone ?? "Default",
            clamshell_microphone: settings.clamshell_microphone ?? "Default",
            selected_output_device:
              settings.selected_output_device ?? "Default",
            vad_sensitivity: settings.vad_sensitivity ?? "balanced",
          };
          set({ settings: normalizedSettings, isLoading: false, error: null });
        } else {
          console.error("Failed to load settings:", result.error);
          const errorMessage = String(result.error);
          set({ isLoading: false, error: errorMessage });
          toast.error(i18n.t("errors.settingsLoadFailed"), {
            description: i18n.t("errors.settingsLoadFailedDescription"),
            action: {
              label: i18n.t("errors.retry"),
              onClick: () => get().retryLoadSettings(),
            },
          });
        }
      } catch (error) {
        console.error("Failed to load settings:", error);
        const errorMessage =
          error instanceof Error ? error.message : String(error);
        set({ isLoading: false, error: errorMessage });
        toast.error(i18n.t("errors.settingsLoadFailed"), {
          description: i18n.t("errors.settingsLoadFailedDescription"),
          action: {
            label: i18n.t("errors.retry"),
            onClick: () => get().retryLoadSettings(),
          },
        });
      }
    },

    // Retry loading settings after a failure
    retryLoadSettings: async () => {
      set({ isLoading: true, error: null });
      await get().refreshSettings();
    },

    // Reset all settings to defaults and reload
    resetToDefaults: async () => {
      const { defaultSettings } = get();
      if (!defaultSettings) {
        toast.error(i18n.t("errors.settingsLoadFailed"), {
          description: i18n.t("errors.settingsLoadFailedDescription"),
        });
        return;
      }

      try {
        // Apply each default setting via the backend updaters
        const updateEntries = Object.entries(settingUpdaters) as [
          string,
          (value: unknown) => Promise<unknown>,
        ][];
        for (const [key, updater] of updateEntries) {
          const defaultValue = defaultSettings[key as keyof Settings];
          if (defaultValue !== undefined) {
            await updater(defaultValue);
          }
        }

        set({ error: null });
        await get().refreshSettings();
        toast.success(i18n.t("errors.settingsResetSuccess"));
      } catch (error) {
        console.error("Failed to reset settings:", error);
        const errorMessage =
          error instanceof Error ? error.message : String(error);
        set({ error: errorMessage });
        toast.error(i18n.t("errors.settingsLoadFailed"), {
          description: errorMessage,
        });
      }
    },

    // Load audio devices
    refreshAudioDevices: async () => {
      try {
        const result = await commands.getAvailableMicrophones();
        if (result.status === "ok") {
          const devicesWithDefault = [
            DEFAULT_AUDIO_DEVICE,
            ...result.data.filter(
              (d) => d.name !== "Default" && d.name !== "default",
            ),
          ];
          set({ audioDevices: devicesWithDefault });
        } else {
          set({ audioDevices: [DEFAULT_AUDIO_DEVICE] });
        }
      } catch (error) {
        console.error("Failed to load audio devices:", error);
        set({ audioDevices: [DEFAULT_AUDIO_DEVICE] });
      }
    },

    // Load output devices
    refreshOutputDevices: async () => {
      try {
        const result = await commands.getAvailableOutputDevices();
        if (result.status === "ok") {
          const devicesWithDefault = [
            DEFAULT_AUDIO_DEVICE,
            ...result.data.filter(
              (d) => d.name !== "Default" && d.name !== "default",
            ),
          ];
          set({ outputDevices: devicesWithDefault });
        } else {
          set({ outputDevices: [DEFAULT_AUDIO_DEVICE] });
        }
      } catch (error) {
        console.error("Failed to load output devices:", error);
        set({ outputDevices: [DEFAULT_AUDIO_DEVICE] });
      }
    },

    // Play a test sound
    playTestSound: async (soundType: "start" | "stop") => {
      try {
        await commands.playTestSound(soundType);
      } catch (error) {
        console.error(`Failed to play test sound (${soundType}):`, error);
      }
    },

    checkCustomSounds: async () => {
      try {
        const result = await commands.checkCustomSounds();
        if (result.status === "ok") {
          get().setCustomSounds(result.data);
        }
      } catch (error) {
        console.error("Failed to check custom sounds:", error);
      }
    },

    // Update a specific setting
    updateSetting: async <K extends keyof Settings>(
      key: K,
      value: Settings[K],
    ) => {
      const { settings, setUpdating } = get();
      const updateKey = String(key);
      const originalValue = settings?.[key];

      setUpdating(updateKey, true);

      try {
        set((state) => ({
          settings: state.settings ? { ...state.settings, [key]: value } : null,
        }));

        const updater = settingUpdaters[key];
        if (updater) {
          const result = await updater(value);
          // Check if the backend command returned an error result
          if (
            result &&
            typeof result === "object" &&
            "status" in result &&
            result.status === "error"
          ) {
            console.error(
              `Backend rejected setting ${String(key)}:`,
              (result as unknown as { error: unknown }).error,
            );
            // Rollback optimistic update on backend error
            if (settings) {
              set({ settings: { ...settings, [key]: originalValue } });
            }
          }
        } else if (key !== "bindings" && key !== "selected_model") {
          console.warn(`No handler for setting: ${String(key)}`);
        }
      } catch (error) {
        console.error(`Failed to update setting ${String(key)}:`, error);
        if (settings) {
          set({ settings: { ...settings, [key]: originalValue } });
        }
      } finally {
        setUpdating(updateKey, false);
      }
    },

    // Reset a setting to its default value
    resetSetting: async (key) => {
      const { defaultSettings } = get();
      if (defaultSettings) {
        const defaultValue = defaultSettings[key];
        if (defaultValue !== undefined) {
          await get().updateSetting(key, defaultValue as any);
        }
      }
    },

    // Update a specific binding for the active keyboard implementation.
    // We mirror the new value to both the per-implementation field and
    // `current_binding` so the UI shows the active binding immediately while
    // the backend persists the dual-storage fields.
    updateBinding: async (id, binding) => {
      const { settings, setUpdating } = get();
      const updateKey = `binding_${id}`;
      const originalBinding = settings?.bindings?.[id];
      const originalCurrentBinding = originalBinding?.current_binding ?? "";
      const implField: keyof ShortcutBinding =
        settings?.keyboard_implementation === "handy_keys"
          ? "handy_keys_binding"
          : "tauri_binding";
      const originalImplBinding = originalBinding?.[implField] ?? "";

      setUpdating(updateKey, true);

      try {
        // Optimistic update: set both per-implementation and mirrored fields.
        set((state) => ({
          settings: state.settings
            ? {
                ...state.settings,
                bindings: {
                  ...state.settings.bindings,
                  [id]: {
                    ...state.settings.bindings[id]!,
                    [implField]: binding,
                    current_binding: binding,
                  },
                },
              }
            : null,
        }));

        const result = await commands.changeBinding(id, binding);

        // Check if the command executed successfully
        if (result.status === "error") {
          throw new Error(result.error);
        }

        // Check if the binding change was successful
        if (!result.data.success) {
          throw new Error(result.data.error || "Failed to update binding");
        }
      } catch (error) {
        console.error(`Failed to update binding ${id}:`, error);

        // Rollback on error
        if (originalBinding && get().settings) {
          set((state) => ({
            settings: state.settings
              ? {
                  ...state.settings,
                  bindings: {
                    ...state.settings.bindings,
                    [id]: {
                      ...state.settings.bindings[id]!,
                      [implField]: originalImplBinding,
                      current_binding: originalCurrentBinding,
                    },
                  },
                }
              : null,
          }));
        }

        // Re-throw to let the caller know it failed
        throw error;
      } finally {
        setUpdating(updateKey, false);
      }
    },

    // Reset a specific binding
    resetBinding: async (id) => {
      const { setUpdating, refreshSettings } = get();
      const updateKey = `binding_${id}`;

      setUpdating(updateKey, true);

      try {
        await commands.resetBinding(id);
        await refreshSettings();
      } catch (error) {
        console.error(`Failed to reset binding ${id}:`, error);
      } finally {
        setUpdating(updateKey, false);
      }
    },

    setPostProcessProvider: async (providerId) => {
      const {
        settings,
        setUpdating,
        refreshSettings,
        setPostProcessModelOptions,
      } = get();
      const updateKey = "post_process_provider_id";
      const previousId = settings?.post_process_provider_id ?? null;

      setUpdating(updateKey, true);

      if (settings) {
        set((state) => ({
          settings: state.settings
            ? { ...state.settings, post_process_provider_id: providerId }
            : null,
        }));
      }

      // Clear cached model options for the new provider so the dropdown
      // doesn't show stale models from a previous fetch or base_url.
      setPostProcessModelOptions(providerId, []);

      try {
        await commands.setPostProcessProvider(providerId);
        await refreshSettings();
      } catch (error) {
        console.error("Failed to set post-process provider:", error);
        if (previousId !== null) {
          set((state) => ({
            settings: state.settings
              ? { ...state.settings, post_process_provider_id: previousId }
              : null,
          }));
        }
      } finally {
        setUpdating(updateKey, false);
      }
    },

    // Generic updater for post-processing provider settings
    updatePostProcessSetting: async (
      settingType: "base_url" | "api_key" | "model",
      providerId: string,
      value: string,
    ) => {
      const { setUpdating, refreshSettings } = get();
      const updateKey = `post_process_${settingType}:${providerId}`;

      setUpdating(updateKey, true);

      try {
        if (settingType === "base_url") {
          await commands.changePostProcessBaseUrlSetting(providerId, value);
        } else if (settingType === "api_key") {
          await commands.changePostProcessApiKeySetting(providerId, value);
        } else if (settingType === "model") {
          await commands.changePostProcessModelSetting(providerId, value);
        }
        await refreshSettings();
      } catch (error) {
        console.error(
          `Failed to update post-process ${settingType.replace("_", " ")}:`,
          error,
        );
      } finally {
        setUpdating(updateKey, false);
      }
    },

    updatePostProcessBaseUrl: async (providerId, baseUrl) => {
      const { setUpdating, refreshSettings } = get();
      const updateKey = `post_process_base_url:${providerId}`;

      setUpdating(updateKey, true);

      try {
        // Persist the new base URL first.
        const urlResult = await commands.changePostProcessBaseUrlSetting(
          providerId,
          baseUrl,
        );
        if (urlResult.status === "error") {
          console.error("Failed to persist base URL:", urlResult.error);
          return;
        }

        // Reset the stored model since the previous value is almost certainly
        // invalid for the new endpoint (e.g. switching Custom from Groq to
        // Cerebras). Only proceed if the reset succeeds.
        const modelResult = await commands.changePostProcessModelSetting(
          providerId,
          "",
        );
        if (modelResult.status === "error") {
          console.error("Failed to reset model setting:", modelResult.error);
          return;
        }

        // Clear cached model options only after both backend writes succeed.
        set((state) => ({
          postProcessModelOptions: {
            ...state.postProcessModelOptions,
            [providerId]: [],
          },
        }));

        // Single refresh after both backend writes.
        await refreshSettings();
      } catch (error) {
        console.error("Failed to update post-process base URL:", error);
      } finally {
        setUpdating(updateKey, false);
      }
    },

    updatePostProcessApiFormat: async (providerId, apiFormat) => {
      const { setUpdating, refreshSettings } = get();
      const updateKey = `post_process_api_format:${providerId}`;

      // The format decides the auth headers, so models listed under the old
      // format may not reflect this one - user should click refresh after
      set((state) => ({
        postProcessModelOptions: {
          ...state.postProcessModelOptions,
          [providerId]: [],
        },
      }));
      setUpdating(updateKey, true);

      try {
        const result = await commands.changePostProcessApiFormatSetting(
          providerId,
          apiFormat,
        );
        if (result.status === "error") {
          console.error("Failed to update API format:", result.error);
          return;
        }
        await refreshSettings();
      } catch (error) {
        console.error("Failed to update post-process API format:", error);
      } finally {
        setUpdating(updateKey, false);
      }
    },

    updatePostProcessApiKey: async (providerId, apiKey) => {
      // Clear cached models when API key changes - user should click refresh after
      set((state) => ({
        postProcessModelOptions: {
          ...state.postProcessModelOptions,
          [providerId]: [],
        },
      }));
      return get().updatePostProcessSetting("api_key", providerId, apiKey);
    },

    updatePostProcessModel: async (providerId, model) => {
      return get().updatePostProcessSetting("model", providerId, model);
    },

    fetchPostProcessModels: async (providerId) => {
      const updateKey = `post_process_models_fetch:${providerId}`;
      const { setUpdating, setPostProcessModelOptions } = get();

      setUpdating(updateKey, true);

      try {
        // Call Tauri backend command instead of fetch
        const result = await commands.fetchPostProcessModels(providerId);
        if (result.status === "ok") {
          setPostProcessModelOptions(providerId, result.data);
          return result.data;
        } else {
          console.error("Failed to fetch models:", result.error);
          return [];
        }
      } catch (error) {
        console.error("Failed to fetch models:", error);
        // Don't cache empty array on error - let user retry
        return [];
      } finally {
        setUpdating(updateKey, false);
      }
    },

    setPostProcessModelOptions: (providerId, models) =>
      set((state) => ({
        postProcessModelOptions: {
          ...state.postProcessModelOptions,
          [providerId]: models,
        },
      })),

    setModelVadSensitivity: async (modelId, sensitivity) => {
      const { setUpdating, refreshSettings } = get();
      const updateKey = `model_vad_sensitivity:${modelId}`;

      setUpdating(updateKey, true);

      try {
        const result = await commands.setModelVadSensitivity(
          modelId,
          sensitivity as import("@/bindings").VadSensitivity | null,
        );
        if (
          result &&
          typeof result === "object" &&
          "status" in result &&
          result.status === "error"
        ) {
          console.error(
            `Failed to set VAD sensitivity for ${modelId}:`,
            (result as unknown as { error: unknown }).error,
          );
          throw new Error(
            String(
              (result as unknown as { error: unknown }).error ??
                "Unknown error",
            ),
          );
        }
        await refreshSettings();
      } catch (error) {
        console.error(`Failed to set VAD sensitivity for ${modelId}:`, error);
        toast.error(i18n.t("errors.settingsLoadFailed"), {
          description: error instanceof Error ? error.message : String(error),
        });
      } finally {
        setUpdating(updateKey, false);
      }
    },

    // Load default settings from Rust
    loadDefaultSettings: async () => {
      try {
        const result = await commands.getDefaultSettings();
        if (result.status === "ok") {
          set({ defaultSettings: result.data });
        } else {
          console.error("Failed to load default settings:", result.error);
        }
      } catch (error) {
        console.error("Failed to load default settings:", error);
      }
    },

    // Initialize everything
    initialize: async () => {
      const { refreshSettings, checkCustomSounds, loadDefaultSettings } = get();

      // Note: Audio devices are NOT refreshed here. The frontend (App.tsx)
      // is responsible for calling refreshAudioDevices/refreshOutputDevices
      // after onboarding completes. This avoids triggering permission dialogs
      // on macOS before the user is ready.
      await Promise.all([
        loadDefaultSettings(),
        refreshSettings(),
        checkCustomSounds(),
      ]);

      // Re-fetch settings when the backend changes them (e.g. language
      // reset during model switch). The backend is the source of truth.
      // Store unlisten function to prevent listener accumulation.
      // Skip refresh if an optimistic update is in progress to avoid
      // overwriting the user's change with stale backend state.
      const unlisten = await listen("model-state-changed", () => {
        const { isUpdating } = get();
        const hasPendingUpdates = Object.values(isUpdating).some(Boolean);
        if (!hasPendingUpdates) {
          get().refreshSettings();
        }
      });
      set({ _unlistenSettingsEvent: unlisten });

      // Listen for device hot-plug events from the Rust backend.
      // When devices are added/removed, refresh both input and output
      // device lists so the UI stays in sync without manual refresh.
      const unlistenDeviceChange = await listen<{
        added_input: string[];
        removed_input: string[];
        current_input: string[];
        added_output: string[];
        removed_output: string[];
        current_output: string[];
      }>("device-list-changed", (event) => {
        const { added_input, removed_input, added_output, removed_output } =
          event.payload;

        if (
          added_input.length > 0 ||
          removed_input.length > 0 ||
          added_output.length > 0 ||
          removed_output.length > 0
        ) {
          // Re-fetch full device lists from the backend to keep
          // the dropdowns accurate (including the "Default" entry
          // and is_default flags that the event payload doesn't carry).
          get().refreshAudioDevices();
          get().refreshOutputDevices();
        }
      });
      set({ _unlistenDeviceChangeEvent: unlistenDeviceChange });

      // Listen for shortcut conflict warnings from the Rust backend.
      // These are non-blocking warnings — the shortcut is still registered,
      // but the user should be informed about system shortcut conflicts.
      const unlistenConflict = await listen<{
        shortcut: string;
        conflicts: Array<{ platform: string; name: string; reserved: boolean }>;
      }>("shortcut-conflict-warning", (event) => {
        const { shortcut, conflicts } = event.payload;
        const conflictList = conflicts
          .map((c) => {
            const badge = c.reserved ? "⚠️" : "⚡";
            return `${badge} ${c.name} (${c.platform})`;
          })
          .join("\n");
        const isReserved = conflicts.some((c) => c.reserved);
        const message = i18n.t("settings.general.shortcut.conflictWarning", {
          shortcut,
          conflictList,
        });
        if (isReserved) {
          toast.error(message, { duration: 6000 });
        } else {
          toast.warning(message, { duration: 5000 });
        }
      });
      set({ _unlistenShortcutConflictEvent: unlistenConflict });

      const unlistenSettingsChanged = await listen<{
        setting?: string;
      }>("settings-changed", (event) => {
        get().refreshSettings();
        if (event.payload.setting === "selected_microphone") {
          get().refreshAudioDevices();
        }
      });
      set({ _unlistenSettingsEvent: unlistenSettingsChanged });
    },
  })),
);
