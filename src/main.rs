//! WinGlide CLI & stdio MCP Server entrypoint.

use std::io::IsTerminal;
use winglide::glass_capsule::{
    render_capsule_preview_sheet_png, run_glass_orb, GlassOrbConfig, GlassThemePreference,
};
use winglide::mcp_server::{ServerConfig, WinglideServer, SERVER_VERSION};
use winglide::onboarding::{run_demo, run_doctor, run_init, run_uninstall};
use winglide::overlay::set_demo_visible_in_capture;
use winglide::steer_bar::{run_autopilot_bar, AutopilotBarConfig};
use winglide::types::TrustMode;

fn print_help() {
    println!(
        "WinGlide v{SERVER_VERSION} — Rust Windows Desktop MCP Server & Luminous White-Glass Copilot\n\
         \n\
         USAGE:\n\
           winglide [--stdio] [--mode guide|review|auto] [--read-only] [--dry-run]\n\
           winglide orb [--hotkey alt+q] [--theme auto|light|dark] [--demo-visible-in-capture] [--dry-run]\n\
           winglide demo [--demo-visible-in-capture] [--dry-run]\n\
           winglide init [all|claude|claude-code|codex|cursor|vscode] [--dry-run]\n\
           winglide uninstall [all|claude|claude-code|codex|cursor|vscode] [--dry-run]\n\
           winglide doctor [--json]\n\
           winglide autopilot [--hotkey alt+q] [--dry-run]\n\
           winglide preview [--out winglide_preview.png] [--dry-run]\n\
         \n\
         STARTUP:\n\
           winglide                   Interactive terminal: 10-second offline demo, then Enter to exit\n\
                                      Piped stdin: MCP server over stdin/stdout\n\
           winglide orb               Hold Alt+Q to talk; quick tap locks, tap again sends\n\
           \x20                          Esc cancels recording; offline Windows Speech fallback\n\
           \x20                          Brain ▸ Auto / BYOK & Ollama / Codex CLI / Claude Code / Steer Only\n\
           \x20                          Steers active loops first; otherwise runs standalone\n\
           \x20                          WINGLIDE_LOCAL_ONLY=1 disables cloud providers and CLI execution\n\
         \n\
         FLAGS:\n\
           --stdio                    Explicitly run MCP server over stdin/stdout\n\
           --mode <guide|review|auto> Trust level (default: review — confirms high-risk actions)\n\
           --theme <auto|light|dark>  Glass Orb theme (default: auto — Luminous Pearl White on light desktop)\n\
           --read-only                Physically block all mutating clicks, typing, and scripts\n\
           --demo-visible-in-capture  Allow screen recorders to capture Glass Orb, Coach & Takeover HUD overlays (CLI opt-in)\n\
           --dry-run                  Offline mock execution without mutating Windows UI or files\n\
           -v, --version              Print version\n\
           -h, --help                 Print help"
    );
}

fn enable_per_monitor_dpi_v2() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::HiDpi::{
            SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        };
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

#[cfg(windows)]
fn detach_dedicated_console_if_sole_owner() -> bool {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Console::{
        FreeConsole, GetConsoleMode, GetConsoleProcessList, GetStdHandle, SetStdHandle,
        STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };

    unsafe {
        let mut pids = [0u32; 4];
        if GetConsoleProcessList(&mut pids) != 1 {
            return false;
        }

        let handles = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE].map(|id| {
            let mut mode = Default::default();
            let console_backed = GetStdHandle(id)
                .is_ok_and(|handle| GetConsoleMode(handle, &mut mode).is_ok());
            (id, console_backed)
        });

        if FreeConsole().is_err() {
            return false;
        }

        let mut reset_ok = true;
        for (id, console_backed) in handles {
            if console_backed && SetStdHandle(id, HANDLE::default()).is_err() {
                reset_ok = false;
            }
        }
        reset_ok
    }
}

struct Cli<'a> {
    subcommand: Option<&'a str>,
    target: Option<&'a str>,
    trust_mode: TrustMode,
    hotkey: String,
    theme: GlassThemePreference,
    out: String,
    dry_run: bool,
    read_only: bool,
    demo_visible: bool,
    json_out: bool,
    stdio: bool,
    help: bool,
    version: bool,
}

