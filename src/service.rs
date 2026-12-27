//! Running `thisbe run` in the background, started by the system when the person logs in.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};

use crate::approval::to_hex;
use crate::daemon;
use crate::store::Store;

/// Programs listed here start when the person logs in. Windows shows them in its startup settings.
const WINDOWS_STARTUP: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
/// Windows has no signal that politely ends a program without a window, so a file does it.
const STOP_REQUEST: &str = "stop";

/// Starts the background service, or restarts it if it is running.
///
/// `home` is Thisbe's folder, if it isn't the usual one.
pub fn start(program: &Path, store: &Store, home: Option<&Path>) -> Result<()> {
    let service = Service::new(home)?;
    let program = program.to_str().context("the path to thisbe is not valid text")?;
    if cfg!(target_os = "linux") {
        service.save(&service.systemd_unit(program)?)?;
        systemctl(&["daemon-reload"])?;
        systemctl(&["enable", "--quiet", &service.file_name])?;
        systemctl(&["restart", &service.file_name])
    } else if cfg!(windows) {
        let command = service.windows_command(program);
        let value = ["/v", &service.name, "/t", "REG_SZ", "/d", &command, "/f"];
        run("reg", &[&["add", WINDOWS_STARTUP], &value[..]].concat())?;
        stop_and_wait(store)?;
        service.start_hidden(program)
    } else {
        service.save(&service.launchd_plist(program)?)?;
        let domain = launchd_domain()?;
        let _ = run("launchctl", &["bootout", &format!("{domain}/{}", service.name)]);
        let file = service
            .file
            .to_str()
            .context("the service file's path is not valid text")?;
        // The old service may take a moment to go away.
        let mut result = run("launchctl", &["bootstrap", &domain, file]);
        for _ in 0..20 {
            if result.is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
            result = run("launchctl", &["bootstrap", &domain, file]);
        }
        result
    }
}

/// Stops the background service and keeps it from starting again. Returns false if there is none.
pub fn stop(store: &Store) -> Result<bool> {
    let service = Service::new(None)?;
    if cfg!(windows) {
        let value = [WINDOWS_STARTUP, "/v", &service.name];
        if run("reg", &[&["query"], &value[..]].concat()).is_err() {
            return Ok(false);
        }
        run("reg", &[&["delete"], &value[..], &["/f"]].concat())?;
        stop_and_wait(store)?;
        return Ok(true);
    }
    if !service.file.exists() {
        return Ok(false);
    }
    if cfg!(target_os = "linux") {
        systemctl(&["disable", "--quiet", "--now", &service.file_name])?;
    } else {
        // Fails if it isn't loaded, which is what we want anyway.
        let _ = run(
            "launchctl",
            &["bootout", &format!("{}/{}", launchd_domain()?, service.name)],
        );
    }
    fs::remove_file(&service.file)?;
    if cfg!(target_os = "linux") {
        systemctl(&["daemon-reload"])?;
    }
    Ok(true)
}

