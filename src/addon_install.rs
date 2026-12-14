//! Installs the addon zip from a [`crate::release::GithubRelease`] into a flavor's
//! `Interface/AddOns` folder. `install_zip` is zip-slip safe: every entry must resolve under
//! `SideQuest/`, with no absolute paths, `..`, or symlinks.

use std::collections::BTreeSet;
use std::io::{Cursor, Read, Seek};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use zip::ZipArchive;

use crate::release::GithubRelease;

/// Download the addon zip from `release` (verifying its checksum) and install it into
/// `flavor_dir/Interface/AddOns`. Returns the installed `.toc` version.
pub async fn install_latest(
    client: &reqwest::Client,
    release: &GithubRelease,
    flavor_dir: &Path,
) -> Result<String> {
    let asset = release
        .assets
        .iter()
        .find(|a| a.name.ends_with(".zip") && a.name != "SHA256SUMS.txt")
        .with_context(|| format!("release {} has no addon zip asset", release.tag))?;
    let bytes = crate::release::download_verified(client, release, &asset.name, &|_| {}).await?;
    install_and_mark(&bytes, &flavor_dir.join("Interface").join("AddOns"))
}

/// Install the zip, then leave the marker that tells a running copy of the version it replaced that an update is
/// waiting (see [`leave_update_marker`]). Returns the installed `.toc` version.
fn install_and_mark(bytes: &[u8], addons_dir: &Path) -> Result<String> {
    let previous = read_installed_version(addons_dir).ok();
    install_zip(bytes, addons_dir)?;
    let installed = read_installed_version(addons_dir)?;
    if let Some(previous) = previous.filter(|previous| *previous != installed)
        && let Err(err) = leave_update_marker(addons_dir, &previous)
    {
        // The update itself worked; the game just won't say so before the next /reload.
        tracing::warn!("could not leave the in-game update notice: {err:#}");
    }
    Ok(installed)
}

/// The game only reads addon files at login and /reload, and an addon can't read files, but it can ask whether a
/// font loads. So the new install gets a copy of one of its fonts at `Media/Updates/<previous version>.ttf`: the
/// still-running previous version looks for that name (Updates.lua) and tells the player to /reload. The new version
/// looks for its own name, which isn't there.
fn leave_update_marker(addons_dir: &Path, previous: &str) -> Result<()> {
    let media = addons_dir.join("SideQuest").join("Media");
    let font = std::fs::read_dir(media.join("Fonts"))
        .context("reading the addon's fonts")?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("ttf")))
        .context("the addon has no font to copy")?;
    let updates = media.join("Updates");
    std::fs::create_dir_all(&updates).with_context(|| format!("creating {}", updates.display()))?;
    let marker = updates.join(format!("{}.ttf", marker_name(previous)));
    std::fs::copy(&font, &marker).with_context(|| format!("writing {}", marker.display()))?;
    Ok(())
}

/// A version as a file name, the same way Updates.lua builds it: anything but ASCII letters, digits, dots, dashes
/// and underscores becomes an underscore.
fn marker_name(version: &str) -> String {
    version
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
        .collect()
}

/// Extract an addon zip (root folder `SideQuest/` containing `SideQuest.toc`) into `addons_dir`.
/// Validates every entry before writing anything; keeps the previous `SideQuest/` as
/// `SideQuest.companion-backup` until the swap succeeds, and restores it on any failure.
pub fn install_zip(bytes: &[u8], addons_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(addons_dir)
        .with_context(|| format!("creating {}", addons_dir.display()))?;
    let mut archive = ZipArchive::new(Cursor::new(bytes)).context("opening the addon zip")?;
    let entries =
        validate_zip_entries(&mut archive, "the addon zip", "the SideQuest/ folder", |root| {
            if root == "SideQuest" { RootPolicy::Keep } else { RootPolicy::Reject }
        })?;
    require_entry(&entries, "SideQuest/SideQuest.toc", "the addon zip")?;

    let staging = tempfile::tempdir_in(addons_dir).context("creating a staging directory")?;
    let mut budget = MAX_EXTRACTED_BYTES;
    extract_zip_entries(&mut archive, &entries, staging.path(), &mut budget)?;

    swap_roots(&[("SideQuest".to_string(), staging.path().join("SideQuest"))], addons_dir)
}

fn read_installed_version(addons_dir: &Path) -> Result<String> {
    let toc = addons_dir.join("SideQuest").join("SideQuest.toc");
    let text =
        std::fs::read_to_string(&toc).with_context(|| format!("reading {}", toc.display()))?;
    for line in text.lines() {
        if let Some(rest) = line.trim().strip_prefix("## Version:") {
            return Ok(rest.trim().to_owned());
        }
    }
    anyhow::bail!("{} has no \"## Version:\" line", toc.display())
}

/// The top-level folders a validated zip entry may resolve under: kept and extracted, silently
/// dropped (present in the official archive but not wanted), or rejected outright.
enum RootPolicy {
    Keep,
    Drop,
    Reject,
}

/// A validated zip entry: safe to extract under its (kept) root folder.
struct ZipEntry {
    index: usize,
    path: PathBuf,
    is_dir: bool,
}

