//! `fastui setup [--now]`: systemd user unit `fastui-update.service` running `fastui
//! update-listen` from the installed binary. Idempotent. Unit dir: `$XDG_CONFIG_HOME/systemd/user`
//! (default `~/.config/...`). FASTUI_SETUP_NO_SYSTEMCTL=1: only write the file (tests).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use tracing::{debug, info, warn};

use super::Target;

pub const UNIT: &str = "fastui-update";
const NO_SYSTEMCTL_ENV: &str = "FASTUI_SETUP_NO_SYSTEMCTL";

/// systemd unit-file escaping of one word: `%` specifiers, quotes and backslashes; quoted when it
/// has whitespace.
fn word(s: &str) -> String {
    let e = s.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%");
    if e.chars().any(char::is_whitespace) { format!("\"{e}\"") } else { e }
}

/// PATH for the unit: the user manager's own PATH usually lacks ~/.cargo/bin. Directories of
/// `cargo` and of the installed fastui first, then the system dirs (git).
pub fn unit_path(cargo_dir: Option<&Path>, bin_dir: Option<&Path>) -> String {
    let mut dirs: Vec<String> = Vec::new();
    let sys = ["/usr/local/bin", "/usr/bin", "/bin"];
    for d in cargo_dir.into_iter().chain(bin_dir).filter_map(Path::to_str).chain(sys) {
        if !d.is_empty() && !dirs.iter().any(|x| x == d) {
            dirs.push(d.to_string());
        }
    }
    dirs.join(":")
}

pub fn unit_text(bin: &Path, env: &[(String, String)]) -> String {
    let mut s = String::from(
        "# Written by `fastui setup`; rerun it instead of editing.\n\
         [Unit]\n\
         Description=fastui auto-update (GitHub main)\n\
         Wants=network-online.target\n\
         After=network-online.target\n\
         \n\
         [Service]\n",
    );
    s.push_str(&format!("ExecStart={} update-listen\n", word(&bin.to_string_lossy())));
    for (k, v) in env {
        s.push_str(&format!("Environment={}\n", word(&format!("{k}={v}"))));
    }
    s.push_str("Restart=on-failure\nRestartSec=30\n\n[Install]\nWantedBy=default.target\n");
    s
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")
        .and_then(|p| std::env::split_paths(&p).map(|d| d.join(name)).find(|f| f.is_file()))
}

fn unit_dir() -> Result<PathBuf> {
    let base = directories::BaseDirs::new().context("no home directory")?;
    Ok(base.config_dir().join("systemd").join("user"))
}

fn systemctl(args: &[&str]) -> Result<()> {
    debug!("systemctl --user {}", args.join(" "));
    let status = std::process::Command::new("systemctl")
        .arg("--user")
        .args(args)
        .status()
        .context("run systemctl")?;
    if !status.success() {
        bail!("systemctl --user {}: {status}", args.join(" "));
    }
    Ok(())
}

pub fn run(now: bool) -> Result<()> {
    let target = Target::detect()?;
    if !target.bin.is_file() {
        bail!("{} not found: install fastui with `cargo install` first", target.bin.display());
    }
    if !target.from_exe {
        warn!(exe = %super::current_exe()?.display(), "setup isn't running from the installed fastui: the unit uses {}", target.bin.display());
    }
    let cargo = which("cargo");
    if cargo.is_none() {
        warn!("cargo not on PATH: updates will fail until it is");
    }
    let mut env = vec![("PATH".to_string(), unit_path(cargo.as_deref().and_then(Path::parent), target.bin.parent()))];
    // Non-default toolchain locations the updater needs.
    for var in ["CARGO_HOME", "RUSTUP_HOME"] {
        if let Ok(v) = std::env::var(var) {
            env.push((var.to_string(), v));
        }
    }
    let text = unit_text(&target.bin, &env);
    let dir = unit_dir()?;
    let path = dir.join(format!("{UNIT}.service"));
    let changed = std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str());
    if changed {
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        std::fs::write(&path, &text).with_context(|| format!("writing {}", path.display()))?;
        info!(unit = %path.display(), bin = %target.bin.display(), "update unit written");
        println!("wrote {}", path.display());
    } else {
        debug!(unit = %path.display(), "update unit unchanged");
        println!("{} unchanged", path.display());
    }
    if std::env::var_os(NO_SYSTEMCTL_ENV).is_some_and(|v| !v.is_empty() && v != "0") {
        info!("{NO_SYSTEMCTL_ENV} set: systemctl skipped");
        println!("systemctl skipped ({NO_SYSTEMCTL_ENV})");
        return Ok(());
    }
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", "--quiet", &format!("{UNIT}.service")])?;
    if now {
        systemctl(&["restart", &format!("{UNIT}.service")])?;
        info!("update unit enabled and (re)started");
        println!("{UNIT} enabled and (re)started (journalctl --user -u {UNIT})");
    } else {
        info!("update unit enabled");
        println!("{UNIT} enabled; starts at next login (or `fastui setup --now`)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_file() {
        let env = vec![("PATH".to_string(), "/home/r/.cargo/bin:/usr/bin".to_string())];
        let t = unit_text(Path::new("/home/r/.cargo/bin/fastui"), &env);
        assert!(t.contains("\nExecStart=/home/r/.cargo/bin/fastui update-listen\n"));
        assert!(t.contains("\nEnvironment=PATH=/home/r/.cargo/bin:/usr/bin\n"));
        assert!(t.contains("\nRestart=on-failure\n"));
        assert!(t.contains("\nWantedBy=default.target\n"));
        assert!(t.contains("\nAfter=network-online.target\n") && t.contains("\nWants=network-online.target\n"));
        let t = unit_text(Path::new("/home/my user/100%/fastui"), &[]);
        assert!(t.contains("ExecStart=\"/home/my user/100%%/fastui\" update-listen\n"));
    }

    #[test]
    fn path_dedups() {
        assert_eq!(unit_path(Some(Path::new("/h/.cargo/bin")), Some(Path::new("/h/.cargo/bin"))), "/h/.cargo/bin:/usr/local/bin:/usr/bin:/bin");
        assert_eq!(unit_path(Some(Path::new("/usr/bin")), None), "/usr/bin:/usr/local/bin:/bin");
    }
}
