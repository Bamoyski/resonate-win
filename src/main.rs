//! `resonate` entrypoint for Windows: CLI client and background daemon.
//!
//! * `resonate daemon` runs the long-lived daemon (named pipe `\\.\pipe\resonate`).
//! * Every other subcommand talks to the daemon over the named pipe. If the
//!   daemon is not running it is started automatically in the background.

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use clap::{CommandFactory, Parser};
use clap_complete::{Shell, generate};

use resonate_win::cli::{Cli, Commands};
use resonate_win::ipc::{self, Request, Response};
use resonate_win::manager::DeviceManager;

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    if let Err(e) = run(cli).await {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<(), String> {
    let command = cli.command.clone().unwrap_or(Commands::Status);

    // Commands handled locally (no daemon round-trip).
    match &command {
        Commands::Daemon { action } => {
            return daemon_command(action.as_deref(), cli.verbose).await;
        }
        Commands::Completion { shell } => {
            let parsed: Shell = shell
                .parse()
                .map_err(|_| format!("Unsupported shell '{shell}'. Use bash, zsh, fish, powershell, or elvish."))?;
            let mut cmd = Cli::command();
            let name = cmd.get_name().to_string();
            generate(parsed, &mut cmd, name, &mut std::io::stdout());
            return Ok(());
        }
        Commands::Watch { format } => {
            return watch(format, cli.json).await;
        }
        _ => {}
    }

    let req = build_request(&command);
    if !ipc::daemon_alive().await {
        start_daemon_background()?;
        wait_for_daemon(Duration::from_secs(6)).await?;
    }
    let resp = ipc::request(&req)
        .await
        .map_err(|e| format!("Failed to talk to the resonate daemon: {e}"))?;
    print_response(&command, cli.json, &resp);
    if !resp.ok {
        std::process::exit(1);
    }
    Ok(())
}

fn build_request(command: &Commands) -> Request {
    let mut args: Vec<String> = Vec::new();
    let name = match command {
        Commands::Status => "status",
        Commands::Devices => "devices",
        Commands::Connect { target } => {
            if let Some(t) = target {
                args.push(t.clone());
            }
            "connect"
        }
        Commands::Disconnect => "disconnect",
        Commands::Anc { mode } => {
            if let Some(m) = mode {
                args.push(m.clone());
            }
            "anc"
        }
        Commands::Eq { args: eq } => {
            args.extend(eq.iter().cloned());
            "eq"
        }
        Commands::WearSensor { action } => {
            if let Some(a) = action {
                args.push(a.clone());
            }
            "wear-sensor"
        }
        Commands::AutoPause { action } => {
            if let Some(a) = action {
                args.push(a.clone());
            }
            "auto-pause"
        }
        Commands::ConvAware { action } => {
            if let Some(a) = action {
                args.push(a.clone());
            }
            "conv-aware"
        }
        Commands::Mic { mode } => {
            if let Some(m) = mode {
                args.push(m.clone());
            }
            "mic"
        }
        Commands::OneBudAnc { action } => {
            if let Some(a) = action {
                args.push(a.clone());
            }
            "one-bud-anc"
        }
        Commands::Chime { volume } => {
            if let Some(v) = volume {
                args.push(v.to_string());
            }
            "chime"
        }
        Commands::Standby { val } => {
            if let Some(v) = val {
                args.push(v.clone());
            }
            "standby"
        }
        Commands::Button { action } => {
            if let Some(a) = action {
                args.push(a.clone());
            }
            "button"
        }
        Commands::Rename { name } => {
            args.extend(name.iter().cloned());
            "rename"
        }
        Commands::Battery => "battery",
        Commands::Multipoint { action, target } => {
            if let Some(a) = action {
                args.push(a.clone());
            }
            if let Some(t) = target {
                args.push(t.clone());
            }
            "multipoint"
        }
        Commands::Watch { .. } | Commands::Daemon { .. } | Commands::Completion { .. } => "status",
    };
    Request { id: 1, command: name.to_string(), args }
}

fn print_response(command: &Commands, json_out: bool, resp: &Response) {
    if json_out {
        match &resp.data {
            Some(data) => println!(
                "{}",
                serde_json::to_string_pretty(data).unwrap_or_else(|_| "null".to_string())
            ),
            None => println!(
                "{}",
                serde_json::json!({"ok": resp.ok, "message": resp.message})
            ),
        }
        return;
    }
    if resp.ok {
        match command {
            // status message is the pretty JSON document itself
            Commands::Status => println!("{}", resp.message),
            _ => println!("{}", resp.message),
        }
    } else {
        eprintln!("{}", resp.message);
    }
}

// ------------------------------------------------------------------ watch

async fn watch(format: &str, json_out: bool) -> Result<(), String> {
    if !ipc::daemon_alive().await {
        start_daemon_background()?;
        wait_for_daemon(Duration::from_secs(6)).await?;
    }
    let fmt = format.to_lowercase();
    let req = Request { id: 1, command: "status".into(), args: Vec::new() };
    let mut last_line = String::new();
    loop {
        if let Ok(resp) = ipc::request(&req).await {
            if resp.ok
                && let Some(data) = &resp.data
            {
                let line = match fmt.as_str() {
                    "raw" => serde_json::to_string(data).unwrap_or_default(),
                    "compact" => {
                        let connected = data["connected"].as_bool().unwrap_or(false);
                        if !connected {
                            "disconnected".to_string()
                        } else {
                            let name = data["deviceName"].as_str().unwrap_or("Headphone");
                            let batt = match data["batteryPercent"].as_i64() {
                                Some(b) if b >= 0 => format!(" {b}%"),
                                _ => String::new(),
                            };
                            let mode = data["noiseMode"].as_str().unwrap_or("");
                            let path = data["audioPath"].as_str().unwrap_or("");
                            format!("{name}{batt} {mode} [{path}]").trim().to_string()
                        }
                    }
                    _ => {
                        // waybar / default: JSON object with text/tooltip/class
                        let connected = data["connected"].as_bool().unwrap_or(false);
                        let class = if !connected {
                            "disconnected"
                        } else if data["isCharging"].as_bool().unwrap_or(false) {
                            "charging"
                        } else {
                            "connected"
                        };
                        let name = data["deviceName"].as_str().unwrap_or("Headphone");
                        let batt = match data["batteryPercent"].as_i64() {
                            Some(b) if b >= 0 => format!(" {b}%"),
                            _ => String::new(),
                        };
                        let text = if connected {
                            format!("{name}{batt} {}", data["noiseMode"].as_str().unwrap_or(""))
                        } else {
                            "No headphone".to_string()
                        };
                        let tooltip = if json_out {
                            data.to_string()
                        } else {
                            format!(
                                "{}\naudio: {}\n{}",
                                name,
                                data["audioPath"].as_str().unwrap_or("unknown"),
                                data["audioDetail"].as_str().unwrap_or("")
                            )
                        };
                        serde_json::json!({"text": text.trim(), "tooltip": tooltip, "class": class})
                            .to_string()
                    }
                };
                if line != last_line {
                    println!("{line}");
                    let _ = std::io::stdout().flush();
                    last_line = line;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(700)).await;
    }
}

// ------------------------------------------------------------------ daemon

fn current_exe() -> Result<std::path::PathBuf, String> {
    std::env::current_exe().map_err(|e| format!("Cannot resolve current executable: {e}"))
}

fn start_daemon_background() -> Result<(), String> {
    let exe = current_exe()?;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new(exe)
            .arg("daemon")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("Failed to start resonate daemon: {e}"))?;
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new(exe)
            .arg("daemon")
            .spawn()
            .map_err(|e| format!("Failed to start resonate daemon: {e}"))?;
    }
    Ok(())
}

async fn wait_for_daemon(timeout: Duration) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if ipc::daemon_alive().await {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("Timed out waiting for the resonate daemon to start".to_string());
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
}

fn startup_script_path() -> Option<std::path::PathBuf> {
    std::env::var_os("APPDATA").map(|p| {
        std::path::PathBuf::from(p)
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("Startup")
            .join("resonate-daemon.cmd")
    })
}

async fn daemon_command(action: Option<&str>, verbose: bool) -> Result<(), String> {
    match action.map(str::to_lowercase).as_deref() {
        Some("start") => {
            if ipc::daemon_alive().await {
                println!("resonate daemon is already running");
                return Ok(());
            }
            start_daemon_background()?;
            wait_for_daemon(Duration::from_secs(8)).await?;
            println!("resonate daemon started");
            Ok(())
        }
        Some("stop") => {
            if !ipc::daemon_alive().await {
                println!("resonate daemon is not running");
                return Ok(());
            }
            let req = Request { id: 1, command: "shutdown".into(), args: Vec::new() };
            match ipc::request(&req).await {
                Ok(resp) if resp.ok => {
                    println!("resonate daemon stopped");
                    Ok(())
                }
                Ok(resp) => Err(resp.message),
                Err(e) => Err(format!("Failed to stop daemon: {e}")),
            }
        }
        Some("restart") => {
            if ipc::daemon_alive().await {
                let _ = ipc::request(&Request { id: 1, command: "shutdown".into(), args: Vec::new() }).await;
                // Wait for the pipe to be released.
                for _ in 0..40 {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    if !ipc::pipe_exists() {
                        break;
                    }
                }
            }
            start_daemon_background()?;
            wait_for_daemon(Duration::from_secs(8)).await?;
            println!("resonate daemon restarted");
            Ok(())
        }
        Some("status") => {
            if ipc::daemon_alive().await {
                println!("resonate daemon is running (pipe: {})", ipc::PIPE_NAME);
                Ok(())
            } else {
                println!("resonate daemon is not running");
                std::process::exit(3);
            }
        }
        Some("install") => {
            let Some(path) = startup_script_path() else {
                return Err("APPDATA is not set; cannot locate the Startup folder".to_string());
            };
            let exe = current_exe()?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("Failed to create Startup folder: {e}"))?;
            }
            let content = format!("@echo off\r\nstart \"\" \"{}\" daemon\r\n", exe.display());
            std::fs::write(&path, content).map_err(|e| format!("Failed to write {}: {e}", path.display()))?;
            println!("Installed logon autostart: {}", path.display());
            Ok(())
        }
        Some("uninstall") => {
            let Some(path) = startup_script_path() else {
                return Err("APPDATA is not set; cannot locate the Startup folder".to_string());
            };
            match std::fs::remove_file(&path) {
                Ok(()) => println!("Removed logon autostart: {}", path.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => println!("Logon autostart was not installed"),
                Err(e) => return Err(format!("Failed to remove {}: {e}", path.display())),
            }
            Ok(())
        }
        None => run_daemon_foreground(verbose).await,
        Some(other) => Err(format!(
            "Unknown daemon action '{other}'. Use start, stop, restart, status, install, uninstall, or omit to run in the foreground."
        )),
    }
}

async fn run_daemon_foreground(verbose: bool) -> Result<(), String> {
    let manager: Arc<DeviceManager> = DeviceManager::new();
    manager.set_verbose(verbose).await;
    let mut shutdown = manager.shutdown_receiver();

    // Background tick loop: telemetry, notification drain, audio path refresh.
    let tick_mgr = manager.clone();
    let mut tick_shutdown = manager.shutdown_receiver();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tick_shutdown.changed() => {
                    if *tick_shutdown.borrow() { break; }
                }
                _ = tokio::time::sleep(Duration::from_millis(1500)) => {
                    tick_mgr.tick().await;
                }
            }
        }
    });

    let handler_mgr = manager.clone();
    let server = ipc::run_server(
        move |req: Request| {
            let mgr = handler_mgr.clone();
            async move { mgr.dispatch(req).await }
        },
        manager.shutdown_receiver(),
    );

    eprintln!("resonate daemon listening on {}", ipc::PIPE_NAME);
    let result = server.await;
    let _ = shutdown.changed().await;
    result.map_err(|e| format!("Named-pipe server error: {e}"))
}
