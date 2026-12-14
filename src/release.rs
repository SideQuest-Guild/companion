//! GitHub releases for the addon and the app: fetching the latest release, comparing an installed
//! version against it, and downloading an asset only after its checksum matches `SHA256SUMS.txt`
//! from the same release.

use std::cmp::Ordering;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// The addon repository: `GET /repos/{ADDON_REPO}/releases/latest` returns the same signed zip
/// CurseForge serves.
pub const ADDON_REPO: &str = "SideQuest-Guild/addon";
/// This app's own repository.
pub const APP_REPO: &str = "SideQuest-Guild/companion";
/// The guild publishes the Express guide and Pace together, including beta releases.
const EXPRESS_REPO: &str = "SideQuest-Guild/sidequest-polestar-express";
/// Upstream Polestar, not guild-owned: only its official stable (non-draft, non-prerelease)
/// releases are ever installed, via the same [`latest`] path used for [`ADDON_REPO`]/[`APP_REPO`].
const POLESTAR_REPO: &str = "fitzforge/polestar";

const ADDON_MAX_BYTES: u64 = 50 * 1024 * 1024;
/// Also the size cap for a private app's release asset ([`crate::api::download_private_app_asset`]): there is
/// no reason a member download would need to be bigger than the companion's own update.
pub(crate) const APP_MAX_BYTES: u64 = 200 * 1024 * 1024;
/// Current Polestar stable release is ~94 MiB (98,939,128 bytes); capped with headroom for
/// growth, not left unbounded.
const POLESTAR_MAX_BYTES: u64 = 150 * 1024 * 1024;
/// `SHA256SUMS.txt` is tiny; refuse to read an implausibly large one.
const CHECKSUMS_MAX_BYTES: u64 = 1024 * 1024;

/// One GitHub release, normalised: `version` has no leading `v`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubRelease {
    pub tag: String,
    pub version: String,
    pub name: String,
    pub body: String,
    pub html_url: String,
    pub published_at: Option<DateTime<Utc>>,
    pub assets: Vec<Asset>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asset {
    pub name: String,
    pub url: String,
    pub size: u64,
}

