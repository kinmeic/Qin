use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};

use crate::update::{privilege_helper, trusted_root_executable};

const SYSTEM_PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin:/usr/local/bin";

type PackageArgs = &'static [&'static str];
type PackageManager = (&'static str, Option<PackageArgs>, PackageArgs);

struct Installer {
    program: PathBuf,
    refresh: Option<PackageArgs>,
    install: PackageArgs,
    system: bool,
}

pub fn install_tmux(dry_run: bool) -> Result<PathBuf> {
    if dry_run {
        bail!(
            "tmux is required for reconnection and --dry-run prevents installation. Use qin tui --local --dry-run to open the foreground interface."
        );
    }
    let installer = select_installer().context(
        "No supported package manager found for tmux. Install tmux manually or use qin tui --local",
    )?;
    let root = is_root();
    let helper = if installer.system && !root {
        Some(privilege_helper().context(
            "Installing tmux requires administrator privileges. Install tmux manually or use qin tui --local",
        )?)
    } else {
        None
    };
    let manager = installer
        .program
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let privilege = if installer.system && !root {
        " (administrator privileges required)"
    } else {
        ""
    };
    // This approval is independent of the agent's --yes and approval mode.
    eprint!("tmux is required for reconnection. Install tmux using {manager}{privilege}? [y/N] ");
    io::stderr().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        bail!("tmux installation declined. Use qin tui --local for a foreground session.");
    }

    for args in installer.refresh.into_iter().chain([installer.install]) {
        let mut command = match &helper {
            Some(helper) => {
                let mut command = Command::new(helper);
                command.arg(&installer.program);
                command
            }
            None => Command::new(&installer.program),
        };
        command.args(args).current_dir("/").env_clear();
        for name in ["TERM", "LANG", "LC_ALL", "LC_CTYPE"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        if installer.system {
            command.env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin");
        } else {
            for name in ["PATH", "HOME", "USER", "LOGNAME", "SHELL", "TMPDIR"] {
                if let Some(value) = std::env::var_os(name) {
                    command.env(name, value);
                }
            }
        }
        let status = command
            .status()
            .with_context(|| format!("Unable to run {manager} to install tmux"))?;
        ensure!(
            status.success(),
            "{manager} failed while installing tmux ({status})"
        );
    }

    let located = if installer.system {
        system_executable("tmux")
    } else {
        installer
            .program
            .parent()
            .map(|directory| directory.join("tmux"))
            .filter(|path| is_executable(path))
            .or_else(|| path_executable("tmux"))
    };
    located.context("The package manager finished, but Qin could not find the tmux executable")
}

fn select_installer() -> Option<Installer> {
    if cfg!(target_os = "macos") {
        if is_root() {
            return None;
        }
        let brew = path_executable("brew").or_else(|| {
            ["/opt/homebrew/bin/brew", "/usr/local/bin/brew"]
                .into_iter()
                .map(PathBuf::from)
                .find(|path| is_executable(path))
        })?;
        return Some(Installer {
            program: brew,
            refresh: None,
            install: &["install", "tmux"],
            system: false,
        });
    }
    if !cfg!(target_os = "linux") {
        return None;
    }
    let managers: &[PackageManager] = &[
        ("apk", None, &["add", "tmux"]),
        ("opkg", Some(&["update"]), &["install", "tmux"]),
        ("apt-get", Some(&["update"]), &["install", "-y", "tmux"]),
        ("dnf", None, &["install", "-y", "tmux"]),
        ("yum", None, &["install", "-y", "tmux"]),
        ("pacman", None, &["-S", "--needed", "--noconfirm", "tmux"]),
        ("zypper", None, &["--non-interactive", "install", "tmux"]),
    ];
    managers.iter().find_map(|&(name, refresh, install)| {
        system_executable(name).map(|program| Installer {
            program,
            refresh,
            install,
            system: true,
        })
    })
}

pub fn system_executable(name: &str) -> Option<PathBuf> {
    std::env::split_paths(SYSTEM_PATH)
        .map(|directory| directory.join(name))
        .find(|path| trusted_root_executable(path))
}

fn path_executable(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join(name))
        .find(|path| is_executable(path))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    path.metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

pub fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}
