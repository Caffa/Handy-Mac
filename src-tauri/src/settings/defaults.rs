// Default settings construction. Separated for readability.

use std::collections::HashMap;

use super::types::*;
use crate::audio_toolkit::SpellingDictionary;

pub fn get_default_settings() -> AppSettings {
    #[cfg(target_os = "windows")]
    let default_shortcut = "ctrl+space";
    #[cfg(target_os = "macos")]
    let default_shortcut = "option+space";
    #[cfg(target_os = "linux")]
    let default_shortcut = "ctrl+space";
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    let default_shortcut = "alt+space";

    let mut bindings = HashMap::new();
    bindings.insert(
        "transcribe".to_string(),
        ShortcutBinding {
            id: "transcribe".to_string(),
            name: "Transcribe".to_string(),
            description: "Converts your speech into text.".to_string(),
            default_binding: default_shortcut.to_string(),
            current_binding: default_shortcut.to_string(),
            tauri_binding: default_shortcut.to_string(),
            handy_keys_binding: default_shortcut.to_string(),
        },
    );
    #[cfg(target_os = "windows")]
    let default_post_process_shortcut = "ctrl+shift+space";
    #[cfg(target_os = "macos")]
    let default_post_process_shortcut = "option+shift+space";
    #[cfg(target_os = "linux")]
    let default_post_process_shortcut = "ctrl+shift+space";
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    let default_post_process_shortcut = "alt+shift+space";

    bindings.insert(
        "transcribe_with_post_process".to_string(),
        ShortcutBinding {
            id: "transcribe_with_post_process".to_string(),
            name: "Transcribe with Post-Processing".to_string(),
            description: "Converts your speech into text and applies AI post-processing."
                .to_string(),
            default_binding: default_post_process_shortcut.to_string(),
            current_binding: default_post_process_shortcut.to_string(),
            tauri_binding: default_post_process_shortcut.to_string(),
            handy_keys_binding: default_post_process_shortcut.to_string(),
        },
    );
    #[cfg(target_os = "macos")]
    let default_router_shortcut = "option+ctrl+space";
    #[cfg(target_os = "windows")]
    let default_router_shortcut = "ctrl+alt+space";
    #[cfg(target_os = "linux")]
    let default_router_shortcut = "ctrl+alt+space";
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    let default_router_shortcut = "alt+ctrl+space";

    bindings.insert(
        "transcribe_with_router".to_string(),
        ShortcutBinding {
            id: "transcribe_with_router".to_string(),
            name: "Transcribe with Router".to_string(),
            description: "Records speech, transcribes, and sends text to your router system for classification and filing.".to_string(),
            default_binding: default_router_shortcut.to_string(),
            current_binding: default_router_shortcut.to_string(),
            tauri_binding: default_router_shortcut.to_string(),
            handy_keys_binding: default_router_shortcut.to_string(),
        },
    );

    bindings.insert(
        "cancel".to_string(),
        ShortcutBinding {
            id: "cancel".to_string(),
            name: "Cancel".to_string(),
            description: "Cancels the current recording.".to_string(),
            default_binding: "escape".to_string(),
            current_binding: "escape".to_string(),
            tauri_binding: "escape".to_string(),
            handy_keys_binding: "escape".to_string(),
        },
    );

    AppSettings {
        bindings,
        shortcut_activation: ShortcutActivation::default(),
        hold_threshold_ms: default_hold_threshold_ms(),
        audio_feedback: false,
        audio_feedback_volume: default_audio_feedback_volume(),
        sound_theme: default_sound_theme(),
        start_hidden: default_start_hidden(),
        autostart_enabled: default_autostart_enabled(),
        update_checks_enabled: default_update_checks_enabled(),
        selected_model: "".to_string(),
        always_on_microphone: false,
        selected_microphone: None,
        selected_channel: None,
        clamshell_microphone: None,
        selected_output_device: None,
        translate_to_english: false,
        selected_language: "auto".to_string(),
        overlay_position: default_overlay_position(),
        overlay_screen_target: default_overlay_screen_target(),
        debug_mode: false,
        log_level: default_log_level(),
        custom_words: Vec::new(),
        advanced_custom_words: Vec::new(),
        word_replacements: Vec::new(),
        use_advanced_custom_words: false,
        word_correction_mode: WordCorrectionMode::WordBias,
        model_unload_timeout: ModelUnloadTimeout::default(),
        word_correction_threshold: default_word_correction_threshold(),
        history_limit: default_history_limit(),
        recording_retention_period: default_recording_retention_period(),
        paste_method: PasteMethod::default(),
        clipboard_handling: ClipboardHandling::default(),
        auto_submit: default_auto_submit(),
        auto_submit_key: AutoSubmitKey::default(),
        post_process_enabled: default_post_process_enabled(),
        post_process_provider_id: default_post_process_provider_id(),
        post_process_providers: default_post_process_providers(),
        post_process_api_keys: default_post_process_api_keys(),
        post_process_models: default_post_process_models(),
        post_process_prompts: default_post_process_prompts(),
        post_process_selected_prompt_id: None,
        mute_while_recording: false,
        append_trailing_space: false,
        app_language: default_app_language(),
        experimental_enabled: false,
        lazy_stream_close: false,
        airpods_mode: false,
        keyboard_implementation: KeyboardImplementation::default(),
        show_tray_icon: default_show_tray_icon(),
        paste_delay_ms: default_paste_delay_ms(),
        delayed_paste_enabled: default_delayed_paste_enabled(),
        typing_tool: default_typing_tool(),
        external_script_path: None,
        router_script_path: Some(
            "/Users/caffae/Local-Projects-2026/Router-Actuator/boss_router.py".to_string(),
        ),
        router_env_file: Some(
            "/Users/caffae/Local-Projects-2026/Voice-Memo-to-Router/.env".to_string(),
        ),
        write_for_me_model: default_write_for_me_model(),
        write_for_me_system_prompt: default_write_for_me_system_prompt(),
        write_for_me_api_key: SecretString::default(),
        filler_word_removal_enabled: default_filler_word_removal_enabled(),
        custom_filler_words: None,
        chinese_script: default_chinese_script(),
        transcribe_accelerator: TranscribeAcceleratorSetting::default(),
        transcribe_gpu_device: default_transcribe_gpu_device(),
        extra_recording_buffer_ms: 0,
        pre_recording_buffer_ms: 0,
        usb_watchdog_enabled: false,
        usb_watchdog_device_name: String::new(),
        usb_watchdog_cycle_on_wake: true,
        vad_sensitivity: VadSensitivity::VeryRelaxed,
        per_model_vad_sensitivity: HashMap::new(),
        live_captions_enabled: false,
        live_captions_model:
            "handy-computer/moonshine-streaming-small-gguf/moonshine-streaming-small-Q8_0.gguf"
                .to_string(),
        live_captions_as_transcription: false,
        overlay_scale: default_overlay_scale(),
        convert_us_to_british: false,
        convert_number_words_to_digits: false,
        spelling_dictionary: SpellingDictionary::default(),
        repetition_suppression_level: 0,
        noise_suppression_enabled: false,
        noise_suppression_level: NoiseSuppressionLevel::default(),
        vad_backend: VadBackend::default(),
        long_form_chunking: true,
        trigger_phrase_fallback_enabled: false,
        trigger_phrases: default_trigger_phrases(),
        trigger_scan_seconds: default_trigger_scan_seconds(),
        trigger_scan_model: default_trigger_scan_model(),
        trigger_fallback_force_scan: false,
        voice_insert_enabled: false,
        voice_insert_port: default_voice_insert_port(),
        voice_insert_token: String::new(),
    }
}
