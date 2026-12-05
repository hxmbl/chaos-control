//! Terminal integration: opening the workspace in a user-selected terminal.

use std::path::Path;
use std::process::Command;

/// Opens the given directory in the user's configured terminal.
/// Returns an error if the terminal command fails or the directory doesn't exist.
pub fn open_in_terminal(dir: &Path, terminal: Option<&str>) -> Result<(), String> {
    if !dir.exists() {
        return Err(format!("Directory does not exist: {}", dir.display()));
    }

    let dir_str = dir
        .to_str()
        .ok_or_else(|| "Directory path is not valid UTF-8".to_string())?;

    match terminal {
        None => open_with_default(dir_str),
        Some(term) => open_with_terminal(dir_str, term),
    }
}

/// Opens the directory with the system's default terminal.
fn open_with_default(dir: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        // On macOS, use `open` with Terminal.app by default
        Command::new("open")
            .args(["-a", "Terminal.app", dir])
            .spawn()
            .map_err(|e| format!("Failed to open terminal: {}", e))?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    {
        // On Linux, try common terminals in order
        let terminals = ["gnome-terminal", "konsole", "xterm", "alacritty"];
        for term in terminals {
            if Command::new(term)
                .arg("--working-directory")
                .arg(dir)
                .spawn()
                .is_ok()
            {
                return Ok(());
            }
        }
        Err("No suitable terminal found".to_string())
    }

    #[cfg(target_os = "windows")]
    {
        // On Windows, use `start` to open a new terminal
        Command::new("cmd")
            .args(["/C", "start", "cmd", "/K", &format!("cd /d {}", dir)])
            .spawn()
            .map_err(|e| format!("Failed to open terminal: {}", e))?;
        Ok(())
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Err("Unsupported platform".to_string())
    }
}

/// Opens the directory with a specific terminal app.
fn open_with_terminal(dir: &str, terminal: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        // On macOS, use `open -a` to launch the specific app
        Command::new("open")
            .args(["-a", terminal, dir])
            .spawn()
            .map_err(|e| format!("Failed to open terminal '{}': {}", terminal, e))?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    {
        // On Linux, try to execute the terminal with working directory
        // Common patterns: --working-directory, -w, or just the directory as arg
        let args = if terminal.contains("gnome-terminal") {
            vec!["--working-directory", dir]
        } else if terminal.contains("konsole") {
            vec!["--workdir", dir]
        } else {
            vec![dir]
        };

        Command::new(terminal)
            .args(&args)
            .spawn()
            .map_err(|e| format!("Failed to open terminal '{}': {}", terminal, e))?;
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        // On Windows, the terminal is usually an executable path
        Command::new(terminal)
            .args(["/K", &format!("cd /d {}", dir)])
            .spawn()
            .map_err(|e| format!("Failed to open terminal '{}': {}", terminal, e))?;
        Ok(())
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Err("Unsupported platform".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_in_terminal_rejects_nonexistent_directory() {
        let result = open_in_terminal(Path::new("/nonexistent/path"), None);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("does not exist"));
    }
}