fn parse_cli(args: &[String]) -> Result<Cli<'_>, String> {
    let mut cli = Cli {
        subcommand: None, target: None, trust_mode: TrustMode::Review,
        hotkey: "alt+q".into(), theme: GlassThemePreference::Auto,
        out: "winglide_preview.png".into(), dry_run: false, read_only: false,
        demo_visible: false, json_out: false, stdio: false, help: false, version: false,
    };
    let mut options = Vec::new();
    let mut iter = args.iter().map(String::as_str);
    while let Some(arg) = iter.next() {
        match arg {
            "-h" | "--help" => cli.help = true,
            "-v" | "--version" => cli.version = true,
            "--stdio" => cli.stdio = true,
            "--dry-run" => cli.dry_run = true,
            "--read-only" => cli.read_only = true,
            "--demo-visible-in-capture" => cli.demo_visible = true,
            "--json" => cli.json_out = true,
            "--mode" | "--hotkey" | "--theme" | "--out" => {
                let value = iter.next().filter(|s| !s.trim().is_empty() && !s.starts_with('-'))
                    .ok_or_else(|| format!("{arg} requires a value"))?;
                options.push(arg);
                match arg {
                    "--mode" => cli.trust_mode = TrustMode::from_arg(value).map_err(|e| e.to_string())?,
                    "--hotkey" => cli.hotkey = value.into(),
                    "--theme" => cli.theme = GlassThemePreference::from_arg(value).map_err(|e| e.to_string())?,
                    "--out" => cli.out = value.into(),
                    _ => unreachable!(),
                }
            }
            flag if flag.starts_with('-') => return Err(format!("unknown flag '{flag}'")),
            cmd if cli.subcommand.is_none() => match cmd {
                "help" | "demo" | "init" | "uninstall" | "doctor" | "preview" | "autopilot" | "orb" => cli.subcommand = Some(cmd),
                _ => return Err(format!("unknown subcommand '{cmd}'")),
            },
            target if matches!(cli.subcommand, Some("init" | "uninstall")) && cli.target.is_none() => {
                if !matches!(target, "all" | "claude" | "claude-desktop" | "claude-code" | "codex" | "cursor" | "vscode") {
                    return Err(format!("unknown client '{target}'"));
                }
                cli.target = Some(target);
            }
            extra => return Err(format!("unexpected argument '{extra}'")),
        }
    }
    for option in options {
        if !matches!((option, cli.subcommand),
            ("--mode", None) | ("--hotkey", Some("orb" | "autopilot")) |
            ("--theme", Some("orb")) | ("--out", Some("preview"))) {
            return Err(format!("{option} is not valid for this command"));
        }
    }
    if (cli.stdio || cli.read_only) && cli.subcommand.is_some()
        || cli.json_out && cli.subcommand.is_none()
        || cli.demo_visible && !matches!(cli.subcommand, None | Some("demo" | "orb"))
    {
        return Err("incompatible flags for this command".into());
    }
    Ok(cli)
}

