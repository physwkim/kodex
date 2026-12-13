use std::path::{Path, PathBuf};

pub fn workspace(action: &str, vault_override: Option<&Path>) -> super::Outcome {
    use super::failed;
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    match action {
        "init" => match kodex::workspace::init(&cwd) {
            Ok(path) => println!("Created {}", path.display()),
            Err(e) => return Err(failed(format!("Error: {e}"))),
        },
        "run" => {
            let config_path = match kodex::workspace::find_config(&cwd) {
                Some(p) => p,
                None => {
                    return Err(failed(
                        "No kodex-workspace.yaml found. Run `kodex workspace init` first.",
                    ));
                }
            };
            let config = match kodex::workspace::load_config(&config_path) {
                Ok(c) => c,
                Err(e) => return Err(failed(format!("Config error: {e}"))),
            };
            if let Err(e) = kodex::workspace::run(&config, vault_override) {
                return Err(failed(format!("Workspace error: {e}")));
            }
        }
        _ => {
            println!("Usage: kodex workspace <init|run> [--vault <path>]");
        }
    }
    Ok(())
}