impl GithubRelease {
    pub fn to_state(&self) -> crate::state::Release {
        crate::state::Release {
            version: self.version.clone(),
            tag: self.tag.clone(),
            published_at: self.published_at,
            notes: self.body.clone(),
            html_url: self.html_url.clone(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    name: Option<String>,
    body: Option<String>,
    html_url: String,
    published_at: Option<DateTime<Utc>>,
    assets: Vec<GhAsset>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    size: u64,
}

fn user_agent() -> String {
    format!(
        "SideQuestCompanion/{} (+https://github.com/SideQuest-Guild/companion)",
        env!("CARGO_PKG_VERSION")
    )
}

fn from_gh(body: GhRelease) -> GithubRelease {
    let version = body.tag_name.strip_prefix('v').unwrap_or(&body.tag_name).to_owned();
    GithubRelease {
        tag: body.tag_name,
        version,
        name: body.name.unwrap_or_default(),
        body: body.body.unwrap_or_default(),
        html_url: body.html_url,
        published_at: body.published_at,
        assets: body
            .assets
            .into_iter()
            .map(|a| Asset { name: a.name, url: a.browser_download_url, size: a.size })
            .collect(),
    }
}

fn gh_request(client: &reqwest::Client, url: &str) -> reqwest::RequestBuilder {
    client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .header(reqwest::header::USER_AGENT, user_agent())
        .header("X-GitHub-Api-Version", "2022-11-28")
}

/// Fetch the latest release of `repo` (e.g. [`ADDON_REPO`] or [`APP_REPO`]).
pub async fn latest(client: &reqwest::Client, repo: &str) -> Result<GithubRelease> {
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let resp = gh_request(client, &url)
        .send()
        .await
        .with_context(|| format!("requesting the latest release of {repo}"))?;
    check_github_status(&resp, &format!("checking the latest release of {repo}"))?;
    let body: GhRelease =
        resp.json().await.with_context(|| format!("parsing the latest release of {repo}"))?;
    Ok(from_gh(body))
}

/// Fetch up to `limit` releases of `repo`, newest first by version (not GitHub's API order), with
/// drafts and prereleases dropped. One request: used both to show a rollback picker and, for the
/// addon, to find the latest release (its first entry) without any extra request.
pub async fn list(client: &reqwest::Client, repo: &str, limit: u32) -> Result<Vec<GithubRelease>> {
    let url = format!("https://api.github.com/repos/{repo}/releases?per_page={limit}");
    let resp = gh_request(client, &url)
        .send()
        .await
        .with_context(|| format!("requesting releases of {repo}"))?;
    check_github_status(&resp, &format!("listing releases of {repo}"))?;
    let body: Vec<GhRelease> =
        resp.json().await.with_context(|| format!("parsing releases of {repo}"))?;
    Ok(select_releases(body))
}

/// Drops drafts and prereleases, then sorts newest first by semver (not GitHub's API order, which
/// is by creation time and can put a draft or backported point release out of place).
fn select_releases(parsed: Vec<GhRelease>) -> Vec<GithubRelease> {
    let mut releases: Vec<GithubRelease> =
        parsed.into_iter().filter(|r| !r.draft && !r.prerelease).map(from_gh).collect();
    sort_releases_newest_first(&mut releases);
    releases
}

/// Drops only drafts (keeping prereleases), then sorts newest first by semver. Used for
/// [`EXPRESS_REPO`], whose current release is a published beta rather than a full release.
fn select_releases_keep_prerelease(parsed: Vec<GhRelease>) -> Vec<GithubRelease> {
    let mut releases: Vec<GithubRelease> =
        parsed.into_iter().filter(|r| !r.draft).map(from_gh).collect();
    sort_releases_newest_first(&mut releases);
    releases
}

fn sort_releases_newest_first(releases: &mut [GithubRelease]) {
    releases.sort_by(|a, b| match (lenient_version(&a.version), lenient_version(&b.version)) {
        (Some(va), Some(vb)) => vb.cmp(&va),
        // Unparsable versions keep GitHub's own (already newest-first) relative order.
        _ => Ordering::Equal,
    });
}

/// Fetch the current release of `repo`, keeping a published prerelease (but still dropping
/// drafts). Only [`EXPRESS_REPO`] uses this; every other repo goes through [`latest`], which
/// relies on GitHub's own `/releases/latest` endpoint to stay stable-only.
async fn latest_including_prerelease(
    client: &reqwest::Client,
    repo: &str,
) -> Result<GithubRelease> {
    let url = format!("https://api.github.com/repos/{repo}/releases?per_page=10");
    let resp = gh_request(client, &url)
        .send()
        .await
        .with_context(|| format!("requesting releases of {repo}"))?;
    check_github_status(&resp, &format!("listing releases of {repo}"))?;
    let body: Vec<GhRelease> =
        resp.json().await.with_context(|| format!("parsing releases of {repo}"))?;
    select_releases_keep_prerelease(body)
        .into_iter()
        .next()
        .with_context(|| format!("{repo} has no published (non-draft) release"))
}

/// How an installed version compares to the latest release's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionStatus {
    UpToDate,
    Outdated,
    Ahead,
    /// The installed `.toc`/binary still has the literal `@project-version@` placeholder: a dev
    /// checkout, not a packaged build.
    Development,
    /// Either version string couldn't be parsed as semver.
    Unknown,
}

/// Compare an installed version (addon `.toc` value or this app's `CARGO_PKG_VERSION`) against a
/// release's version. Tolerant of a leading `v` and of two-part versions like `1.2`.
pub fn compare(installed: &str, latest: &str) -> VersionStatus {
    let installed = installed.trim();
    if installed.eq_ignore_ascii_case("@project-version@") {
        return VersionStatus::Development;
    }
    let (Some(iv), Some(lv)) = (lenient_version(installed), lenient_version(latest)) else {
        return VersionStatus::Unknown;
    };
    match iv.cmp(&lv) {
        Ordering::Less => VersionStatus::Outdated,
        Ordering::Equal => VersionStatus::UpToDate,
        Ordering::Greater => VersionStatus::Ahead,
    }
}

fn lenient_version(raw: &str) -> Option<Version> {
    let raw = raw.trim();
    let raw = raw.strip_prefix('v').unwrap_or(raw);
    if let Ok(v) = Version::parse(raw) {
        return Some(v);
    }
    // Tolerate missing components, e.g. a `.toc` that says `## Version: 1.2`.
    let numeric_dotted = !raw.is_empty() && raw.chars().all(|c| c.is_ascii_digit() || c == '.');
    if numeric_dotted {
        let have = raw.split('.').count();
        if have < 3 {
            let mut padded = raw.to_owned();
            for _ in have..3 {
                padded.push_str(".0");
            }
            return Version::parse(&padded).ok();
        }
    }
    None
}

/// Download `asset_name` from `release`, refusing it unless its SHA-256 matches the entry for it
/// in the release's own `SHA256SUMS.txt`. Size-capped (50 MiB for the addon repo, 200 MiB
/// otherwise) so a misbehaving server can't exhaust memory.
pub async fn download_verified(
    client: &reqwest::Client,
    release: &GithubRelease,
    asset_name: &str,
    progress: &(dyn Fn(f32) + Send + Sync),
) -> Result<Vec<u8>> {
    let asset = release
        .assets
        .iter()
        .find(|a| a.name == asset_name)
        .with_context(|| format!("release {} has no asset named {asset_name}", release.tag))?;
    let checksums_asset =
        release.assets.iter().find(|a| a.name == "SHA256SUMS.txt").with_context(|| {
            format!(
                "release {} is missing SHA256SUMS.txt; refusing to install an unverified download",
                release.tag
            )
        })?;

    download_asset_verified(client, asset, checksums_asset, max_download_bytes(release), progress)
        .await
}

/// Verifies `bytes` against an already-known SHA-256 (hex, case-insensitive) -- either a
/// `SHA256SUMS.txt` entry ([`download_verified`]) or a checksum the site itself vouches for
/// ([`crate::api::download_private_app_asset`]).
pub(crate) fn verify_sha256(bytes: &[u8], expected_hex: &str, what: &str) -> Result<()> {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let actual = hex::encode(hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected_hex) {
        anyhow::bail!("checksum mismatch for {what}: expected {expected_hex}, got {actual}");
    }
    Ok(())
}

fn max_download_bytes(release: &GithubRelease) -> u64 {
    match repo_from_html_url(&release.html_url).as_deref() {
        Some(ADDON_REPO | EXPRESS_REPO) => ADDON_MAX_BYTES,
        _ => APP_MAX_BYTES,
    }
}

/// Finds the asset whose name case-insensitively starts with `prefix` and ends with `.zip`, with
/// none of `exclude`'s substrings in its name. Used to pick the primary installer zip out of a
/// release that may also ship companion archives (e.g. upstream Polestar's `Polestar-Recorder-*.zip`).
fn find_zip_asset<'a>(
    release: &'a GithubRelease,
    prefix: &str,
    exclude: &[&str],
) -> Option<&'a Asset> {
    let prefix = prefix.to_ascii_lowercase();
    release.assets.iter().find(|a| {
        let lower = a.name.to_ascii_lowercase();
        lower.starts_with(&prefix)
            && lower.ends_with(".zip")
            && !exclude.iter().any(|s| lower.contains(&s.to_ascii_lowercase()))
    })
}

