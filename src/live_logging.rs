//! Opt-in launch of the user's own installed Forever Logs Uploader / Warcraft Logs desktop client, for live
//! combat logging. The companion never downloads, installs, or configures either app, and there is no public
//! upload API to call instead: the user points Settings at their own local install once, via a native file
//! picker, and "Launch" starts that exact path with no arguments -- the same as double-clicking it. Signing
//! in and turning on live logging happens inside the official app itself; see [`FOREVER_LOGS_UPLOADER_URL`]
//! and [`WARCRAFT_LOGS_CLIENT_URL`] for where to get it if it isn't installed yet.

use std::path::Path;

use anyhow::{Context as _, Result};

/// Official download page for the Forever Logs Uploader (Forever live logging).
pub const FOREVER_LOGS_UPLOADER_URL: &str = "https://foreverlogs.gg/live-log-uploader";
/// Official download page for the Warcraft Logs desktop client (live logging, and manual uploads of saved
/// combat log files).
pub const WARCRAFT_LOGS_CLIENT_URL: &str = "https://www.warcraftlogs.com/client/download";

/// Don't pass a document, shortcut or URL to the system opener at login.
pub fn is_launchable(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let Ok(meta) = std::fs::metadata(path) else { return false };
    #[cfg(target_os = "macos")]
    if meta.is_dir() {
        return path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
            && path.join("Contents/Info.plist").is_file();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(windows)]
    {
        meta.is_file() && path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    }
}

fn startup_paths(settings: &crate::state::Settings) -> impl Iterator<Item = &Path> {
    let forever =
        settings.forever_logs_uploader_path.as_deref().filter(|_| settings.start_forever_logs);
    let warcraft =
        settings.warcraft_logs_client_path.as_deref().filter(|_| settings.start_warcraft_logs);
    forever.into_iter().chain(warcraft.filter(move |path| Some(*path) != forever))
}

pub(crate) fn launch_configured(settings: &crate::state::Settings) {
    for path in startup_paths(settings) {
        if let Err(err) = launch(path) {
            tracing::warn!("Live logging client: {err:#}");
        }
    }
}

/// Launches `path` once, exactly as a double-click would: no shell, no arguments beyond what the app itself
/// defaults to. Errors instead of launching if `path` no longer validates, rather than guessing at one.
pub fn launch(path: &Path) -> Result<()> {
    anyhow::ensure!(
        is_launchable(path),
        "{} no longer exists; choose it again in Settings",
        path.display()
    );
    #[cfg(target_os = "macos")]
    if path.is_dir() {
        return open::that_detached(path).with_context(|| format!("launching {}", path.display()));
    }
    let mut child = std::process::Command::new(path)
        .spawn()
        .with_context(|| format!("launching {}", path.display()))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_path_is_not_launchable() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_launchable(&dir.path().join("does-not-exist.exe")));
    }

    #[test]
    fn documents_are_not_launchable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("WoWCombatLog.txt");
        std::fs::write(&path, b"").unwrap();
        assert!(!is_launchable(&path));
    }

    #[test]
    fn startup_requires_separate_consent_and_does_not_launch_the_same_app_twice() {
        let mut settings = crate::state::Settings {
            forever_logs_uploader_path: Some("Forever.exe".into()),
            warcraft_logs_client_path: Some("Warcraft.exe".into()),
            ..Default::default()
        };
        assert_eq!(startup_paths(&settings).count(), 0);
        settings.start_warcraft_logs = true;
        assert!(startup_paths(&settings).eq([Path::new("Warcraft.exe")]));
        settings.start_forever_logs = true;
        assert_eq!(startup_paths(&settings).count(), 2);
        settings.warcraft_logs_client_path.clone_from(&settings.forever_logs_uploader_path);
        assert!(startup_paths(&settings).eq([Path::new("Forever.exe")]));
    }

    #[test]
    fn a_plain_directory_is_never_launchable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Not An App");
        std::fs::create_dir(&path).unwrap();
        assert!(!is_launchable(&path));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn an_app_bundle_directory_is_launchable_only_on_macos() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Warcraft Logs Client.app");
        std::fs::create_dir_all(path.join("Contents")).unwrap();
        std::fs::write(path.join("Contents/Info.plist"), b"").unwrap();
        assert!(is_launchable(&path));
    }

    /// Verifies the actual launch mechanism end to end against a throwaway executable, since the real
    /// Forever Logs Uploader / Warcraft Logs client aren't installed in this environment: `launch` must
    /// spawn it detached (no blocking, no shell wrapper) and let it run to completion on its own.
    #[test]
    #[cfg(unix)]
    fn launch_spawns_a_throwaway_executable_detached() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran.marker");
        let script = dir.path().join("Test Uploader");
        std::fs::write(&script, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();

        launch(&script).unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !marker.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(marker.exists(), "launch() should have run the throwaway script");
    }

    #[test]
    fn launch_refuses_a_missing_path_without_spawning_anything() {
        let dir = tempfile::tempdir().unwrap();
        let err = launch(&dir.path().join("ghost.exe")).unwrap_err();
        assert!(err.to_string().contains("no longer exists"));
    }
}
