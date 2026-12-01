use std::ffi::{OsStr, OsString};
use std::io::{self, IsTerminal};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use crate::config::ConfigPathResolver;
use crate::tui_install::{install_tmux, is_root, system_executable};

// Keep startup errors visible in the pane even if qin exits before drawing.
// All paths and flags are passed as positional arguments to this fixed script.
const RUN_PANE: &str = r#"
workdir=$1
shift
if cd -- "$workdir" && "$@"; then
    exit 0
fi
printf '\nQin stopped with an error. Press Enter to close this session.\n'
read -r ignored
exit 1
"#;

pub fn attach(
    explicit_config: Option<PathBuf>,
    assume_yes: bool,
    dry_run: bool,
    quiet: bool,
    verbose: bool,
) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("qin tui requires an interactive terminal on stdin and stdout")
    }

    let has_explicit_config = explicit_config.is_some();
    let resolver = ConfigPathResolver::new(explicit_config, false)?;
    let config_path: PathBuf = resolver.config_path().components().collect();
    let mut identity = Sha256::new();
    identity.update(resolver.scope().label());
    identity.update([u8::from(dry_run)]);
    identity.update(config_path.as_os_str().as_bytes());
    let socket = format!("qin-{}", &hex::encode(identity.finalize())[..32]);
    let cwd = std::env::current_dir().context("Unable to determine the TUI working directory")?;
    let qin = std::env::current_exe().context("Unable to locate the qin executable")?;

    // tmux atomically creates or attaches and detaches the previous client.
    // Its private, per-user socket is at a stable path across SSH logins.
    let launch = |program: &OsStr| {
        let mut tmux = Command::new(program);
        tmux.env("TMUX_TMPDIR", "/tmp")
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .args(["-u", "-L", &socket, "-f", "/dev/null"])
            .args(["new-session", "-ADE", "-s", "qin", "-n", "qin"])
            .args(["/bin/sh", "-c", RUN_PANE, "qin-tui"])
            .arg(tmux_arg(cwd.as_os_str().to_owned()))
            .arg(tmux_arg(qin.as_os_str().to_owned()))
            .args(["tui", "--local"]);
        if has_explicit_config {
            tmux.arg("--config")
                .arg(tmux_arg(resolver.config_path().as_os_str().to_owned()));
        }
        for (enabled, flag) in [
            (assume_yes, "--yes"),
            (dry_run, "--dry-run"),
            (quiet, "--quiet"),
            (verbose, "--verbose"),
        ] {
            if enabled {
                tmux.arg(flag);
            }
        }

        tmux.exec()
    };
    let error = if is_root() {
        match system_executable("tmux") {
            Some(program) => launch(program.as_os_str()),
            None => io::Error::from(io::ErrorKind::NotFound),
        }
    } else {
        launch(OsStr::new("tmux"))
    };
    let error = if error.kind() == io::ErrorKind::NotFound {
        let program = install_tmux(dry_run)?;
        launch(program.as_os_str())
    } else {
        error
    };
    Err(error).context("Unable to start the tmux client for qin tui")
}

fn tmux_arg(arg: OsString) -> OsString {
    let mut bytes = arg.into_vec();
    if bytes.last() == Some(&b';') {
        // tmux treats an argv ending in a bare semicolon as a command separator.
        bytes.insert(bytes.len() - 1, b'\\');
    }
    OsString::from_vec(bytes)
}