/// Finds a release's checksums manifest, accepting either `SHA256SUMS.txt` (the guild's own
/// convention) or the extensionless `SHA256SUMS` (upstream Polestar's).
fn find_checksums_asset(release: &GithubRelease) -> Option<&Asset> {
    release
        .assets
        .iter()
        .find(|a| matches!(a.name.to_ascii_lowercase().as_str(), "sha256sums" | "sha256sums.txt"))
}

/// Shared by [`download_express`] and [`download_polestar`]: fetches `checksums_asset`, requires
/// it to have an entry for `asset`, downloads `asset` capped at `max_bytes`, and verifies it.
async fn download_asset_verified(
    client: &reqwest::Client,
    asset: &Asset,
    checksums_asset: &Asset,
    max_bytes: u64,
    progress: &(dyn Fn(f32) + Send + Sync),
) -> Result<Vec<u8>> {
    let checksums_text = fetch_text(client, &checksums_asset.url, CHECKSUMS_MAX_BYTES).await?;
    let expected = parse_sha256sums(&checksums_text, &asset.name)
        .with_context(|| format!("{} has no entry for {}", checksums_asset.name, asset.name))?;
    let bytes = fetch_binary_capped(client, &asset.url, max_bytes, progress).await?;
    verify_sha256(&bytes, &expected, &asset.name)?;
    Ok(bytes)
}

