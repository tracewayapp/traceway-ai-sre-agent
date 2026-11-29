//! `service`: register the supervisor with the operating system so it
//! starts at login and comes back after a kill or a reboot. launchd on
//! macOS, a systemd user unit on Linux.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::config::{Config, home_dir};
use crate::exec::Cmd;

pub const LABEL: &str = "com.tracewayapp.sre-agent";
pub const UNIT: &str = "traceway-sre-agent.service";

pub struct ServiceSpec {
    pub exe: PathBuf,
    pub config: PathBuf,
    pub log_file: PathBuf,
    pub path_env: String,
    pub home: PathBuf,
}

impl ServiceSpec {
    pub fn from_config(config_path: &Path, cfg: &Config) -> Result<ServiceSpec> {
        Ok(ServiceSpec {
            exe: std::env::current_exe().context("cannot find my own executable")?,
            config: config_path
                .canonicalize()
                .with_context(|| format!("cannot resolve {}", config_path.display()))?,
            log_file: cfg.runtime.log_dir.join("service.log"),
            // Service managers start with a bare PATH. Capture this shell's,
            // so claude, codex, gh and traceway are still found.
            path_env: std::env::var("PATH").unwrap_or_default(),
            home: home_dir(),
        })
    }
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn launchd_plist(spec: &ServiceSpec) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>--config</string>
    <string>{config}</string>
    <string>supervise</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ThrottleInterval</key>
  <integer>30</integer>
  <key>ProcessType</key>
  <string>Background</string>
  <key>WorkingDirectory</key>
  <string>{home}</string>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key>
    <string>{path}</string>
    <key>HOME</key>
    <string>{home}</string>
  </dict>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#,
        label = LABEL,
        exe = xml(&spec.exe.to_string_lossy()),
        config = xml(&spec.config.to_string_lossy()),
        home = xml(&spec.home.to_string_lossy()),
        path = xml(&spec.path_env),
        log = xml(&spec.log_file.to_string_lossy()),
    )
}

fn systemd_quote(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

pub fn systemd_unit(spec: &ServiceSpec) -> String {
    format!(
        r#"[Unit]
Description=Traceway SRE agent
After=network-online.target
Wants=network-online.target

[Service]
ExecStart={exe} --config {config} supervise
Restart=always
RestartSec=10
Environment={path}
WorkingDirectory={home}
StandardOutput=append:{log}
StandardError=append:{log}

[Install]
WantedBy=default.target
"#,
        exe = systemd_quote(&spec.exe.to_string_lossy()),
        config = systemd_quote(&spec.config.to_string_lossy()),
        path = systemd_quote(&format!("PATH={}", spec.path_env)),
        home = spec.home.display(),
        log = spec.log_file.display(),
    )
}

fn plist_path() -> PathBuf {
    home_dir()
        .join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist"))
}

fn unit_path() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home_dir().join(".config"))
        .join("systemd/user")
        .join(UNIT)
}

fn launchd_domain() -> String {
    // SAFETY: getuid has no failure modes.
    format!("gui/{}", unsafe { libc::getuid() })
}

/// The definition for this platform, and where it is installed.
pub fn definition(spec: &ServiceSpec) -> Result<(PathBuf, String)> {
    if cfg!(target_os = "macos") {
        Ok((plist_path(), launchd_plist(spec)))
    } else if cfg!(target_os = "linux") {
        Ok((unit_path(), systemd_unit(spec)))
    } else {
        bail!(
            "service install supports macOS and Linux. Run `supervise` under your own process manager"
        )
    }
}

