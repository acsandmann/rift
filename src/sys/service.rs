//! Rift's launchd service.
use std::{env, io};

use cgs::service::{Definition, Service, find_program};
use clap::Subcommand;

use super::updates::APP;

pub const SERVICE: Service = Service("git.acsandmann.rift");

#[derive(Subcommand)]
pub enum ServiceCommands {
    /// Install the background service for your account
    Install,
    /// Remove the stopped service from your account
    Uninstall,
    /// Start Rift in the background
    Start,
    /// Stop Rift and leave the service installed
    Stop,
    /// Restart Rift after an update or a change to Accessibility access
    Restart,
}

pub fn handle_service_command(cmd: &ServiceCommands) -> Result<&'static str, String> {
    let (result, done, action) = match cmd {
        ServiceCommands::Install => (
            definition().and_then(|definition| SERVICE.install(&definition)),
            "Service installed.",
            "install",
        ),
        ServiceCommands::Uninstall => (SERVICE.uninstall(), "Service uninstalled.", "uninstall"),
        ServiceCommands::Start => (SERVICE.start(definition()), "Service started.", "start"),
        ServiceCommands::Stop => (SERVICE.stop(), "Service stopped.", "stop"),
        ServiceCommands::Restart => {
            (SERVICE.restart(definition()), "Service restarted.", "restart")
        }
    };
    result
        .map(|()| done)
        .map_err(|error| format!("Failed to {action} service: {error}"))
}

fn definition() -> io::Result<Definition> {
    let variable =
        |name| env::var(name).map_err(|_| io::Error::other(format!("env {name} not set")));
    let user = variable("USER")?;
    let program = find_program("rift")?;
    Ok(Definition {
        // Homebrew's links survive upgrades.
        program: APP.stable_executable(&program).unwrap_or(program),
        environment: vec![
            ("PATH", variable("PATH")?),
            ("RUST_LOG", "error,warn,info".into()),
        ],
        stdout: format!("/tmp/rift_{user}.out.log").into(),
        stderr: format!("/tmp/rift_{user}.err.log").into(),
        nice: -20,
    })
}
