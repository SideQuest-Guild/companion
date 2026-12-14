//! Downloading members-only "private app" release assets for this computer: picking the right asset for this
//! OS/arch, saving the verified bytes to the user's Downloads folder, and handing the result to the user.
//! Generic: this module only knows the site's `/api/private-apps` routes and the asset-naming convention
//! release assets share (see the website repo's private-apps contract); it never names a specific product.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::api::PrivateAppAssetDto;

/// Picks the release asset for `os`/`arch` (named the way [`std::env::consts::OS`]/[`std::env::consts::ARCH`]
/// do) from a private app's release assets, preferring the friendliest installer per OS. Assets without an
/// `-<os>-<arch>` segment (e.g. an addon zip bundled in the same release) are never picked.
pub fn pick_asset_for<'a>(
    os: &str,
    arch: &str,
    assets: &'a [PrivateAppAssetDto],
) -> Option<&'a PrivateAppAssetDto> {
    match os {
        "windows" => {
            let setup_suffix = format!("-windows-{arch}-setup.exe");
            assets.iter().find(|a| a.name.ends_with(setup_suffix.as_str())).or_else(|| {
                let zip_suffix = format!("-windows-{arch}.zip");
                assets.iter().find(|a| a.name.ends_with(zip_suffix.as_str()))
            })
        }
        "macos" => assets.iter().find(|a| a.name.ends_with("-macos-universal.zip")),
        "linux" if arch == "x86_64" => {
            assets.iter().find(|a| a.name.ends_with("-linux-x86_64.tar.gz"))
        }
        _ => None,
    }
}

/// [`pick_asset_for`] for this running platform.
pub fn pick_asset(assets: &[PrivateAppAssetDto]) -> Option<&PrivateAppAssetDto> {
    pick_asset_for(std::env::consts::OS, std::env::consts::ARCH, assets)
}

/// A desktop build and its addon need not use the same version.
pub(crate) fn pick_addon<'a>(
    slug: &str,
    assets: &'a [PrivateAppAssetDto],
) -> Option<&'a PrivateAppAssetDto> {
    let prefix = format!("{slug}-addon-");
    assets.iter().find(|asset| {
        asset
            .name
            .strip_prefix(&prefix)
            .and_then(|s| s.strip_suffix(".zip"))
            .is_some_and(|version| semver::Version::parse(version).is_ok())
    })
}

/// Saves `bytes` under `asset_name` in the user's Downloads folder, overwriting any previous download of the
/// same name.
pub fn save_to_downloads(asset_name: &str, bytes: &[u8]) -> Result<PathBuf> {
    let dirs = directories::UserDirs::new().context("no home directory to find Downloads in")?;
    let downloads = dirs.download_dir().context("no Downloads folder on this system")?;
    std::fs::create_dir_all(downloads)
        .with_context(|| format!("creating {}", downloads.display()))?;
    let path = downloads.join(asset_name);
    std::fs::write(&path, bytes).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// Hands the saved download to the user. On Windows a `-setup.exe` is launched directly, the same as
/// double-clicking it, so its own installer UI takes over; everywhere else (and for any other file) the file
/// manager opens on its folder -- `open` has no cross-platform "select this file" API, so this matches the
/// existing "Open logs"/"Open config folder" buttons in Settings.
pub fn reveal_or_launch(path: &Path) {
    #[cfg(target_os = "windows")]
    {
        if path.extension().and_then(|e| e.to_str()) == Some("exe") {
            if let Err(err) = open::that_detached(path) {
                tracing::warn!("could not launch {}: {err}", path.display());
            }
            return;
        }
    }
    let Some(parent) = path.parent() else { return };
    if let Err(err) = open::that(parent) {
        tracing::warn!("could not open {}: {err}", parent.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asset(name: &str) -> PrivateAppAssetDto {
        PrivateAppAssetDto { name: name.to_owned(), size: 1, sha256: "deadbeef".to_owned() }
    }

    #[test]
    fn private_addon_matches_only_its_app_and_has_an_independent_version() {
        let assets = [
            asset("another-addon-1.0.0.zip"),
            asset("example-app-2.0.0-windows-x86_64.zip"),
            asset("example-addon-../other.zip"),
            asset("example-addon-0.2.0.zip"),
        ];
        assert_eq!(pick_addon("example", &assets).unwrap().name, "example-addon-0.2.0.zip");
        assert!(pick_addon("absent", &assets).is_none());
    }

    #[test]
    fn picks_windows_setup_over_bare_zip() {
        let assets = vec![
            asset("example-app-1.2.0-windows-x86_64.zip"),
            asset("example-app-1.2.0-windows-x86_64-setup.exe"),
            asset("example-app-1.2.0-macos-universal.zip"),
        ];
        let picked = pick_asset_for("windows", "x86_64", &assets).expect("a windows asset");
        assert_eq!(picked.name, "example-app-1.2.0-windows-x86_64-setup.exe");
    }

    #[test]
    fn falls_back_to_windows_zip_without_a_setup() {
        let assets = vec![asset("example-app-1.2.0-windows-aarch64.zip")];
        let picked = pick_asset_for("windows", "aarch64", &assets).expect("a windows asset");
        assert_eq!(picked.name, "example-app-1.2.0-windows-aarch64.zip");
    }

    #[test]
    fn picks_macos_universal_zip() {
        let assets = vec![
            asset("example-app-1.2.0-windows-x86_64-setup.exe"),
            asset("example-app-1.2.0-macos-universal.zip"),
        ];
        let picked = pick_asset_for("macos", "aarch64", &assets).expect("a macos asset");
        assert_eq!(picked.name, "example-app-1.2.0-macos-universal.zip");
    }

    #[test]
    fn picks_linux_x86_64_tarball_only() {
        let assets = vec![asset("example-app-1.2.0-linux-x86_64.tar.gz")];
        assert!(pick_asset_for("linux", "x86_64", &assets).is_some());
        // No aarch64 Linux build in the contract's naming convention.
        assert!(pick_asset_for("linux", "aarch64", &assets).is_none());
    }

    #[test]
    fn ignores_assets_without_an_os_arch_segment() {
        let assets = vec![asset("example-addon-1.0.0.zip"), asset("SHA256SUMS.txt")];
        assert!(pick_asset_for("windows", "x86_64", &assets).is_none());
        assert!(pick_asset_for("macos", "universal", &assets).is_none());
        assert!(pick_asset_for("linux", "x86_64", &assets).is_none());
    }

    #[test]
    fn unknown_platform_picks_nothing() {
        let assets = vec![asset("example-app-1.2.0-windows-x86_64-setup.exe")];
        assert!(pick_asset_for("freebsd", "x86_64", &assets).is_none());
    }
}