fn should_run_interactive_double_click(
    cli: &Cli<'_>, raw_args_empty: bool, stdin_is_terminal: bool,
) -> bool {
    cli.subcommand.is_none() && raw_args_empty && !cli.stdio && !cli.read_only
        && !cli.dry_run && stdin_is_terminal
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cli = parse_cli(&args).unwrap_or_else(|message| {
        eprintln!("winglide: {message}");
        std::process::exit(2);
    });
    if cli.help || cli.subcommand == Some("help") {
        print_help();
        return;
    }
    if cli.version {
        println!("winglide {SERVER_VERSION}");
        return;
    }
    enable_per_monitor_dpi_v2();
    let interactive_demo = should_run_interactive_double_click(
        &cli, args.is_empty(), std::io::stdin().is_terminal(),
    );
    let Cli { dry_run, read_only, demo_visible, json_out, trust_mode, hotkey, theme, out, .. } = cli;
    set_demo_visible_in_capture(demo_visible);
    match cli.subcommand {
        Some("demo") => match run_demo(dry_run, demo_visible) {
            Ok(v) => {
                if json_out || dry_run {
                    println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
                }
            }
            Err(e) => {
                eprintln!("winglide demo failed: {e}");
                std::process::exit(1);
            }
        },
        Some(command @ ("init" | "uninstall")) => {
            let target = cli.target.unwrap_or("all");
            let run = if command == "init" { run_init } else { run_uninstall };
            match run(target, dry_run) {
                Ok(v) => println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default()),
                Err(e) => {
                    eprintln!("winglide {command} failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        Some("doctor") => match run_doctor() {
            Ok(v) => {
                if json_out {
                    println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
                } else {
                    println!("WinGlide Doctor v{SERVER_VERSION}");
                    println!("  Platform : {}/{}", v["platform"].as_str().unwrap_or("?"), v["arch"].as_str().unwrap_or("?"));
                    if let Some(mb) = v["binary_size_mb"].as_f64() {
                        println!("  Binary   : {:.2} MB ({})", mb, v["executable"].as_str().unwrap_or(""));
                    }
                    println!(
                        "  Desktop  : {}x{} (origin {},{}) · {} visible windows",
                        v["virtual_desktop"]["width"],
                        v["virtual_desktop"]["height"],
                        v["virtual_desktop"]["x"],
                        v["virtual_desktop"]["y"],
                        v["visible_windows"]
                    );
                    println!("  BYOK     : {}", v["byok"]);
                    println!("  Clients  : {}", v["detected_mcp_clients"]);
                }
            }
            Err(e) => {
                eprintln!("winglide doctor failed: {e}");
                std::process::exit(1);
            }
        },
        Some("orb") => {
            #[cfg(windows)]
            if !dry_run {
                detach_dedicated_console_if_sole_owner();
            }
            let cfg = GlassOrbConfig {
                hotkey,
                theme,
                dry_run,
                demo_visible_in_capture: demo_visible,
            };
            match run_glass_orb(&cfg) {
                Ok(v) => {
                    if json_out || dry_run {
                        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
                    }
                }
                Err(e) => {
                    eprintln!("winglide orb failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        Some("preview") => {
            if dry_run {
                println!("{}", serde_json::json!({"ok":true, "dry_run":true, "preview_png":out}));
                return;
            }
            match render_capsule_preview_sheet_png(std::path::Path::new(&out)) {
                Ok(()) => println!("{{\"ok\":true,\"preview_png\":{}}}", serde_json::json!(out)),
                Err(e) => {
                    eprintln!("winglide preview failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        Some("autopilot") => {
            let cfg = AutopilotBarConfig {
                hotkey,
                dry_run,
            };
            match run_autopilot_bar(&cfg) {
                Ok(v) => {
                    if json_out || dry_run {
                        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
                    }
                }
                Err(e) => {
                    eprintln!("winglide autopilot failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        Some(_) => unreachable!(),
        None if interactive_demo => {
            println!("WinGlide v{SERVER_VERSION} — Windows Desktop MCP Server\n");
            println!("No MCP pipe was attached. Launching the 10-second offline visual demo.\n");
            println!("  winglide init all  — Connect your MCP clients");
            println!("  winglide orb       — Hold Alt+Q to talk; quick tap locks");
            println!("  winglide --stdio   — Start the MCP server\n");
            let demo_result = run_demo(false, demo_visible);
            match &demo_result {
                Ok(_) => println!("Demo finished. Press Enter to exit (or run 'winglide init all' in PowerShell to connect Claude / Codex / Cursor / VS Code)..."),
                Err(e) => {
                    eprintln!("winglide demo failed: {e}");
                    println!("Press Enter to exit.");
                }
            }
            let mut line = String::new();
            if let Err(e) = std::io::stdin().read_line(&mut line) {
                eprintln!("winglide: could not read console input: {e}");
                std::process::exit(1);
            }
            if demo_result.is_err() {
                std::process::exit(1);
            }
        }
        None => {
            let mut server = WinglideServer::new(ServerConfig {
                dry_run,
                read_only,
                trust_mode,
                playbooks_root: None,
            });
            if let Err(e) = server.serve_stdio() {
                eprintln!("winglide stdio server error: {e}");
                std::process::exit(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interactive_demo_requires_empty_terminal_invocation() {
        for (raw, terminal, expected) in [
            ("", true, true), ("", false, false), ("--stdio", true, false),
            ("--stdio", false, false), ("--mode review", true, false),
            ("--mode guide", true, false), ("--mode auto", true, false),
            ("--read-only", true, false), ("--dry-run", true, false),
            ("--demo-visible-in-capture", true, false), ("demo", true, false),
            ("orb", true, false), ("preview", true, false), ("--help", true, false),
            ("--version", true, false),
        ] {
            let args: Vec<String> = raw.split_whitespace().map(String::from).collect();
            let cli = parse_cli(&args).unwrap();
            assert_eq!(should_run_interactive_double_click(&cli, args.is_empty(), terminal),
                expected, "args={raw:?}, terminal={terminal}");
        }
    }

    #[test]
    fn interactive_demo_rejects_explicit_server_and_subcommand_state() {
        for raw in ["--stdio", "--read-only", "--dry-run", "demo"] {
            let args: Vec<String> = raw.split_whitespace().map(String::from).collect();
            let cli = parse_cli(&args).unwrap();
            assert!(!should_run_interactive_double_click(&cli, true, true), "{raw}");
        }
    }

    #[test]
    fn cli_validates_before_dispatch() {
        for line in ["--unknown", "--mode", "--mode --dry-run", "orb --hotkey", "orb --theme",
            "preview --out", "--out file", "demo extra", "--stdio demo", "uninstall other"] {
            assert!(parse_cli(&line.split_whitespace().map(String::from).collect::<Vec<_>>()).is_err(), "{line}");
        }
        assert!(parse_cli(&[]).unwrap().subcommand.is_none());
        assert!(parse_cli(&["--stdio", "--mode", "review"].map(String::from)).unwrap().stdio);
        let args = ["--dry-run", "uninstall", "codex"].map(String::from);
        let cli = parse_cli(&args).unwrap();
        assert!(cli.dry_run);
        assert_eq!(cli.target, Some("codex"));
        assert!(parse_cli(&["orb", "--theme", "auto"].map(String::from)).is_ok());
    }
}