/// Hard-refuses things a correct `enclosed_name()` call can still resolve safely but that a
/// security review should never have to lean on it for: a literal `..` path segment (which,
/// deep enough inside an otherwise-valid root, `enclosed_name` normalizes rather than rejects),
/// a backslash, or a colon (a Windows drive prefix or an NTFS alternate-data-stream marker).
/// None of these ever appear in a legitimate addon zip entry name.
fn reject_unsafe_raw_name(raw_name: &str, label: &str) -> Result<()> {
    if raw_name.contains('\\') {
        anyhow::bail!(
            "{label} entry {raw_name} has an unsafe path (contains a backslash); refusing to install"
        );
    }
    if raw_name.contains(':') {
        anyhow::bail!(
            "{label} entry {raw_name} has an unsafe path (contains a drive letter or \
             alternate-data-stream marker); refusing to install"
        );
    }
    if raw_name.split('/').any(|segment| segment == "..") {
        anyhow::bail!(
            "{label} entry {raw_name} has an unsafe path (contains a \"..\" segment); refusing to install"
        );
    }
    Ok(())
}

/// Validate every entry in `archive`, classifying each by its top-level folder with
/// `classify_root`. No symlinks, no backslashes, colons or `..` segments, and no absolute paths
/// (via `enclosed_name`); every kept entry resolves under an allowed root. Nothing is written to
/// disk; `label` and `reject_hint` only decorate error messages.
fn validate_zip_entries<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    label: &str,
    reject_hint: &str,
    classify_root: impl Fn(&str) -> RootPolicy,
) -> Result<Vec<ZipEntry>> {
    let mut entries = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let file = archive.by_index(i).context("reading a zip entry")?;
        let raw_name = String::from_utf8_lossy(file.name_raw());
        reject_unsafe_raw_name(&raw_name, label)?;
        if file.is_symlink() {
            anyhow::bail!("{label} entry {raw_name} is a symlink; refusing to install");
        }
        let path = file
            .enclosed_name()
            .with_context(|| format!("{label} entry {raw_name} has an unsafe path"))?;
        let root = path
            .components()
            .next()
            .and_then(|part| part.as_os_str().to_str())
            .with_context(|| format!("{label} entry {raw_name} has no valid root"))?;
        match classify_root(root) {
            RootPolicy::Keep => entries.push(ZipEntry { index: i, is_dir: file.is_dir(), path }),
            RootPolicy::Drop => {}
            RootPolicy::Reject => {
                anyhow::bail!("{label} entry {} is outside {reject_hint}", path.display())
            }
        }
    }
    Ok(entries)
}

/// Like [`validate_zip_entries`], but for a zip that must contain exactly one top-level folder
/// whose name isn't known ahead of time. Returns the validated entries and that folder's name, in
/// whichever case the zip used.
fn validate_single_root_zip_entries<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    label: &str,
) -> Result<(Vec<ZipEntry>, String)> {
    let entries = validate_zip_entries(archive, label, "the addon folder", |_| RootPolicy::Keep)?;
    let mut roots = root_names(&entries).into_iter();
    let root = roots.next().with_context(|| format!("{label} has no entries"))?;
    if roots.next().is_some() {
        anyhow::bail!("{label} contains more than one addon folder");
    }
    Ok((entries, root))
}

/// Fail unless some validated entry is exactly `relative`, as a file (e.g. a required `.toc`) --
/// a directory of that name does not satisfy it.
fn require_entry(entries: &[ZipEntry], relative: &str, label: &str) -> Result<()> {
    let wanted = Path::new(relative);
    let mut found_as_dir = false;
    for entry in entries {
        if entry.path.as_path() != wanted {
            continue;
        }
        if entry.is_dir {
            found_as_dir = true;
        } else {
            return Ok(());
        }
    }
    if found_as_dir {
        anyhow::bail!("{label} has {relative} as a directory, not a file; refusing to install");
    }
    anyhow::bail!("{label} has no {relative}; refusing to install")
}

/// The distinct top-level folders among `entries`.
fn root_names(entries: &[ZipEntry]) -> BTreeSet<String> {
    entries
        .iter()
        .filter_map(|entry| entry.path.components().next())
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect()
}

/// A generous bound on the bytes a single install call will write, well above the largest
/// official release (Polestar unpacks to roughly 220 MiB). Zip bombs can declare a tiny
/// compressed size that inflates to far more data than any legitimate addon archive, so this
/// bounds the bytes actually copied out of the archive rather than trusting the entry's
/// declared (attacker-controlled) uncompressed size.
const MAX_EXTRACTED_BYTES: u64 = 600 * 1024 * 1024;