/// Download the verified Express and Pace bundle, including published betas.
pub async fn download_express(client: &reqwest::Client) -> Result<Vec<u8>> {
    let release = latest_including_prerelease(client, EXPRESS_REPO).await?;
    let asset = find_zip_asset(&release, "SideQuest-Express-", &[])
        .with_context(|| format!("release {} has no SideQuest-Express-*.zip asset", release.tag))?;
    let checksums = release
        .assets
        .iter()
        .find(|a| a.name == "SHA256SUMS.txt")
        .context("Express release is missing SHA256SUMS.txt")?;
    download_asset_verified(client, asset, checksums, ADDON_MAX_BYTES, &|_| {}).await
}

/// Download the current official Polestar release: stable only, via the same [`latest`] path
/// used for [`ADDON_REPO`]/[`APP_REPO`] (no draft or prerelease). Rejects anything but the
/// primary `Polestar-*.zip`; upstream also ships a `Polestar-Recorder-*.zip` companion that is
/// never wanted here. Verified against upstream's extensionless `SHA256SUMS`.
pub async fn download_polestar(client: &reqwest::Client) -> Result<Vec<u8>> {
    let release = latest(client, POLESTAR_REPO).await?;
    let asset = find_zip_asset(&release, "Polestar-", &["recorder"])
        .with_context(|| format!("release {} has no Polestar-*.zip asset", release.tag))?;
    let checksums = find_checksums_asset(&release).with_context(|| {
        format!(
            "release {} is missing a checksums manifest; refusing to install an unverified download",
            release.tag
        )
    })?;
    download_asset_verified(client, asset, checksums, POLESTAR_MAX_BYTES, &|_| {}).await
}

fn repo_from_html_url(html_url: &str) -> Option<String> {
    let rest = html_url
        .strip_prefix("https://github.com/")
        .or_else(|| html_url.strip_prefix("http://github.com/"))?;
    let mut parts = rest.splitn(3, '/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    Some(format!("{owner}/{repo}"))
}

fn parse_sha256sums(text: &str, asset_name: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(2, char::is_whitespace);
        let hex = parts.next()?;
        let rest = parts.next()?.trim_start();
        let name = rest.strip_prefix('*').unwrap_or(rest);
        if name == asset_name && hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(hex.to_ascii_lowercase());
        }
    }
    None
}

fn check_github_status(resp: &reqwest::Response, what: &str) -> Result<()> {
    let status = resp.status();
    if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        let reset_at = resp
            .headers()
            .get("x-ratelimit-reset")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<i64>().ok())
            .and_then(|secs| DateTime::<Utc>::from_timestamp(secs, 0));
        let when = reset_at
            .map(|t| format!(" (resets around {})", t.format("%H:%M UTC")))
            .unwrap_or_default();
        anyhow::bail!("GitHub API rate limit reached while {what}{when}");
    }
    if !status.is_success() {
        anyhow::bail!("GitHub returned {status} while {what}");
    }
    Ok(())
}

async fn fetch_text(client: &reqwest::Client, url: &str, max_bytes: u64) -> Result<String> {
    let bytes = fetch_binary_capped(client, url, max_bytes, &|_| {}).await?;
    String::from_utf8(bytes).with_context(|| format!("{url} is not valid UTF-8"))
}

async fn fetch_binary_capped(
    client: &reqwest::Client,
    url: &str,
    max_bytes: u64,
    progress: &(dyn Fn(f32) + Send + Sync),
) -> Result<Vec<u8>> {
    let resp = client
        .get(url)
        .header(reqwest::header::USER_AGENT, user_agent())
        .send()
        .await
        .with_context(|| format!("requesting {url}"))?;
    check_github_status(&resp, &format!("downloading {url}"))?;
    stream_capped(resp, url, max_bytes, progress).await
}

