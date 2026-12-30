use std::env;
use std::fs;
use std::process::{self, Command};

mod data_cli;
mod extract;
mod host_cli;
mod host_display;
mod host_tui;
mod rebrand;
mod wrapper;

use extract::ensure_goose_extracted;
use rebrand::rebrand_text;
use wrapper::run_goose_wrapper_with_args;

struct HirnPaths {
    config_dir: std::path::PathBuf,
    bin_dir: std::path::PathBuf,
}

fn get_hirn_paths() -> Result<HirnPaths, &'static str> {
    let home = dirs::home_dir().ok_or("Could not find user home directory")?;
    Ok(HirnPaths {
        config_dir: home.join(".hirn").join("config"),
        bin_dir: home.join(".hirn").join("bin"),
    })
}

fn main() -> process::ExitCode {
    let args: Vec<String> = env::args().collect();

    // Intercept Hirn-native subcommands before help, version, and Goose extraction.
    if args.len() > 1 {
        match args[1].as_str() {
            "data" => {
                return data_cli::run_from(
                    std::iter::once("hirn data".to_string()).chain(args.into_iter().skip(2)),
                );
            }
            "start" => {
                return host_cli::run_start_from(
                    std::iter::once("hirn start".to_string()).chain(args.into_iter().skip(2)),
                );
            }
            "sync" => {
                return host_cli::run_sync_from(
                    std::iter::once("hirn sync".to_string()).chain(args.into_iter().skip(2)),
                );
            }
            _ => {}
        }
    }

    if args.len() > 1 && (args[1] == "-h" || args[1] == "--help") {
        // Print Agent help header
        print!("{}", agent_help_header());

        let paths = match get_hirn_paths() {
            Ok(p) => p,
            Err(e) => {
                eprintln!("Error: {}", e);
                process::exit(1);
            }
        };
        let help_cache_path = paths.bin_dir.join(".help_cache");

        if help_cache_path.exists()
            && let Ok(cached_help) = fs::read_to_string(&help_cache_path)
        {
            print!("{}", cached_help);
            return process::ExitCode::SUCCESS;
        }

        // Dynamically get help from the extracted goose binary
        if let Ok(goose_path) = ensure_goose_extracted() {
            let output = Command::new(&goose_path)
                .arg("--help")
                .env("GOOSE_CONFIG_DIR", &paths.config_dir)
                .output();

            if let Ok(out) = output {
                let raw_help = String::from_utf8_lossy(&out.stdout);
                let rebranded = rebrand_text(&raw_help);
                print!("{}", rebranded);
                if let Err(e) = fs::write(&help_cache_path, &rebranded) {
                    eprintln!("Error writing help cache: {:?}", e);
                }
            }
        } else {
            println!("(Error: Could not extract bundled Goose CLI to load help menu)");
        }
    } else if args.len() > 1 && (args[1] == "-V" || args[1] == "--version") {
        println!("hirn 0.1.0");

        let paths = match get_hirn_paths() {
            Ok(p) => p,
            Err(e) => {
                eprintln!("Error: {}", e);
                process::exit(1);
            }
        };
        let version_cache_path = paths.bin_dir.join(".version_cache");

        if version_cache_path.exists()
            && let Ok(cached_ver) = fs::read_to_string(&version_cache_path)
        {
            print!("{}", cached_ver);
            return process::ExitCode::SUCCESS;
        }

        // Dynamically get version from the extracted goose binary
        if let Ok(goose_path) = ensure_goose_extracted() {
            let output = Command::new(&goose_path)
                .arg("--version")
                .env("GOOSE_CONFIG_DIR", &paths.config_dir)
                .output();

            if let Ok(out) = output {
                let raw_ver = String::from_utf8_lossy(&out.stdout);
                let rebranded_ver = rebrand_text(&raw_ver);
                print!("{}", rebranded_ver);
                if let Err(e) = fs::write(&version_cache_path, &rebranded_ver) {
                    eprintln!("Error writing version cache: {:?}", e);
                }
            }
        }
    } else {
        // Forward arguments to Goose wrapper
        let pass_args: Vec<String> = env::args().skip(1).collect();

        if let Err(e) = run_goose_wrapper_with_args(pass_args) {
            eprintln!("Hirn Agent: Failed to wrap Goose CLI: {}", e);
            process::exit(1);
        }
    }

    process::ExitCode::SUCCESS
}

fn agent_help_header() -> String {
    concat!(
        "Hirn Agent CLI\n\n",
        "Usage: hirn [COMMAND] [OPTIONS]\n\n",
        "Hirn Agent Commands:\n",
        "  start                          Run the foreground Host Runtime (sync + Local IPC)\n",
        "                                 (Run 'hirn start --help' for options)\n",
        "  sync                           Pair, inspect, and manage trusted Devices\n",
        "                                 (Run 'hirn sync --help' for options)\n",
        "  data                           Query and edit a Hirn project\n",
        "                                 (Run 'hirn data --help' for options)\n\n",
        "Hirn CLI Options & Usage (forwarded to Goose):\n",
        "--------------------------------------------------------------------------------\n",
    )
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rebrand::rebrand_tty_text;

    #[test]
    fn test_rebrand_text() {
        assert_eq!(rebrand_text("Usage: goose.exe [COMMAND]"), "Usage: hirn [COMMAND]");
        assert_eq!(rebrand_text("Run goose configure"), "Run hirn configure");
    }

    #[test]
    fn test_rebrand_tty_text() {
        assert_eq!(rebrand_tty_text("    __( O)>"), "    .--@~^~@-.");
        assert_eq!(rebrand_tty_text("   \\____)"), "   ( @)(@ )(@ )");
        assert_eq!(rebrand_tty_text("     L L"), "    `-.@_@.-'");
    }

    #[test]
    fn test_help_header_lists_start_sync_data_without_relay() {
        let header = agent_help_header();
        assert!(header.contains("start"), "{header}");
        assert!(header.contains("sync"), "{header}");
        assert!(header.contains("data"), "{header}");
        assert!(!header.contains("relay"), "{header}");
        assert!(!header.contains("WebRTC"), "{header}");
    }
}
