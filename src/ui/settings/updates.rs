//! A user-initiated release check. No timers or background checks.
pub enum Release {
    Current,
    Available(String),
}

pub type Result = std::result::Result<Release, String>;
pub type Completion = Box<dyn FnOnce(Result)>;

/// Checks off the main thread and passes the result to `done` on the checking thread.
pub fn start(done: impl FnOnce(Result) + Send + 'static) {
    std::thread::spawn(move || done(latest()));
}

fn latest() -> Result {
    let response = std::process::Command::new("/usr/bin/curl")
        .args([
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--max-time",
            "10",
            "--header",
            "Accept: application/vnd.github+json",
            "--user-agent",
            "Rift-update-check",
            "https://api.github.com/repos/acsandmann/rift/releases/latest",
        ])
        .output()
        .map_err(|error| {
            tracing::warn!(%error, "Could not run curl");
            "Couldn’t connect. Check your internet connection and try again.".to_string()
        })?;
    if !response.status.success() {
        tracing::warn!(stderr = %String::from_utf8_lossy(&response.stderr), "Update check failed");
        return Err("Couldn’t check for updates. Check your connection and try again.".into());
    }
    let release: serde_json::Value = serde_json::from_slice(&response.stdout)
        .inspect_err(|error| tracing::warn!(%error, "Invalid release response"))
        .map_err(|_| "The release service returned an unexpected response.".to_string())?;
    let tag = release["tag_name"]
        .as_str()
        .ok_or_else(|| "No release version was returned.".to_string())?;
    let latest = tag.trim_start_matches('v');
    let running = env!("CARGO_PKG_VERSION");
    if latest == running {
        Ok(Release::Current)
    } else {
        Ok(Release::Available(latest.to_owned()))
    }
}