pub async fn install(spec: &ServiceSpec, print_only: bool) -> Result<()> {
    let (path, text) = definition(spec)?;
    if print_only {
        println!("# would be written to {}\n{text}", path.display());
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Some(parent) = spec.log_file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, text).with_context(|| format!("cannot write {}", path.display()))?;
    println!("Wrote {}", path.display());

    if cfg!(target_os = "macos") {
        let domain = launchd_domain();
        // Replace a previous install. Failing here just means there was none.
        let _ = Cmd::new("launchctl")
            .args(["bootout", &format!("{domain}/{LABEL}")])
            .run()
            .await;
        Cmd::new("launchctl")
            .args(["bootstrap", &domain])
            .arg(&path)
            .run_ok()
            .await
            .context("launchctl could not load the service")?;
        println!("Loaded {LABEL}. It starts now, at every login, and again after any kill.");
    } else {
        Cmd::new("systemctl")
            .args(["--user", "daemon-reload"])
            .run_ok()
            .await?;
        Cmd::new("systemctl")
            .args(["--user", "enable", UNIT])
            .run_ok()
            .await
            .context("systemctl could not enable the service")?;
        // Not `enable --now`: starting a unit that is already running does
        // nothing, so a second install would leave the old PATH and config
        // in use. A restart also starts a unit that is not running yet.
        Cmd::new("systemctl")
            .args(["--user", "restart", UNIT])
            .run_ok()
            .await
            .context("systemctl could not start the service")?;
        println!("Enabled {UNIT}. It restarts after any kill.");
        println!("To keep it running while you are logged out: loginctl enable-linger $USER");
    }
    println!("Logs: {}", spec.log_file.display());
    Ok(())
}

pub async fn uninstall() -> Result<()> {
    if cfg!(target_os = "macos") {
        let path = plist_path();
        let _ = Cmd::new("launchctl")
            .args(["bootout", &format!("{}/{LABEL}", launchd_domain())])
            .run()
            .await;
        if path.exists() {
            std::fs::remove_file(&path)?;
            println!("Removed {}", path.display());
        } else {
            println!("Nothing installed at {}", path.display());
        }
    } else if cfg!(target_os = "linux") {
        let path = unit_path();
        let _ = Cmd::new("systemctl")
            .args(["--user", "disable", "--now", UNIT])
            .run()
            .await;
        if path.exists() {
            std::fs::remove_file(&path)?;
            println!("Removed {}", path.display());
        } else {
            println!("Nothing installed at {}", path.display());
        }
        let _ = Cmd::new("systemctl")
            .args(["--user", "daemon-reload"])
            .run()
            .await;
    } else {
        bail!("service uninstall supports macOS and Linux");
    }
    Ok(())
}

pub async fn status() -> Result<()> {
    if cfg!(target_os = "macos") {
        let out = Cmd::new("launchctl")
            .args(["print", &format!("{}/{LABEL}", launchd_domain())])
            .run()
            .await?;
        if !out.ok() {
            println!("{LABEL} is not installed. Run: traceway-sre-agent service install");
            return Ok(());
        }
        for line in out.stdout.lines() {
            let line = line.trim();
            if ["state =", "pid =", "last exit code =", "runs ="]
                .iter()
                .any(|k| line.starts_with(k))
            {
                println!("{line}");
            }
        }
    } else if cfg!(target_os = "linux") {
        let out = Cmd::new("systemctl")
            .args(["--user", "status", "--no-pager", UNIT])
            .run()
            .await?;
        print!("{}{}", out.stdout, out.stderr);
    } else {
        bail!("service status supports macOS and Linux");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> ServiceSpec {
        ServiceSpec {
            exe: "/usr/local/bin/traceway-sre-agent".into(),
            config: "/Users/me/My Configs/sre & co.yaml".into(),
            log_file: "/Users/me/.local/state/traceway-sre-agent/logs/service.log".into(),
            path_env: "/opt/homebrew/bin:/usr/bin".into(),
            home: "/Users/me".into(),
        }
    }

    #[test]
    fn plist_runs_the_supervisor_and_keeps_it_alive() {
        let plist = launchd_plist(&spec());
        assert!(plist.contains("<string>supervise</string>"));
        assert!(plist.contains("<key>KeepAlive</key>\n  <true/>"));
        assert!(plist.contains("<string>/Users/me/My Configs/sre &amp; co.yaml</string>"));
        assert!(plist.contains("<string>/opt/homebrew/bin:/usr/bin</string>"));
    }

    #[test]
    fn unit_restarts_always() {
        let unit = systemd_unit(&spec());
        assert!(unit.contains("Restart=always"));
        assert!(unit.contains(
            "ExecStart=\"/usr/local/bin/traceway-sre-agent\" --config \"/Users/me/My Configs/sre & co.yaml\" supervise"
        ));
        assert!(unit.contains("Environment=\"PATH=/opt/homebrew/bin:/usr/bin\""));
    }
}
