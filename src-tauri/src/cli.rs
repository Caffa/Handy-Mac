use clap::Parser;

#[derive(Parser, Debug, Clone, Default)]
#[command(name = "handy", about = "Handy - Speech to Text")]
pub struct CliArgs {
    /// Start with the main window hidden
    #[arg(long)]
    pub start_hidden: bool,

    /// Disable the system tray icon
    #[arg(long)]
    pub no_tray: bool,

    /// Toggle transcription on/off (sent to the running instance, or starts
    /// recording once Handy has launched)
    #[arg(long)]
    pub toggle_transcription: bool,

    /// Toggle transcription with post-processing on/off (sent to the running
    /// instance, or starts recording once Handy has launched)
    #[arg(long)]
    pub toggle_post_process: bool,

    /// Cancel the current operation (sent to running instance; does
    /// nothing if Handy isn't running yet)
    #[arg(long)]
    pub cancel: bool,

    /// Enable debug mode with verbose logging
    #[arg(long)]
    pub debug: bool,

    /// Check if Handy is currently recording (sent to running instance)
    /// Returns exit code 0 if recording, 1 if not recording, 2 if not running
    #[arg(long)]
    pub is_recording: bool,

    /// Check if Handy is in active use: recording, transcribing, or processing (sent to running instance)
    /// Returns exit code 0 if active use, 1 if idle, 2 if not running
    /// Always-on mode (mic stream open but NOT recording) does NOT count as active use
    #[arg(long)]
    pub is_active_use: bool,
}