fn stop_and_wait(store: &Store) -> Result<()> {
    let mut tries = 0;
    while daemon::is_running(store)? {
        // Again each time, because a program that is just starting ignores older requests.
        store.write_bytes(Path::new(STOP_REQUEST), b"")?;
        tries += 1;
        ensure!(tries < 40, "Thisbe is still running; try again");
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    Ok(())
}

/// Finishes when `thisbe stop` or `thisbe start` asks this program to end. Only used on Windows.
pub async fn stop_requested(store: &Store) {
    let file = store.path(STOP_REQUEST);
    let _ = fs::remove_file(&file);
    while !file.exists() {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    let _ = fs::remove_file(&file);
}

struct Service {
    name: String,
    file_name: String,
    file: PathBuf,
    /// Set if this copy uses its own folder, which then also gets its own service.
    home: Option<String>,
}

impl Service {
    fn new(home: Option<&Path>) -> Result<Self> {
        let home = home.map(|h| h.as_os_str().to_owned());
        let home = home.or_else(|| std::env::var_os("THISBE_HOME").filter(|h| !h.is_empty()));
        let home = home.map(|h| absolute(&h)).transpose()?;
        let suffix = home
            .as_ref()
            .map(|h| format!("-{}", &to_hex(&Sha256::digest(h))[..8]))
            .unwrap_or_default();
        let dirs = directories::BaseDirs::new().context("could not find your home folder")?;
        let (name, file_name, folder) = if cfg!(target_os = "linux") {
            let name = format!("thisbe{suffix}");
            (
                name.clone(),
                format!("{name}.service"),
                dirs.config_dir().join("systemd/user"),
            )
        } else if cfg!(target_os = "macos") {
            let name = format!("io.github.nypoet.thisbe{suffix}");
            (
                name.clone(),
                format!("{name}.plist"),
                dirs.home_dir().join("Library/LaunchAgents"),
            )
        } else if cfg!(windows) {
            // This one is an entry in the registry, not a file.
            (format!("Thisbe{suffix}"), String::new(), PathBuf::new())
        } else {
            bail!("running in the background is not supported on this system yet; keep `thisbe run` open");
        };
        Ok(Service {
            file: folder.join(&file_name),
            name,
            file_name,
            home,
        })
    }

    fn save(&self, content: &str) -> Result<()> {
        fs::create_dir_all(self.file.parent().expect("has a folder"))?;
        fs::write(&self.file, content).with_context(|| format!("could not write {}", self.file.display()))
    }

    /// What Windows runs when the person logs in. Paths can't contain quotes there.
    fn windows_command(&self, program: &str) -> String {
        let home = self.home.as_deref().map(|home| home.trim_end_matches('\\'));
        let home = home.map(|home| format!(" --home \"{home}\"")).unwrap_or_default();
        format!("\"{program}\" start{home}")
    }

    /// Windows opens a window for a program like this one, and for every git it runs, unless it is
    /// started hidden. PowerShell can do that, and also keeps it apart from whoever waits for our output.
    fn start_hidden(&self, program: &str) -> Result<()> {
        let script = "Start-Process -FilePath $env:THISBE_PROGRAM -ArgumentList run -WindowStyle Hidden";
        let mut command = Command::new("powershell");
        command.args(["-NoProfile", "-NonInteractive", "-Command", script]);
        command.env("THISBE_PROGRAM", program);
        if let Some(home) = &self.home {
            command.env("THISBE_HOME", home);
        }
        let output = command.output().context("could not run PowerShell")?;
        let error = String::from_utf8_lossy(&output.stderr);
        ensure!(
            output.status.success(),
            "PowerShell could not start Thisbe: {}",
            error.trim()
        );
        Ok(())
    }

    fn systemd_unit(&self, program: &str) -> Result<String> {
        let quote = |text: &str| -> Result<String> {
            ensure!(!text.contains(['\n', '\r']), "a path contains a line break");
            let escaped = text.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%");
            Ok(format!("\"{escaped}\""))
        };
        let home = match &self.home {
            Some(home) => format!("Environment={}\n", quote(&format!("THISBE_HOME={home}"))?),
            None => String::new(),
        };
        // In the program's path, a dollar sign would start a variable.
        let program = quote(program)?.replace('$', "$$");
        Ok(format!(
            "[Unit]\nDescription=Thisbe agent status sharing\n\n\
             [Service]\nExecStart={program} run\n{home}Restart=on-failure\nRestartSec=10\nNoNewPrivileges=true\n\n\
             [Install]\nWantedBy=default.target\n"
        ))
    }

    fn launchd_plist(&self, program: &str) -> Result<String> {
        let escape = |text: &str| {
            text.replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
        };
        let home = match &self.home {
            Some(home) => format!(
                "  <key>EnvironmentVariables</key>\n  <dict><key>THISBE_HOME</key><string>{}</string></dict>\n",
                escape(home)
            ),
            None => String::new(),
        };
        Ok(format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{}</string>
  <key>ProgramArguments</key>
  <array><string>{}</string><string>run</string></array>
{home}  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <key>ThrottleInterval</key><integer>10</integer>
</dict>
</plist>
"#,
            escape(&self.name),
            escape(program)
        ))
    }
}

fn absolute(path: &OsStr) -> Result<String> {
    let path = std::path::absolute(path)?;
    Ok(path.to_str().context("THISBE_HOME is not valid text")?.to_owned())
}

fn launchd_domain() -> Result<String> {
    let output = Command::new("id")
        .arg("-u")
        .output()
        .context("could not run id")?;
    Ok(format!("gui/{}", String::from_utf8(output.stdout)?.trim()))
}

fn systemctl(arguments: &[&str]) -> Result<()> {
    run("systemctl", &[&["--user"], arguments].concat())
        .context("could not use systemd; if this system does not have it, keep `thisbe run` open")
}

fn run(program: &str, arguments: &[&str]) -> Result<()> {
    let output = Command::new(program)
        .args(arguments)
        .output()
        .with_context(|| format!("could not run {program}"))?;
    let error = String::from_utf8_lossy(&output.stderr);
    ensure!(
        output.status.success(),
        "{program} {}: {}",
        arguments.join(" "),
        error.trim()
    );
    Ok(())
}
