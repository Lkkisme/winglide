//! WinGlide CLI & stdio MCP Server entrypoint.

use winglide::glass_capsule::{
    render_capsule_preview_sheet_png, run_glass_orb, GlassOrbConfig, GlassThemePreference,
};
use winglide::mcp_server::{ServerConfig, WinglideServer, SERVER_VERSION};
use winglide::onboarding::{run_demo, run_doctor, run_init};
use winglide::overlay::set_demo_visible_in_capture;
use winglide::steer_bar::{run_autopilot_bar, AutopilotBarConfig};
use winglide::types::TrustMode;

fn print_help() {
    println!(
        "WinGlide v{SERVER_VERSION} — Pure-Rust Windows Desktop MCP Server & Luminous White-Glass Copilot\n\
         \n\
         USAGE:\n\
           winglide [--stdio] [--mode guide|review|auto] [--read-only] [--dry-run]\n\
           winglide orb [--hotkey alt+q] [--theme auto|light|dark] [--demo-visible-in-capture] [--dry-run]\n\
           winglide demo [--demo-visible-in-capture] [--dry-run]\n\
           winglide init [all|claude|claude-code|codex|cursor|vscode] [--dry-run]\n\
           winglide doctor [--json]\n\
           winglide autopilot [--hotkey alt+q] [--dry-run]\n\
           winglide preview [--out winglide_preview.png]\n\
         \n\
         FLAGS:\n\
           --stdio                    Run MCP server over stdin/stdout (default when no subcommand)\n\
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

fn main() {
    enable_per_monitor_dpi_v2();
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_help();
        return;
    }
    if args.iter().any(|a| a == "-v" || a == "--version") {
        println!("winglide {SERVER_VERSION}");
        return;
    }

    let dry_run = args.iter().any(|a| a == "--dry-run");
    let read_only = args.iter().any(|a| a == "--read-only");
    let demo_visible = args.iter().any(|a| a == "--demo-visible-in-capture");
    let json_out = args.iter().any(|a| a == "--json");

    let mut trust_mode = TrustMode::Review;
    for i in 0..args.len() {
        if args[i] == "--mode" {
            if let Some(val) = args.get(i + 1) {
                match TrustMode::from_arg(val) {
                    Ok(m) => trust_mode = m,
                    Err(e) => {
                        eprintln!("winglide: {e}");
                        std::process::exit(2);
                    }
                }
            }
        }
    }

    set_demo_visible_in_capture(demo_visible);

    let sub = args
        .first()
        .map(String::as_str)
        .filter(|s| !s.starts_with('-'));

    match sub {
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
        Some("init") => {
            let target = args
                .get(1)
                .map(String::as_str)
                .filter(|s| !s.starts_with('-'))
                .unwrap_or("all");
            match run_init(target, dry_run) {
                Ok(v) => println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default()),
                Err(e) => {
                    eprintln!("winglide init failed: {e}");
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
            let mut hotkey = "alt+q".to_string();
            let mut theme = GlassThemePreference::Auto;
            for i in 0..args.len() {
                if args[i] == "--hotkey" {
                    if let Some(h) = args.get(i + 1) {
                        hotkey = h.clone();
                    }
                } else if args[i] == "--theme" {
                    if let Some(t) = args.get(i + 1) {
                        match GlassThemePreference::from_arg(t) {
                            Ok(pref) => theme = pref,
                            Err(e) => {
                                eprintln!("winglide orb: {e}");
                                std::process::exit(2);
                            }
                        }
                    }
                }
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
            let mut out = "winglide_preview.png".to_string();
            for i in 0..args.len() {
                if args[i] == "--out" {
                    if let Some(p) = args.get(i + 1) {
                        out = p.clone();
                    }
                }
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
            let mut hotkey = "alt+q".to_string();
            for i in 0..args.len() {
                if args[i] == "--hotkey" {
                    if let Some(h) = args.get(i + 1) {
                        hotkey = h.clone();
                    }
                }
            }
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
        Some("help") => print_help(),
        Some(other) => {
            eprintln!("winglide: unknown subcommand '{other}'. Run `winglide --help`.");
            std::process::exit(2);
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