/// Streams an already-successful response body, capped at `max_bytes`, calling `progress` (0.0..=1.0) as
/// bytes arrive. Shared by GitHub asset downloads and other verified downloads that aren't GitHub requests
/// (e.g. [`crate::api::download_private_app_asset`]), which check their own response status first.
pub(crate) async fn stream_capped(
    mut resp: reqwest::Response,
    url: &str,
    max_bytes: u64,
    progress: &(dyn Fn(f32) + Send + Sync),
) -> Result<Vec<u8>> {
    let total = resp.content_length();
    if let Some(total) = total
        && total > max_bytes
    {
        anyhow::bail!("{url} is {total} bytes, over the {max_bytes}-byte limit");
    }
    let mut bytes = Vec::with_capacity(total.unwrap_or(0).min(max_bytes) as usize);
    while let Some(chunk) = resp.chunk().await.with_context(|| format!("reading {url}"))? {
        bytes.extend_from_slice(&chunk);
        if bytes.len() as u64 > max_bytes {
            anyhow::bail!("{url} exceeded the {max_bytes}-byte limit while downloading");
        }
        if let Some(total) = total
            && total > 0
        {
            progress(bytes.len() as f32 / total as f32);
        }
    }
    progress(1.0);
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn release_with_assets(base: &str, assets: &[(&str, &str)]) -> GithubRelease {
        GithubRelease {
            tag: "v1.0.0".into(),
            version: "1.0.0".into(),
            name: "Release".into(),
            body: String::new(),
            html_url: "https://github.com/SideQuest-Guild/addon/releases/tag/v1.0.0".into(),
            published_at: None,
            assets: assets
                .iter()
                .map(|(name, p)| Asset { name: (*name).into(), url: format!("{base}{p}"), size: 0 })
                .collect(),
        }
    }

    fn sha256_hex(data: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(data);
        hex::encode(hasher.finalize())
    }

    #[tokio::test]
    async fn download_verified_accepts_matching_checksum() {
        let server = MockServer::start().await;
        let payload = b"hello world".to_vec();
        let digest = sha256_hex(&payload);
        Mock::given(method("GET"))
            .and(path("/asset.zip"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(payload.clone()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/SHA256SUMS.txt"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(format!("{digest}  asset.zip\n")),
            )
            .mount(&server)
            .await;
        let release = release_with_assets(
            &server.uri(),
            &[("asset.zip", "/asset.zip"), ("SHA256SUMS.txt", "/SHA256SUMS.txt")],
        );
        let client = reqwest::Client::new();
        let bytes = download_verified(&client, &release, "asset.zip", &|_| {}).await.unwrap();
        assert_eq!(bytes, payload);
    }

    #[tokio::test]
    async fn download_verified_rejects_checksum_mismatch() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/asset.zip"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hello world".to_vec()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/SHA256SUMS.txt"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(format!("{}  asset.zip\n", "0".repeat(64))),
            )
            .mount(&server)
            .await;
        let release = release_with_assets(
            &server.uri(),
            &[("asset.zip", "/asset.zip"), ("SHA256SUMS.txt", "/SHA256SUMS.txt")],
        );
        let client = reqwest::Client::new();
        let err = download_verified(&client, &release, "asset.zip", &|_| {}).await.unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"), "{err}");
    }

    #[tokio::test]
    async fn download_verified_requires_checksums_file() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/asset.zip"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hello world".to_vec()))
            .mount(&server)
            .await;
        let release = release_with_assets(&server.uri(), &[("asset.zip", "/asset.zip")]);
        let client = reqwest::Client::new();
        let err = download_verified(&client, &release, "asset.zip", &|_| {}).await.unwrap_err();
        assert!(err.to_string().to_lowercase().contains("sha256sums"), "{err}");
    }

    #[tokio::test]
    async fn download_verified_requires_checksum_entry_for_asset() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/asset.zip"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hello world".to_vec()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/SHA256SUMS.txt"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(format!("{}  other-file.zip\n", "a".repeat(64))),
            )
            .mount(&server)
            .await;
        let release = release_with_assets(
            &server.uri(),
            &[("asset.zip", "/asset.zip"), ("SHA256SUMS.txt", "/SHA256SUMS.txt")],
        );
        let client = reqwest::Client::new();
        let err = download_verified(&client, &release, "asset.zip", &|_| {}).await.unwrap_err();
        assert!(err.to_string().contains("no entry"), "{err}");
    }

    #[test]
    fn parse_sha256sums_accepts_both_formats() {
        let digest_a = "a".repeat(64);
        let digest_b = "b".repeat(64);
        let text = format!("{digest_a}  file-a.zip\n{digest_b} *file-b.zip\n");
        assert_eq!(parse_sha256sums(&text, "file-a.zip"), Some(digest_a));
        assert_eq!(parse_sha256sums(&text, "file-b.zip"), Some(digest_b));
        assert_eq!(parse_sha256sums(&text, "missing.zip"), None);
    }

    #[test]
    fn compare_handles_v_prefix_prerelease_dev_and_garbage() {
        assert_eq!(compare("v1.2.3", "1.2.3"), VersionStatus::UpToDate);
        assert_eq!(compare("1.0.0", "1.2.0"), VersionStatus::Outdated);
        assert_eq!(compare("2.0.0", "v1.2.0"), VersionStatus::Ahead);
        assert_eq!(compare("1.2.0-beta.1", "1.2.0"), VersionStatus::Outdated);
        assert_eq!(compare("@project-version@", "1.2.0"), VersionStatus::Development);
        assert_eq!(compare("not-a-version", "1.2.0"), VersionStatus::Unknown);
        assert_eq!(compare("1.2", "1.2.0"), VersionStatus::UpToDate);
    }

    fn gh_release(tag: &str, draft: bool, prerelease: bool) -> GhRelease {
        GhRelease {
            tag_name: tag.to_owned(),
            name: Some(tag.to_owned()),
            body: None,
            html_url: format!("https://github.com/SideQuest-Guild/addon/releases/tag/{tag}"),
            published_at: None,
            assets: Vec::new(),
            draft,
            prerelease,
        }
    }

    #[test]
    fn select_releases_drops_drafts_and_prereleases_and_sorts_newest_first() {
        // Deliberately out of order and interleaved with a draft and a prerelease, the way
        // GitHub's API might if it sorts by creation time rather than semver.
        let parsed = vec![
            gh_release("v1.0.0", false, false),
            gh_release("v1.2.0", false, false),
            gh_release("v2.0.0-draft", true, false),
            gh_release("v1.1.0-rc.1", false, true),
            gh_release("v1.1.0", false, false),
        ];
        let releases = select_releases(parsed);
        let versions: Vec<&str> = releases.iter().map(|r| r.version.as_str()).collect();
        assert_eq!(versions, vec!["1.2.0", "1.1.0", "1.0.0"]);
    }

    #[test]
    fn verify_sha256_accepts_matching_hash_case_insensitively() {
        let digest = sha256_hex(b"hello world");
        assert!(verify_sha256(b"hello world", &digest.to_uppercase(), "asset").is_ok());
    }

    #[test]
    fn verify_sha256_rejects_mismatch() {
        let digest = sha256_hex(b"hello world");
        let err = verify_sha256(b"not hello world", &digest, "asset").unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"), "{err}");
    }

    #[test]
    fn find_zip_asset_skips_companion_archives_and_non_zip() {
        let release = release_with_assets(
            "https://example.invalid",
            &[
                ("Polestar-Recorder-0.4.5.2.zip", "/recorder.zip"),
                ("Polestar-0.4.5.2.exe", "/polestar.exe"),
                ("Polestar-0.4.5.2.zip", "/polestar.zip"),
                ("SHA256SUMS", "/SHA256SUMS"),
            ],
        );
        let found = find_zip_asset(&release, "Polestar-", &["recorder"]).unwrap();
        assert_eq!(found.name, "Polestar-0.4.5.2.zip");
    }

    #[test]
    fn find_zip_asset_matches_prefix_case_insensitively() {
        let release = release_with_assets(
            "https://example.invalid",
            &[("sidequest-express-1.1.1.zip", "/a")],
        );
        let found = find_zip_asset(&release, "SideQuest-Express-", &[]).unwrap();
        assert_eq!(found.name, "sidequest-express-1.1.1.zip");
    }

    #[test]
    fn find_zip_asset_returns_none_without_a_match() {
        let release = release_with_assets(
            "https://example.invalid",
            &[("Polestar-Recorder-0.4.5.2.zip", "/recorder.zip"), ("SHA256SUMS", "/s")],
        );
        assert!(find_zip_asset(&release, "Polestar-", &["recorder"]).is_none());
    }

    #[test]
    fn find_checksums_asset_accepts_with_and_without_extension() {
        let with_ext = release_with_assets("https://example.invalid", &[("SHA256SUMS.txt", "/a")]);
        assert_eq!(find_checksums_asset(&with_ext).unwrap().name, "SHA256SUMS.txt");

        let without_ext = release_with_assets("https://example.invalid", &[("SHA256SUMS", "/a")]);
        assert_eq!(find_checksums_asset(&without_ext).unwrap().name, "SHA256SUMS");

        let neither = release_with_assets("https://example.invalid", &[("checksums.txt", "/a")]);
        assert!(find_checksums_asset(&neither).is_none());
    }

    #[test]
    fn select_releases_keep_prerelease_drops_drafts_keeps_prerelease_sorts_newest() {
        // Express's situation: the only published release so far is a beta/prerelease.
        let parsed = vec![
            gh_release("v2.0.0-draft", true, false),
            gh_release("v1.1.1", false, true),
            gh_release("v1.0.0", false, false),
        ];
        let releases = select_releases_keep_prerelease(parsed);
        let versions: Vec<&str> = releases.iter().map(|r| r.version.as_str()).collect();
        assert_eq!(versions, vec!["1.1.1", "1.0.0"]);
    }

    #[tokio::test]
    async fn download_asset_verified_accepts_matching_checksum() {
        let server = MockServer::start().await;
        let payload = b"express guide bytes".to_vec();
        let digest = sha256_hex(&payload);
        Mock::given(method("GET"))
            .and(path("/asset.zip"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(payload.clone()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/SHA256SUMS"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(format!("{digest}  asset.zip\n")),
            )
            .mount(&server)
            .await;
        let asset =
            Asset { name: "asset.zip".into(), url: format!("{}/asset.zip", server.uri()), size: 0 };
        let checksums = Asset {
            name: "SHA256SUMS".into(),
            url: format!("{}/SHA256SUMS", server.uri()),
            size: 0,
        };
        let client = reqwest::Client::new();
        let bytes =
            download_asset_verified(&client, &asset, &checksums, 1024, &|_| {}).await.unwrap();
        assert_eq!(bytes, payload);
    }

    #[tokio::test]
    async fn download_asset_verified_rejects_checksum_mismatch() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/asset.zip"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hello world".to_vec()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/SHA256SUMS"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(format!("{}  asset.zip\n", "0".repeat(64))),
            )
            .mount(&server)
            .await;
        let asset =
            Asset { name: "asset.zip".into(), url: format!("{}/asset.zip", server.uri()), size: 0 };
        let checksums = Asset {
            name: "SHA256SUMS".into(),
            url: format!("{}/SHA256SUMS", server.uri()),
            size: 0,
        };
        let client = reqwest::Client::new();
        let err =
            download_asset_verified(&client, &asset, &checksums, 1024, &|_| {}).await.unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"), "{err}");
    }

    #[tokio::test]
    async fn download_asset_verified_requires_checksum_entry_for_asset() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/asset.zip"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hello world".to_vec()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/SHA256SUMS"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(format!("{}  other-file.zip\n", "a".repeat(64))),
            )
            .mount(&server)
            .await;
        let asset =
            Asset { name: "asset.zip".into(), url: format!("{}/asset.zip", server.uri()), size: 0 };
        let checksums = Asset {
            name: "SHA256SUMS".into(),
            url: format!("{}/SHA256SUMS", server.uri()),
            size: 0,
        };
        let client = reqwest::Client::new();
        let err =
            download_asset_verified(&client, &asset, &checksums, 1024, &|_| {}).await.unwrap_err();
        assert!(err.to_string().contains("no entry"), "{err}");
    }
}
