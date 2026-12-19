//! Command-line argument definitions and subcommand parser.
//!
//! Defines the [`Cli`] top-level parser and the [`Commands`] enumeration covering
//! daemon lifecycle management, connection handling, device introspection, telemetry streaming,
//! and vendor-specific audio/ANC controls.

use clap::{Parser, Subcommand};

/// Command-line interface definition parsed by `clap`.
#[derive(Parser, Debug)]
#[command(
    name = "resonate",
    about = "Windows Bluetooth headphone control for Bowers & Wilkins (Px7 S2/S2e, Px8, Px7 S3, Px8 S2/S3, Pi series) and AirPods (audio-only)",
    version
)]
pub struct Cli {
    /// Format output as JSON instead of human-readable text.
    #[arg(long, global = true, help = "Format output as JSON")]
    pub json: bool,

    /// Print verbose debugging and protocol logs.
    #[arg(short, long, global = true, help = "Print verbose logs")]
    pub verbose: bool,

    /// Subcommand to execute (defaults to `Status` if omitted).
    #[command(subcommand)]
    pub command: Option<Commands>,
}

/// Available CLI subcommands.
#[derive(Subcommand, Debug, Clone)]
pub enum Commands {
    /// Show status of connected headphone (default command).
    #[command(about = "Show status of connected headphone (default)")]
    Status,

    /// Stream real-time status as continuous JSON for Waybar, Polybar, or scripts.
    #[command(about = "Stream real-time status as continuous JSON for status bars or scripts")]
    Watch {
        /// Output format (`"waybar"`, `"raw"`, `"compact"`).
        #[arg(
            short,
            long,
            default_value = "waybar",
            help = "Output format: waybar, raw, compact"
        )]
        format: String,
    },

    /// List paired AirPods, Beats, and Bowers & Wilkins devices.
    #[command(about = "List paired AirPods, Beats, and Bowers & Wilkins devices")]
    Devices,

    /// List or manage multipoint paired devices (list, connect <target>, disconnect <target>).
    #[command(about = "List or manage multipoint paired devices")]
    Multipoint {
        /// Action: "list", "connect", or "disconnect"
        action: Option<String>,
        /// Target device (slot index, name substring, or MAC address)
        target: Option<String>,
    },

    /// Connect to headphone by name or Bluetooth MAC address.
    #[command(about = "Connect to a headphone by name, MAC address, or model (e.g. \"Px7 S3\"). A model name helps classify headphones that advertise only as LE_BWHP.")]
    Connect {
        /// Device name substring, MAC address, or model name (omit for auto).
        target: Option<String>,
    },

    /// Disconnect active headphone session.
    #[command(about = "Disconnect active headphone session")]
    Disconnect,

    /// Get or set Active Noise Cancellation / Listening mode (off, anc, transparency/ambient, adaptive, toggle, get).
    #[command(
        about = "Get or set Active Noise Cancellation / Listening mode (off, anc, transparency/ambient, adaptive, toggle, get)"
    )]
    Anc {
        /// Desired listening mode (`off`, `anc`, `transparency`/`ambient`, `adaptive`, `toggle`, `get`).
        mode: Option<String>,
    },

    /// Get or set tone controls or equalizer (B&W).
    #[command(about = "Get or set B&W equalizer: 2-band 'bass 2 treble -1' (Px7 S2/S2e, Px8, Pi), 5-band '1 0 -1 0 1' (Px7 S3, Px8 S2/S3), or 'flat'")]
    Eq {
        /// Equalizer arguments: bass/treble in dB, five 5-band gains in dB, or "flat".
        #[arg(allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Enable or disable wear detection, or set how sensitive it is (on, off, low, normal/medium, high).
    #[command(about = "Turn wear detection (auto-pause on removal) on/off, or set its sensitivity: on, off, low, normal, high")]
    WearSensor {
        /// Action (`"on"`, `"off"`, `"low"`, `"normal"`, `"medium"`, `"high"`, or omit to inspect).
        action: Option<String>,
    },

    /// Get or set smart auto-pause on ear removal (on, off).
    #[command(about = "Get or set smart auto-pause on ear removal (on, off)")]
    AutoPause {
        /// Action (`"on"`, `"off"`, `"enable"`, `"disable"`).
        action: Option<String>,
    },

    /// Get or set Conversation Awareness (AirPods Pro 2).
    #[command(about = "Get or set Conversation Awareness (AirPods Pro 2)")]
    ConvAware {
        /// Action (`"on"`, `"off"`, `"enable"`, `"disable"`).
        action: Option<String>,
    },

    /// Get or set microphone earbud selection (Apple: auto, left, right).
    #[command(about = "Get or set microphone earbud selection (Apple: auto, left, right)")]
    Mic {
        /// Microphone routing mode (`"auto"`, `"left"`, `"right"`).
        mode: Option<String>,
    },

    /// Get or set single-bud Active Noise Cancellation (Apple).
    #[command(about = "Get or set single-bud Active Noise Cancellation (Apple)")]
    OneBudAnc {
        /// Action (`"on"`, `"off"`, `"enable"`, `"disable"`).
        action: Option<String>,
    },

    /// Get or set case/bud tone volume (Apple: 0-100).
    #[command(about = "Get or set case/bud tone volume (Apple: 0-100)")]
    Chime {
        /// Tone volume percentage (0-100).
        volume: Option<u8>,
    },

    /// Get or set standby / auto-power off timer (B&W).
    #[command(about = "Get or set standby / auto-power off timer (B&W; omit to query)")]
    Standby {
        /// Standby timeout value in minutes or preset name (omit to query).
        val: Option<String>,
    },

    /// Get or remap action button function (B&W: anc, voice).
    #[command(about = "Get or remap action button function (B&W: anc, voice; omit to query)")]
    Button {
        /// Action button mapping (`"anc"`, `"voice"`, or omit to query).
        action: Option<String>,
    },

    /// Rename the connected headphone.
    #[command(about = "Rename the connected headphone")]
    Rename {
        /// New headphone name (omit to display current device name).
        name: Vec<String>,
    },

    /// Show battery percentage and charging status.
    #[command(about = "Show battery percentage and charging status")]
    Battery,

    /// Run or control the background daemon.
    #[command(about = "Run or control the background daemon")]
    Daemon {
        /// Action (`"install"`, `"start"`, `"stop"`, `"restart"`, `"status"`, `"uninstall"`, or omit to run in foreground).
        action: Option<String>,
    },

    /// Generate shell autocompletions (bash, zsh, fish).
    #[command(about = "Generate shell autocompletions (bash, zsh, fish)")]
    Completion {
        /// Target shell name (`"bash"`, `"zsh"`, `"fish"`).
        shell: String,
    },
}