/// Extract every validated `entries` into `staging`, preserving each entry's path under its root.
/// `budget` is decremented by the bytes actually copied and shared across every call for one
/// install, so the whole operation -- not just one entry or one archive -- is bounded.
fn extract_zip_entries<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    entries: &[ZipEntry],
    staging: &Path,
    budget: &mut u64,
) -> Result<()> {
    for entry in entries {
        let dest = staging.join(&entry.path);
        if entry.is_dir {
            std::fs::create_dir_all(&dest)
                .with_context(|| format!("creating {}", dest.display()))?;
            continue;
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let mut file = archive.by_index(entry.index).context("reading a zip entry")?;
        let mut out =
            std::fs::File::create(&dest).with_context(|| format!("creating {}", dest.display()))?;
        let mut limited = std::io::Read::take(&mut file, *budget + 1);
        let copied = std::io::copy(&mut limited, &mut out)
            .with_context(|| format!("writing {}", dest.display()))?;
        if copied > *budget {
            anyhow::bail!(
                "extracting this zip would write more than the {MAX_EXTRACTED_BYTES}-byte limit; refusing to install"
            );
        }
        *budget -= copied;
    }
    Ok(())
}

/// Swap every `(root folder name, staged root directory)` pair into `addons_dir` as a single
/// unit: refuses up front if any destination is a symlink (a local development checkout, left
/// untouched), then backs up and swaps each root in turn. A preexisting `.companion-backup` is
/// never deleted to make room; it blocks the swap instead (see below). If any swap fails, every
/// root already swapped in this call is restored from its backup (or removed, if it had no
/// previous install) before the error is returned, so a failure partway through never leaves a
/// mix of old and new folders on disk.
fn swap_roots(items: &[(String, PathBuf)], addons_dir: &Path) -> Result<()> {
    for (root, _) in items {
        let final_path = addons_dir.join(root);
        if addons_dir.join(format!("{root}.companion-backup")).try_exists()? {
            anyhow::bail!("A previous backup of {root} exists. Move it before installing.");
        }
        if final_path.is_symlink() {
            anyhow::bail!(
                "{} is a symlink (a local development install); refusing to overwrite it",
                final_path.display()
            );
        }
    }

    let mut swapped: Vec<(PathBuf, PathBuf, bool)> = Vec::with_capacity(items.len());
    for (root, staged_root) in items {
        let final_path = addons_dir.join(root);
        // A leftover `.companion-backup` from an earlier run, or anything else, is never deleted
        // here: if it already exists and isn't empty, the rename below fails and the whole
        // install is rolled back instead of silently discarding whatever was in it.
        let backup = addons_dir.join(format!("{root}.companion-backup"));

        let had_existing = final_path.exists();
        if had_existing && let Err(err) = std::fs::rename(&final_path, &backup) {
            restore_swapped_roots(&swapped);
            return Err(err).with_context(|| format!("backing up the existing {root}"));
        }
        match std::fs::rename(staged_root, &final_path) {
            Ok(()) => swapped.push((final_path, backup, had_existing)),
            Err(err) => {
                if had_existing {
                    let _ = std::fs::rename(&backup, &final_path);
                }
                restore_swapped_roots(&swapped);
                return Err(err).with_context(|| format!("installing {root}"));
            }
        }
    }

    for (_, backup, had_existing) in &swapped {
        if *had_existing {
            let _ = std::fs::remove_dir_all(backup);
        }
    }
    Ok(())
}

/// Undo every already-swapped root, newest first: drop the newly installed folder and, if it
/// replaced an existing one, rename the backup back into place.
fn restore_swapped_roots(swapped: &[(PathBuf, PathBuf, bool)]) {
    for (final_path, backup, had_existing) in swapped.iter().rev() {
        let _ = std::fs::remove_dir_all(final_path);
        if *had_existing {
            let _ = std::fs::rename(backup, final_path);
        }
    }
}

/// The two folders the SideQuest Express release zip installs: a Polestar guide pack and the
/// standalone SideQuest Pace addon.
const EXPRESS_ROOTS: [&str; 2] = ["PolestarPack_SideQuestExpress", "SideQuestPace"];

/// Polestar folders the companion never installs even though they ship in the official zip.
const POLESTAR_DROPPED_ROOTS: [&str; 1] = ["Polestar_Recorder"];

/// Install SideQuest Express (a Polestar guide pack plus the standalone SideQuest Pace addon)
/// from `guide`, and Polestar itself from `polestar` when the caller found no existing install
/// (pass `None` to leave an existing Polestar alone). Both zips are fully validated -- safe
/// paths, expected folders only, required `.toc` files present -- before anything is written;
/// every folder from both archives is then swapped into `addons_dir` as one all-or-nothing unit,
/// so a rejected or partially-failed install never leaves Express, Pace or Polestar in a mixed
/// state, and unrelated addons (including an existing `SideQuest` guild install) are left alone.
pub fn install_express(guide: &[u8], polestar: Option<&[u8]>, addons_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(addons_dir)
        .with_context(|| format!("creating {}", addons_dir.display()))?;

    let mut guide_archive =
        ZipArchive::new(Cursor::new(guide)).context("opening the SideQuest Express zip")?;
    let guide_entries = validate_zip_entries(
        &mut guide_archive,
        "the SideQuest Express zip",
        "its PolestarPack_SideQuestExpress/ or SideQuestPace/ folders",
        |root| if EXPRESS_ROOTS.contains(&root) { RootPolicy::Keep } else { RootPolicy::Reject },
    )?;
    require_entry(
        &guide_entries,
        "PolestarPack_SideQuestExpress/PolestarPack_SideQuestExpress.toc",
        "the SideQuest Express zip",
    )?;
    require_entry(&guide_entries, "SideQuestPace/SideQuestPace.toc", "the SideQuest Express zip")?;

    let polestar_prepared = match polestar {
        Some(bytes) => {
            let mut archive =
                ZipArchive::new(Cursor::new(bytes)).context("opening the Polestar zip")?;
            let entries = validate_zip_entries(
                &mut archive,
                "the Polestar zip",
                "the Polestar/ or Polestar_*/ folders",
                |root| {
                    if POLESTAR_DROPPED_ROOTS.contains(&root) {
                        RootPolicy::Drop
                    } else if root == "Polestar" || root.starts_with("Polestar_") {
                        RootPolicy::Keep
                    } else {
                        RootPolicy::Reject
                    }
                },
            )?;
            require_entry(&entries, "Polestar/Polestar.toc", "the Polestar zip")?;
            Some((archive, entries))
        }
        None => None,
    };

    // Both zips are fully validated at this point; only now do we touch disk. Both archives
    // share one extraction budget, so splitting a payload across the two zips can't double it.
    let mut budget = MAX_EXTRACTED_BYTES;
    let guide_staging = tempfile::tempdir_in(addons_dir).context("creating a staging directory")?;
    extract_zip_entries(&mut guide_archive, &guide_entries, guide_staging.path(), &mut budget)?;
    let mut items: Vec<(String, PathBuf)> = EXPRESS_ROOTS
        .iter()
        .map(|root| (root.to_string(), guide_staging.path().join(root)))
        .collect();

    let polestar_staging = match polestar_prepared {
        Some((mut archive, entries)) => {
            let staging =
                tempfile::tempdir_in(addons_dir).context("creating a staging directory")?;
            extract_zip_entries(&mut archive, &entries, staging.path(), &mut budget)?;
            for root in root_names(&entries) {
                let staged_root = staging.path().join(&root);
                items.push((root, staged_root));
            }
            Some(staging)
        }
        None => None,
    };

    // Recheck after downloading and unpacking: a package manager may have installed
    // Polestar in the meantime. Existing modules are not part of a guide update.
    if addons_dir.join("Polestar/Polestar.toc").is_file() {
        items.truncate(EXPRESS_ROOTS.len());
    } else if polestar_staging.is_none() {
        anyhow::bail!("Polestar is missing. Retry to download it with the guide.");
    } else {
        items.retain(|(name, _)| {
            EXPRESS_ROOTS.contains(&name.as_str())
                || name == "Polestar"
                || !addons_dir.join(name).exists()
        });
    }
    swap_roots(&items, addons_dir)
}

/// Characters a private app's addon zip single top-level folder name may use: ASCII letters,
/// digits, underscore and hyphen. No path separator, space, or punctuation that could be
/// mistaken for one.
fn is_allowed_private_addon_root_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// Install a private app's companion-bundled addon from `bytes` into `addons_dir`. The zip must
/// contain exactly one top-level folder matching `slug` (ASCII case-insensitively; its actual
/// case in the zip is what gets installed) containing `<Root>/<Root>.toc`, with no characters in
/// that folder name beyond ASCII letters, digits, `-` and `_`. Reuses the same validate-stage-
/// swap pipeline as [`install_express`]: fully validated before anything is written, refuses a
/// local development symlink at the destination, and a previously generated `Data.lua` (which
/// holds live account data, not static addon content) is carried forward across an update rather
/// than overwritten by whatever the zip shipped.
pub(crate) fn install_private_addon(bytes: &[u8], addons_dir: &Path, slug: &str) -> Result<()> {
    std::fs::create_dir_all(addons_dir)
        .with_context(|| format!("creating {}", addons_dir.display()))?;
    let mut archive = ZipArchive::new(Cursor::new(bytes)).context("opening the addon zip")?;
    let (entries, root) = validate_single_root_zip_entries(&mut archive, "the addon zip")?;

    if !root.chars().all(is_allowed_private_addon_root_char) {
        anyhow::bail!(
            "addon zip root folder {root} has characters other than ASCII letters, digits, - \
             and _; refusing to install"
        );
    }
    if !root.eq_ignore_ascii_case(slug) {
        anyhow::bail!("addon zip root folder {root} does not match the app slug {slug}");
    }
    require_entry(&entries, &format!("{root}/{root}.toc"), "the addon zip")?;

    let staging = tempfile::tempdir_in(addons_dir).context("creating a staging directory")?;
    let mut budget = MAX_EXTRACTED_BYTES;
    extract_zip_entries(&mut archive, &entries, staging.path(), &mut budget)?;

    // A previously generated Data.lua holds live account data; an update must carry it forward
    // rather than overwrite it with whatever the zip shipped.
    let existing_data = addons_dir.join(&root).join("Data.lua");
    if existing_data.is_symlink() || addons_dir.join(&root).is_symlink() {
        anyhow::bail!("The existing addon or its Data.lua is a symlink; refusing to overwrite it");
    }
    if existing_data.try_exists()? {
        let staged_data = staging.path().join(&root).join("Data.lua");
        std::fs::copy(&existing_data, &staged_data)
            .with_context(|| format!("preserving {}", existing_data.display()))?;
    }

    swap_roots(&[(root.clone(), staging.path().join(&root))], addons_dir)
}

#[cfg(test)]
mod tests {
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    use super::*;

    fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::default();
        for (name, data) in entries {
            writer.start_file(*name, options).unwrap();
            std::io::Write::write_all(&mut writer, data).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn install_zip_happy_path_reads_back_version() {
        let dir = tempfile::tempdir().unwrap();
        let toc = b"## Interface: 110000\n## Version: v0.4.1\n## Title: SideQuest\n";
        let zip =
            build_zip(&[("SideQuest/SideQuest.toc", toc), ("SideQuest/Core.lua", b"-- core")]);
        install_zip(&zip, dir.path()).unwrap();
        assert!(dir.path().join("SideQuest/Core.lua").exists());
        assert_eq!(read_installed_version(dir.path()).unwrap(), "v0.4.1");
    }

    fn release_zip(version: &str) -> Vec<u8> {
        let toc = format!("## Interface: 16001\n## Version: {version}\n## Title: SideQuest\n");
        build_zip(&[
            ("SideQuest/SideQuest.toc", toc.as_bytes()),
            ("SideQuest/Media/Fonts/Body.ttf", b"font bytes"),
        ])
    }

    #[test]
    fn updating_leaves_a_marker_named_for_the_version_it_replaced() {
        let dir = tempfile::tempdir().unwrap();
        install_and_mark(&release_zip("v0.10.1"), dir.path()).unwrap();
        let updates = dir.path().join("SideQuest").join("Media").join("Updates");
        assert!(!updates.exists(), "a first install has nothing running to tell");

        assert_eq!(install_and_mark(&release_zip("v0.10.2"), dir.path()).unwrap(), "v0.10.2");
        let marker = updates.join("v0.10.1.ttf");
        assert_eq!(
            std::fs::read(&marker).unwrap(),
            b"font bytes",
            "a loadable font, not an empty file"
        );
        assert!(!updates.join("v0.10.2.ttf").exists(), "nothing for the version now installed");
    }

    #[test]
    fn reinstalling_the_same_version_leaves_no_marker() {
        let dir = tempfile::tempdir().unwrap();
        install_and_mark(&release_zip("v0.10.1"), dir.path()).unwrap();
        install_and_mark(&release_zip("v0.10.1"), dir.path()).unwrap();
        assert!(!dir.path().join("SideQuest").join("Media").join("Updates").exists());
    }

    #[test]
    fn marker_names_match_the_addons() {
        assert_eq!(marker_name("v1.2.3-beta 1"), "v1.2.3-beta_1");
    }

    #[test]
    fn install_zip_rejects_missing_toc() {
        let dir = tempfile::tempdir().unwrap();
        let zip = build_zip(&[("SideQuest/Core.lua", b"-- core")]);
        let err = install_zip(&zip, dir.path()).unwrap_err();
        assert!(err.to_string().contains("SideQuest.toc"), "{err}");
    }

    #[test]
    fn install_zip_rejects_path_outside_root() {
        let dir = tempfile::tempdir().unwrap();
        let zip = build_zip(&[
            ("SideQuest/SideQuest.toc", b"## Version: 1.0.0\n"),
            ("Other/evil.lua", b"evil"),
        ]);
        let err = install_zip(&zip, dir.path()).unwrap_err();
        assert!(err.to_string().contains("outside the SideQuest/ folder"), "{err}");
    }

    #[test]
    fn install_zip_rejects_zip_slip_traversal() {
        let dir = tempfile::tempdir().unwrap();
        // `enclosed_name()` rejects traversal entries entirely, so this must be a hard refusal.
        let zip = build_zip(&[
            ("SideQuest/SideQuest.toc", b"## Version: 1.0.0\n"),
            ("SideQuest/../../evil.lua", b"evil"),
        ]);
        let err = install_zip(&zip, dir.path()).unwrap_err();
        assert!(err.to_string().contains("unsafe path"), "{err}");
    }

    #[test]
    fn install_zip_rejects_absolute_path() {
        let dir = tempfile::tempdir().unwrap();
        let zip = build_zip(&[
            ("SideQuest/SideQuest.toc", b"## Version: 1.0.0\n"),
            ("/etc/evil.lua", b"evil"),
        ]);
        let err = install_zip(&zip, dir.path()).unwrap_err();
        // `enclosed_name()` strips the leading `/`, so an absolute path lands outside `SideQuest/`
        // rather than tripping the "unsafe path" check directly; either way it must be refused.
        assert!(err.to_string().contains("outside the SideQuest/ folder"), "{err}");
    }

    #[test]
    fn install_zip_preserves_existing_install_when_zip_is_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let addon_dir = dir.path().join("SideQuest");
        std::fs::create_dir_all(&addon_dir).unwrap();
        std::fs::write(addon_dir.join("SideQuest.toc"), b"## Version: v0.1.0\n").unwrap();

        let bad_zip = build_zip(&[("Other/evil.lua", b"evil")]);
        let err = install_zip(&bad_zip, dir.path()).unwrap_err();
        assert!(err.to_string().contains("outside the SideQuest/ folder"), "{err}");
        // Validation fails before any rename, so the original install must be untouched.
        assert_eq!(read_installed_version(dir.path()).unwrap(), "v0.1.0");
    }

    #[test]
    fn install_zip_leaves_a_sibling_sidequest_inbox_folder_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let inbox_dir = dir.path().join("SideQuest_Inbox");
        std::fs::create_dir_all(&inbox_dir).unwrap();
        std::fs::write(inbox_dir.join("Inbox.lua"), b"-- companion owned\n").unwrap();
        std::fs::write(inbox_dir.join("SideQuest_Inbox.toc"), b"## Interface: 16001\n").unwrap();

        // A fresh install, then an update over it: the companion's own addon folder must survive both.
        install_and_mark(&release_zip("v0.1.0"), dir.path()).unwrap();
        assert_eq!(std::fs::read(inbox_dir.join("Inbox.lua")).unwrap(), b"-- companion owned\n");
        install_and_mark(&release_zip("v0.2.0"), dir.path()).unwrap();
        assert_eq!(std::fs::read(inbox_dir.join("Inbox.lua")).unwrap(), b"-- companion owned\n");
        assert_eq!(
            std::fs::read(inbox_dir.join("SideQuest_Inbox.toc")).unwrap(),
            b"## Interface: 16001\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn install_zip_restores_backup_when_the_swap_rename_fails() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let addon_dir = dir.path().join("SideQuest");
        std::fs::create_dir_all(&addon_dir).unwrap();
        std::fs::write(addon_dir.join("SideQuest.toc"), b"## Version: v0.1.0\n").unwrap();

        let zip = build_zip(&[("SideQuest/SideQuest.toc", b"## Version: v0.2.0\n")]);

        // Make addons_dir read-only so the final rename (staged -> SideQuest) fails after the
        // existing install has already been backed up, forcing the restore path.
        let original_mode = std::fs::metadata(dir.path()).unwrap().permissions().mode();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        let result = install_zip(&zip, dir.path());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(original_mode))
            .unwrap();

        assert!(result.is_err(), "expected the swap to fail under a read-only addons_dir");
        assert_eq!(read_installed_version(dir.path()).unwrap(), "v0.1.0");
        assert!(!dir.path().join("SideQuest.companion-backup").exists());
    }

    // -- install_express ---------------------------------------------------------------------

    /// Matches the real `SideQuest-Express-1.1.1.zip` layout: a Polestar guide pack plus the
    /// standalone SideQuest Pace addon, no loose top-level files.
    fn express_zip(version: &str) -> Vec<u8> {
        let guide_toc = format!(
            "## Interface: 16001\n## Title: Polestar Community: SideQuest Express\n\
             ## Version: {version}\n## Dependencies: Polestar\n"
        );
        let pace_toc =
            format!("## Interface: 16001\n## Title: SideQuest Pace\n## Version: {version}\n");
        build_zip(&[
            (
                "PolestarPack_SideQuestExpress/PolestarPack_SideQuestExpress.toc",
                guide_toc.as_bytes(),
            ),
            ("PolestarPack_SideQuestExpress/Guides.lua", b"-- guides"),
            ("SideQuestPace/SideQuestPace.toc", pace_toc.as_bytes()),
            ("SideQuestPace/Pace.lua", b"-- pace"),
        ])
    }

    /// Matches the real `Polestar-0.4.5.2.zip` layout: `Polestar/` plus several `Polestar_*`
    /// addon folders. `extra_entries` adds more of either, e.g. a dropped or unrelated root.
    fn polestar_zip(extra_entries: &[(&str, &[u8])]) -> Vec<u8> {
        let toc = b"## Interface: 16001\n## Title: Polestar\n## Version: 0.4.5.2\n";
        let mut entries: Vec<(&str, &[u8])> = vec![
            ("Polestar/Polestar.toc", toc),
            ("Polestar/Polestar.lua", b"-- polestar core"),
            ("Polestar_Arcade/Arcade.lua", b"-- arcade"),
        ];
        entries.extend_from_slice(extra_entries);
        build_zip(&entries)
    }

    #[test]
    fn install_express_leaves_an_already_present_polestar_untouched() {
        let dir = tempfile::tempdir().unwrap();
        // A real Polestar install already on disk, as the caller found before deciding to pass
        // `None` -- it must come out byte-for-byte identical, not just "still a directory".
        std::fs::create_dir_all(dir.path().join("Polestar")).unwrap();
        std::fs::write(dir.path().join("Polestar/Polestar.toc"), b"## Version: 0.4.5.2\n").unwrap();
        std::fs::create_dir_all(dir.path().join("Polestar_Arcade")).unwrap();
        std::fs::write(dir.path().join("Polestar_Arcade/Arcade.lua"), b"already installed")
            .unwrap();

        install_express(&express_zip("1.1.1"), None, dir.path()).unwrap();

        assert!(dir.path().join("PolestarPack_SideQuestExpress/Guides.lua").exists());
        assert!(dir.path().join("SideQuestPace/Pace.lua").exists());
        assert_eq!(
            std::fs::read(dir.path().join("Polestar/Polestar.toc")).unwrap(),
            b"## Version: 0.4.5.2\n",
            "an already-installed Polestar must never be touched when None is passed"
        );
        assert_eq!(
            std::fs::read(dir.path().join("Polestar_Arcade/Arcade.lua")).unwrap(),
            b"already installed"
        );
        assert!(!dir.path().join("Polestar.companion-backup").exists());
    }

    #[test]
    fn install_express_rechecks_the_dependency_before_replacing_any_files() {
        let dir = tempfile::tempdir().unwrap();
        let guide = express_zip("1.1.1");
        assert!(install_express(&guide, None, dir.path()).is_err());
        assert!(!dir.path().join("SideQuestPace").exists());
        let core = dir.path().join("Polestar");
        std::fs::create_dir(&core).unwrap();
        std::fs::write(core.join("Polestar.toc"), "## Version: existing").unwrap();
        install_express(&guide, Some(&polestar_zip(&[])), dir.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(core.join("Polestar.toc")).unwrap(),
            "## Version: existing"
        );
        assert!(dir.path().join("SideQuestPace/SideQuestPace.toc").is_file());
    }

    #[test]
    fn install_express_installs_polestar_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        install_express(&express_zip("1.1.1"), Some(&polestar_zip(&[])), dir.path()).unwrap();
        assert!(dir.path().join("Polestar/Polestar.toc").exists());
        assert!(dir.path().join("Polestar_Arcade/Arcade.lua").exists());
        assert!(dir.path().join("SideQuestPace/Pace.lua").exists());
    }

    #[test]
    fn install_express_drops_the_recorder_folder() {
        let dir = tempfile::tempdir().unwrap();
        let polestar = polestar_zip(&[("Polestar_Recorder/Recorder.lua", b"-- not wanted")]);
        install_express(&express_zip("1.1.1"), Some(&polestar), dir.path()).unwrap();
        assert!(dir.path().join("Polestar/Polestar.toc").exists());
        assert!(!dir.path().join("Polestar_Recorder").exists(), "Recorder is not wanted");
    }

    #[test]
    fn install_express_rejects_an_unrelated_root_in_the_polestar_zip() {
        let dir = tempfile::tempdir().unwrap();
        let polestar = polestar_zip(&[("Evil/evil.lua", b"evil")]);
        let err = install_express(&express_zip("1.1.1"), Some(&polestar), dir.path()).unwrap_err();
        assert!(err.to_string().contains("outside"), "{err}");
        assert!(
            !dir.path().join("PolestarPack_SideQuestExpress").exists(),
            "a rejected polestar zip must leave the guide/Pace install untouched too"
        );
    }

    #[test]
    fn install_express_rejects_the_guide_zip_missing_the_pace_toc() {
        let dir = tempfile::tempdir().unwrap();
        let guide = build_zip(&[(
            "PolestarPack_SideQuestExpress/PolestarPack_SideQuestExpress.toc",
            b"## Version: 1.1.1\n",
        )]);
        let err = install_express(&guide, None, dir.path()).unwrap_err();
        assert!(err.to_string().contains("SideQuestPace/SideQuestPace.toc"), "{err}");
    }

    #[test]
    fn install_express_rejects_zip_slip_in_the_guide_zip() {
        let dir = tempfile::tempdir().unwrap();
        let guide = build_zip(&[
            (
                "PolestarPack_SideQuestExpress/PolestarPack_SideQuestExpress.toc",
                b"## Version: 1.1.1\n",
            ),
            ("SideQuestPace/SideQuestPace.toc", b"## Version: 1.1.1\n"),
            ("PolestarPack_SideQuestExpress/../../evil.lua", b"evil"),
        ]);
        let err = install_express(&guide, None, dir.path()).unwrap_err();
        assert!(err.to_string().contains("unsafe path"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn install_express_refuses_to_overwrite_a_local_development_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let checkout = dir.path().join("dev-checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        std::os::unix::fs::symlink(&checkout, dir.path().join("SideQuestPace")).unwrap();

        let err = install_express(&express_zip("1.1.1"), Some(&polestar_zip(&[])), dir.path())
            .unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
        assert!(dir.path().join("SideQuestPace").is_symlink(), "the dev symlink must survive");
        assert!(
            !dir.path().join("PolestarPack_SideQuestExpress").exists(),
            "nothing else gets installed when a destination is protected"
        );
    }

    #[test]
    fn install_express_updates_existing_installs_and_leaves_unrelated_addons_alone() {
        let dir = tempfile::tempdir().unwrap();
        // An unrelated guild addon install that must survive untouched.
        std::fs::create_dir_all(dir.path().join("SideQuest")).unwrap();
        std::fs::write(dir.path().join("SideQuest").join("marker.txt"), b"guild addon").unwrap();

        install_express(&express_zip("1.1.1"), Some(&polestar_zip(&[])), dir.path()).unwrap();
        install_express(&express_zip("1.1.2"), None, dir.path()).unwrap();

        let guide_toc = std::fs::read_to_string(
            dir.path().join("PolestarPack_SideQuestExpress/PolestarPack_SideQuestExpress.toc"),
        )
        .unwrap();
        assert!(guide_toc.contains("1.1.2"), "the second install must update the guide pack");
        assert!(dir.path().join("Polestar/Polestar.toc").exists(), "existing Polestar untouched");
        assert_eq!(
            std::fs::read(dir.path().join("SideQuest").join("marker.txt")).unwrap(),
            b"guild addon"
        );
        assert!(!dir.path().join("PolestarPack_SideQuestExpress.companion-backup").exists());
        assert!(!dir.path().join("SideQuestPace.companion-backup").exists());
    }

    #[test]
    fn swap_roots_restores_every_already_swapped_folder_when_a_later_root_fails() {
        let dir = tempfile::tempdir().unwrap();
        let addons_dir = dir.path();
        // Root "A" already has an existing install that must come back if a later root fails.
        std::fs::create_dir_all(addons_dir.join("A")).unwrap();
        std::fs::write(addons_dir.join("A").join("marker.txt"), b"old-a").unwrap();

        let staging = tempfile::tempdir_in(addons_dir).unwrap();
        std::fs::create_dir_all(staging.path().join("A")).unwrap();
        std::fs::write(staging.path().join("A").join("marker.txt"), b"new-a").unwrap();
        // "B" has no staged directory at all, so its swap must fail.

        let items = vec![
            ("A".to_string(), staging.path().join("A")),
            ("B".to_string(), staging.path().join("B")),
        ];
        let err = swap_roots(&items, addons_dir).unwrap_err();
        assert!(err.to_string().contains('B'), "{err}");
        assert_eq!(
            std::fs::read(addons_dir.join("A").join("marker.txt")).unwrap(),
            b"old-a",
            "root A must be restored when root B fails"
        );
        assert!(!addons_dir.join("A.companion-backup").exists());
    }

    #[cfg(unix)]
    #[test]
    fn swap_roots_refuses_to_overwrite_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let addons_dir = dir.path();
        let target = addons_dir.join("dev-checkout");
        std::fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, addons_dir.join("A")).unwrap();

        let staging = tempfile::tempdir_in(addons_dir).unwrap();
        std::fs::create_dir_all(staging.path().join("A")).unwrap();

        let items = vec![("A".to_string(), staging.path().join("A"))];
        let err = swap_roots(&items, addons_dir).unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
        assert!(addons_dir.join("A").is_symlink(), "the symlink itself must be left alone");
    }

    #[test]
    fn swap_roots_never_deletes_a_preexisting_backup_directory() {
        let dir = tempfile::tempdir().unwrap();
        let addons_dir = dir.path();
        std::fs::create_dir_all(addons_dir.join("A")).unwrap();
        std::fs::write(addons_dir.join("A").join("marker.txt"), b"live").unwrap();
        // A non-empty leftover backup from some earlier run (or external state) that must
        // survive, whatever happens to the swap itself.
        std::fs::create_dir_all(addons_dir.join("A.companion-backup")).unwrap();
        std::fs::write(addons_dir.join("A.companion-backup").join("leftover.txt"), b"keep me")
            .unwrap();

        let staging = tempfile::tempdir_in(addons_dir).unwrap();
        std::fs::create_dir_all(staging.path().join("A")).unwrap();

        let items = vec![("A".to_string(), staging.path().join("A"))];
        let err = swap_roots(&items, addons_dir).unwrap_err();
        assert!(err.to_string().contains('A'), "{err}");
        assert_eq!(
            std::fs::read(addons_dir.join("A.companion-backup").join("leftover.txt")).unwrap(),
            b"keep me",
            "a preexisting backup must never be silently deleted"
        );
        assert_eq!(std::fs::read(addons_dir.join("A").join("marker.txt")).unwrap(), b"live");
    }

    // -- install_private_addon ---------------------------------------------------------------
    // Generic root/slug names only: private app content and names never appear in this public
    // repository, including here.

    fn example_addon_zip(version: &str, data_lua: &[u8]) -> Vec<u8> {
        let toc = format!("## Interface: 16001\n## Title: Example\n## Version: {version}\n");
        build_zip(&[
            ("Example/Example.toc", toc.as_bytes()),
            ("Example/Core.lua", format!("-- core {version}").as_bytes()),
            ("Example/Data.lua", data_lua),
        ])
    }

    #[test]
    fn install_private_addon_matches_the_slug_case_insensitively_and_keeps_the_zips_case() {
        let dir = tempfile::tempdir().unwrap();
        install_private_addon(
            &example_addon_zip("1.0.0", b"-- default data"),
            dir.path(),
            "example",
        )
        .unwrap();
        assert!(dir.path().join("Example/Example.toc").exists(), "the zip's own case is kept");
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["Example"]);
    }

    #[test]
    fn install_private_addon_rejects_a_root_that_does_not_match_the_slug() {
        let dir = tempfile::tempdir().unwrap();
        let zip = build_zip(&[("Other/Other.toc", b"## Version: 1.0.0\n")]);
        let err = install_private_addon(&zip, dir.path(), "example").unwrap_err();
        assert!(err.to_string().contains("does not match the app slug"), "{err}");
    }

    #[test]
    fn install_private_addon_rejects_characters_outside_letters_digits_dash_and_underscore() {
        let dir = tempfile::tempdir().unwrap();
        let zip = build_zip(&[("Example App/Example App.toc", b"## Version: 1.0.0\n")]);
        let err = install_private_addon(&zip, dir.path(), "Example App").unwrap_err();
        assert!(err.to_string().contains("characters other than ASCII letters"), "{err}");
    }

    #[test]
    fn install_private_addon_rejects_more_than_one_top_level_folder() {
        let dir = tempfile::tempdir().unwrap();
        let zip = build_zip(&[
            ("Example/Example.toc", b"## Version: 1.0.0\n"),
            ("Other/evil.lua", b"evil"),
        ]);
        let err = install_private_addon(&zip, dir.path(), "example").unwrap_err();
        assert!(err.to_string().contains("more than one addon folder"), "{err}");
    }

    #[test]
    fn install_private_addon_rejects_a_directory_only_toc() {
        let dir = tempfile::tempdir().unwrap();
        let zip = build_zip(&[("Example/Example.toc/", b"")]);
        let err = install_private_addon(&zip, dir.path(), "example").unwrap_err();
        assert!(err.to_string().contains("as a directory, not a file"), "{err}");
    }

    #[test]
    fn install_private_addon_rejects_zip_slip() {
        let dir = tempfile::tempdir().unwrap();
        let zip = build_zip(&[
            ("Example/Example.toc", b"## Version: 1.0.0\n"),
            ("Example/../../evil.lua", b"evil"),
        ]);
        let err = install_private_addon(&zip, dir.path(), "example").unwrap_err();
        assert!(err.to_string().contains("unsafe path"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn install_private_addon_refuses_to_overwrite_a_local_development_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let checkout = dir.path().join("dev-checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        std::os::unix::fs::symlink(&checkout, dir.path().join("Example")).unwrap();

        let err = install_private_addon(
            &example_addon_zip("1.0.0", b"-- default"),
            dir.path(),
            "example",
        )
        .unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
        assert!(dir.path().join("Example").is_symlink(), "the dev symlink must survive");
    }

    #[test]
    fn install_private_addon_preserves_generated_data_lua_across_an_update() {
        let dir = tempfile::tempdir().unwrap();
        install_private_addon(
            &example_addon_zip("1.0.0", b"-- default data"),
            dir.path(),
            "example",
        )
        .unwrap();

        // The running addon generates its own Data.lua with live account data.
        std::fs::write(dir.path().join("Example/Data.lua"), b"-- live account data").unwrap();

        install_private_addon(
            &example_addon_zip("1.1.0", b"-- default data"),
            dir.path(),
            "example",
        )
        .unwrap();

        assert_eq!(
            std::fs::read(dir.path().join("Example/Data.lua")).unwrap(),
            b"-- live account data",
            "an update must never overwrite the generated Data.lua"
        );
        let core = std::fs::read_to_string(dir.path().join("Example/Core.lua")).unwrap();
        assert!(core.contains("1.1.0"), "everything else still updates normally");
        assert!(!dir.path().join("Example.companion-backup").exists());
    }

    #[test]
    fn install_private_addon_installs_a_fresh_data_lua_when_none_was_generated_yet() {
        let dir = tempfile::tempdir().unwrap();
        install_private_addon(
            &example_addon_zip("1.0.0", b"-- shipped default"),
            dir.path(),
            "example",
        )
        .unwrap();
        assert_eq!(
            std::fs::read(dir.path().join("Example/Data.lua")).unwrap(),
            b"-- shipped default"
        );
    }
}
