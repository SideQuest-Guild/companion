//! Talks to the sidequest-guild.com API: uploads `SQX1:` exports, tests the sync token, and fetches the staged
//! `SQI1:` game import. Mirrors `../addon/uploader/src/sidequest_sync/upload.py`'s error handling.

use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use thiserror::Error;

use crate::release;

/// One `reqwest::Client`, reused across requests: rustls, a 30s timeout, and an identifying user agent.
pub fn client() -> Result<Client> {
    Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .user_agent(format!(
            "SideQuestCompanion/{} (+https://github.com/SideQuest-Guild/companion)",
            env!("CARGO_PKG_VERSION")
        ))
        .build()
        .context("building HTTP client")
}

#[derive(Debug, Error)]
pub enum ApiError {
    #[error("The site rejected the export: {0}")]
    BadRequest(String),
    #[error("Not authenticated: your sync token is missing or invalid.")]
    Unauthorized,
    #[error("Forbidden: {0}")]
    Forbidden(String),
    #[error("Site returned HTTP {0}: {1}")]
    Server(u16, String),
    #[error("Could not reach {0}: {1}")]
    Network(String, String),
    #[error("Timed out talking to {0}")]
    Timeout(String),
    #[error("Site returned a response that was not valid JSON")]
    InvalidJson,
    #[error("The site doesn't know this request (HTTP 404); it may not be updated yet.")]
    NotFound,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct NewUpdated {
    pub new: u32,
    pub updated: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct NewUpdatedVoided {
    pub new: u32,
    pub updated: u32,
    pub voided: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Updated {
    pub updated: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct New {
    pub new: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct SignupCounts {
    pub applied: u32,
    pub skipped_older: u32,
    pub unlinked: u32,
}

/// `event_id` is `null` when the night didn't match a site event.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Attendance {
    pub event_id: Option<String>,
    pub marked: u32,
}

/// The site's response to a successful `/api/epgp/imports` upload. Every section beyond `sessions`/`encounters`/
/// `loot`/`awards`/`unlinked_characters`/`attendance` is optional so an older or newer site's response still
/// deserializes.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ImportResult {
    pub recorder: String,
    pub sessions: NewUpdated,
    pub encounters: NewUpdated,
    pub loot: NewUpdatedVoided,
    pub awards: NewUpdatedVoided,
    pub unlinked_characters: Vec<String>,
    pub attendance: Option<Attendance>,
    pub roster: Option<Updated>,
    pub professions: Option<Updated>,
    pub signups: Option<SignupCounts>,
    pub bank: Option<New>,
    pub announcements: Option<New>,
    pub recruits: Option<NewUpdated>,
    pub member_notes: Option<NewUpdatedVoided>,
    /// Additive: `"officer"` or `"member"`, defaulting to `"officer"` for a site that predates it. Tells the
    /// companion which worded success message to show for this upload.
    pub scope: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GameImport {
    pub payload: String,
    pub generated_at: DateTime<Utc>,
}

/// `GET {site}/api/epgp/sync-tokens/me`: who the presented token belongs to, as the website sees them. Nothing
/// about the guild is shown to the UI before this succeeds.
#[derive(Debug, Clone, Deserialize)]
pub struct Me {
    pub display_name: String,
    #[serde(default)]
    pub avatar_url: Option<String>,
    pub is_officer: bool,
    #[serde(default)]
    pub is_guild_member: bool,
    /// The member's private calendar link, if the site has one on file. Never persisted to `settings.json`.
    #[serde(default)]
    pub calendar_url: Option<String>,
    #[serde(default)]
    pub token_name: String,
}

/// `POST {site}/api/epgp/device-authorizations`: a one-time code pair for browser sign-in.
#[derive(Debug, Clone, Deserialize)]
pub struct DeviceAuthorization {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri_complete: String,
    pub expires_in: u64,
    pub interval: u64,
}

/// One poll of `POST {site}/api/epgp/device-authorizations/token`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceTokenPoll {
    Pending,
    /// Polled faster than the site's interval; wait longer.
    SlowDown,
    Denied,
    /// Expired, already used, or unknown.
    Expired,
    Approved {
        token: String,
    },
}

#[derive(Deserialize)]
struct DeviceTokenBody {
    status: String,
    #[serde(default)]
    token: Option<String>,
}

fn device_authorizations_url(site: &str) -> String {
    format!("{}/api/epgp/device-authorizations", site.trim_end_matches('/'))
}

fn imports_url(site: &str) -> String {
    format!("{}/api/epgp/imports", site.trim_end_matches('/'))
}

fn game_import_url(site: &str) -> String {
    format!("{}/api/epgp/game-import", site.trim_end_matches('/'))
}

fn me_url(site: &str) -> String {
    format!("{}/api/epgp/sync-tokens/me", site.trim_end_matches('/'))
}

fn map_send_error(site: &str, err: reqwest::Error) -> ApiError {
    if err.is_timeout() {
        ApiError::Timeout(site.to_owned())
    } else {
        ApiError::Network(site.to_owned(), err.to_string())
    }
}

/// Pull a human-readable message out of a JSON error body's `detail`, `message` or `error` string field, if any.
fn extract_message(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let obj = value.as_object()?;
    ["detail", "message", "error"]
        .into_iter()
        .find_map(|key| obj.get(key).and_then(|v| v.as_str()).map(str::to_owned))
}

async fn handle_response<T: for<'de> Deserialize<'de>>(
    site: &str,
    resp: reqwest::Response,
) -> Result<T, ApiError> {
    let status = resp.status();
    if status.is_success() {
        let bytes = resp.bytes().await.map_err(|err| map_send_error(site, err))?;
        return serde_json::from_slice(&bytes).map_err(|_| ApiError::InvalidJson);
    }
    Err(api_error_from_response(resp).await)
}

/// Turns a non-success response into an [`ApiError`], pulling a message out of its JSON body if any. Shared
/// by [`handle_response`] and [`download_private_app_asset`], which streams a successful response's bytes
/// itself instead of decoding JSON.
async fn api_error_from_response(resp: reqwest::Response) -> ApiError {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    let message = extract_message(&body);
    match status {
        StatusCode::BAD_REQUEST => {
            ApiError::BadRequest(message.unwrap_or_else(|| status.to_string()))
        }
        StatusCode::UNAUTHORIZED => ApiError::Unauthorized,
        StatusCode::FORBIDDEN => ApiError::Forbidden(message.unwrap_or_else(|| {
            "your account is no longer an officer, or the token was revoked.".to_owned()
        })),
        StatusCode::NOT_FOUND => ApiError::NotFound,
        other => ApiError::Server(other.as_u16(), message.unwrap_or_else(|| other.to_string())),
    }
}

/// `POST {site}/api/epgp/imports` with `{"payload": payload}`. Auth is resolved before the payload is decoded, so
/// an empty payload is a side-effect-free way to check the token ([`test_token`]).
pub async fn upload(
    client: &Client,
    site: &str,
    token: &str,
    payload: &str,
) -> Result<ImportResult, ApiError> {
    let resp = client
        .post(imports_url(site))
        .bearer_auth(token)
        .json(&serde_json::json!({ "payload": payload }))
        .send()
        .await
        .map_err(|err| map_send_error(site, err))?;
    handle_response(site, resp).await
}

/// Check whether `token` is valid without uploading anything: an empty payload is auth-checked before it's
/// decoded, so 400 (bad export) means the token is fine, while 401/403 mean the token itself is the problem.
pub async fn test_token(client: &Client, site: &str, token: &str) -> Result<(), ApiError> {
    match upload(client, site, token, "").await {
        Ok(_) | Err(ApiError::BadRequest(_)) => Ok(()),
        Err(err) => Err(err),
    }
}

/// `GET {site}/api/epgp/game-import`. An old site answers 401 to a token-authenticated request here even when the
/// token is valid; callers that already confirmed the token with [`test_token`] should treat `Unauthorized` from
/// this call as "site doesn't support staging yet", not a credential problem.
pub async fn game_import(client: &Client, site: &str, token: &str) -> Result<GameImport, ApiError> {
    let resp = client
        .get(game_import_url(site))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|err| map_send_error(site, err))?;
    handle_response(site, resp).await
}

/// `GET {site}/api/epgp/sync-tokens/me` with the presented token. 401 means the token is missing, invalid or
/// revoked; 403 means the owner is not (or no longer) a guild member (the body reveals nothing else); 404 means
/// an older site that doesn't have this route yet (callers fall back to [`test_token`]).
pub async fn me(client: &Client, site: &str, token: &str) -> Result<Me, ApiError> {
    let resp = client
        .get(me_url(site))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|err| map_send_error(site, err))?;
    handle_response(site, resp).await
}

/// `DELETE {site}/api/epgp/sync-tokens/me`: revoke the presenting token. 204 on success, 401 if it was already
/// invalid.
pub async fn revoke_me(client: &Client, site: &str, token: &str) -> Result<(), ApiError> {
    let resp = client
        .delete(me_url(site))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|err| map_send_error(site, err))?;
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    let body = resp.text().await.unwrap_or_default();
    let message = extract_message(&body);
    Err(match status {
        StatusCode::UNAUTHORIZED => ApiError::Unauthorized,
        StatusCode::FORBIDDEN => {
            ApiError::Forbidden(message.unwrap_or_else(|| "forbidden".to_owned()))
        }
        StatusCode::NOT_FOUND => ApiError::NotFound,
        other => ApiError::Server(other.as_u16(), message.unwrap_or_else(|| other.to_string())),
    })
}

fn pulls_url(site: &str) -> String {
    format!("{}/api/pulls", site.trim_end_matches('/'))
}

/// `POST {site}/api/pulls`'s response: 201 for a new pull, 200 when the site already had one (dedupes by
/// guild + encounter + start time within the window the contract describes).
#[derive(Debug, Clone, Deserialize)]
pub struct PullUploadResponse {
    pub id: String,
    pub url: String,
    #[serde(default)]
    pub duplicate: bool,
}

/// `POST {site}/api/pulls` with the gzip-compressed `PullSummary v1` body (`Content-Encoding: gzip`), bearer
/// auth with the sync token. Errors map the same way as every other upload.
pub async fn upload_pull(
    client: &Client,
    site: &str,
    token: &str,
    gzipped_body: Vec<u8>,
) -> Result<PullUploadResponse, ApiError> {
    let resp = client
        .post(pulls_url(site))
        .bearer_auth(token)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(reqwest::header::CONTENT_ENCODING, "gzip")
        .body(gzipped_body)
        .send()
        .await
        .map_err(|err| map_send_error(site, err))?;
    handle_response(site, resp).await
}

fn pull_url(site: &str, id: &str) -> String {
    format!("{}/api/pulls/{}", site.trim_end_matches('/'), id)
}

/// `Pull.review_status`: whether the bot has posted a review yet; mirrors the site's `ReviewStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullReviewStatus {
    Pending,
    Done,
    Failed,
    Skipped,
}

/// `PullDetail.review`, just the fields the after-pull recap needs.
#[derive(Debug, Clone, Deserialize)]
pub struct PullDetailReview {
    pub headline: Option<String>,
    #[serde(default)]
    pub analysis: Option<PullDetailAnalysis>,
}

/// `Review.analysis`, just the callouts the recap turns into lines.
#[derive(Debug, Clone, Deserialize)]
pub struct PullDetailAnalysis {
    pub callouts: Vec<PullDetailCallout>,
}

/// `PullAnalysis.callouts[]`, just the fields the recap's lines need.
#[derive(Debug, Clone, Deserialize)]
pub struct PullDetailCallout {
    pub kind: String,
    pub name: String,
    pub text: String,
}

/// Player identity for cast history and the deaths-only fallback recap.
#[derive(Debug, Clone, Deserialize)]
pub struct PullDetailUnit {
    pub name: String,
    #[serde(default)]
    pub guid: String,
}

/// `PullSummary.deaths[].killing_blow`, just the field the deaths-only fallback recap needs.
#[derive(Debug, Clone, Deserialize)]
pub struct PullDetailKillingBlow {
    pub spell: String,
}

/// `PullSummary.deaths[]`, just the fields the deaths-only fallback recap needs.
#[derive(Debug, Clone, Deserialize)]
pub struct PullDetailDeath {
    pub unit: usize,
    pub t: i64,
    pub killing_blow: Option<PullDetailKillingBlow>,
}

/// `PullDetail.summary`, just the fields the in-game recap needs.
#[derive(Debug, Clone, Deserialize)]
pub struct PullDetailSummary {
    #[serde(default)]
    pub units: Vec<PullDetailUnit>,
    #[serde(default)]
    pub deaths: Vec<PullDetailDeath>,
    pub player_casts: Option<Vec<crate::combatlog::types::PlayerCast>>,
}

/// Response for `GET {site}/api/pulls/{id}` (public, no auth, unguessable id): just the fields the after-pull
/// recap needs, not the full page payload.
#[derive(Debug, Clone, Deserialize)]
pub struct PullDetail {
    pub id: String,
    pub url: String,
    pub encounter_name: String,
    pub success: bool,
    pub boss_hp_pct_end: Option<f64>,
    pub fight_ms: i64,
    pub started_at: DateTime<Utc>,
    pub attempt: i64,
    pub review_status: PullReviewStatus,
    pub summary: PullDetailSummary,
    pub review: Option<PullDetailReview>,
}

/// `GET {site}/api/pulls/{id}`: public, no auth, the id is unguessable. 404 if the id doesn't exist.
pub async fn get_pull(client: &Client, site: &str, id: &str) -> Result<PullDetail, ApiError> {
    let resp =
        client.get(pull_url(site, id)).send().await.map_err(|err| map_send_error(site, err))?;
    handle_response(site, resp).await
}

/// Polls `GET {site}/api/pulls/{id}` every `interval` until `review_status` is no longer `Pending`, or
/// `timeout` has elapsed since the first call -- whichever comes first. Always returns the last response it
/// got (even a still-`Pending` one on timeout); only a request error short-circuits it.
pub async fn poll_pull_until_reviewed(
    client: &Client,
    site: &str,
    id: &str,
    interval: Duration,
    timeout: Duration,
) -> Result<PullDetail, ApiError> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let detail = get_pull(client, site, id).await?;
        if detail.review_status != PullReviewStatus::Pending
            || tokio::time::Instant::now() >= deadline
        {
            return Ok(detail);
        }
        tokio::time::sleep(interval).await;
    }
}

/// `GET {site}/api/epgp/standings` with the sync token (accepts session or sync token on the site).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct StandingsResponse {
    pub rows: Vec<StandingsRowDto>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct StandingsRowDto {
    pub name: String,
    #[serde(rename = "class")]
    pub wow_class: Option<String>,
    pub ep: f64,
    pub gp: f64,
    pub pr: f64,
    pub trial: bool,
}

fn standings_url(site: &str) -> String {
    format!("{}/api/epgp/standings", site.trim_end_matches('/'))
}

pub async fn standings(
    client: &Client,
    site: &str,
    token: &str,
) -> Result<StandingsResponse, ApiError> {
    let resp = client
        .get(standings_url(site))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|err| map_send_error(site, err))?;
    handle_response(site, resp).await
}

/// `GET {site}/api/events/?when=upcoming` with the sync token: site-scheduled events, not only the ICS feed.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct EventCountsDto {
    pub signed: u32,
    pub tentative: u32,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct EventMySignupDto {
    pub status: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EventSummaryDto {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub starts_at: DateTime<Utc>,
    #[serde(default)]
    pub ends_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub counts: Option<EventCountsDto>,
    /// Additive: not every site version reports the caller's own answer on the list endpoint.
    #[serde(default)]
    pub my_signup: Option<EventMySignupDto>,
}

fn events_url(site: &str) -> String {
    format!("{}/api/events/?when=upcoming", site.trim_end_matches('/'))
}

pub async fn events(
    client: &Client,
    site: &str,
    token: &str,
) -> Result<Vec<EventSummaryDto>, ApiError> {
    let resp = client
        .get(events_url(site))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|err| map_send_error(site, err))?;
    handle_response(site, resp).await
}

/// `GET {site}/api/events/{event_id}/recruitment` with the sync token: one drive's leaderboard and recruits.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct DriveLeaderDto {
    pub inviter: String,
    pub invited: u32,
    pub counting: u32,
    pub qualified: u32,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct DriveRecruitDto {
    pub recruit: String,
    pub inviter: String,
    pub status: String,
    pub qualifies_at: Option<DateTime<Utc>>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RecruitmentDriveDto {
    pub event_id: String,
    pub title: String,
    #[serde(default)]
    pub leaders: Vec<DriveLeaderDto>,
    #[serde(default)]
    pub recruits: Vec<DriveRecruitDto>,
}

fn recruitment_url(site: &str, event_id: &str) -> String {
    format!("{}/api/events/{}/recruitment", site.trim_end_matches('/'), event_id)
}

pub async fn recruitment_drive(
    client: &Client,
    site: &str,
    token: &str,
    event_id: &str,
) -> Result<RecruitmentDriveDto, ApiError> {
    let resp = client
        .get(recruitment_url(site, event_id))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|err| map_send_error(site, err))?;
    handle_response(site, resp).await
}

/// `GET {site}/api/guild/roster` with the sync token: the member roster, alts grouped under their main.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct GuildRosterCharacterDto {
    pub name: String,
    #[serde(rename = "class")]
    pub wow_class: Option<String>,
    pub level: u32,
    pub last_seen_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct GuildRosterMemberDto {
    pub name: String,
    pub rank: Option<String>,
    #[serde(default)]
    pub characters: Vec<GuildRosterCharacterDto>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct GuildRosterResponse {
    pub members: Vec<GuildRosterMemberDto>,
}

fn guild_roster_url(site: &str) -> String {
    format!("{}/api/guild/roster", site.trim_end_matches('/'))
}

pub async fn guild_roster(
    client: &Client,
    site: &str,
    token: &str,
) -> Result<GuildRosterResponse, ApiError> {
    let resp = client
        .get(guild_roster_url(site))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|err| map_send_error(site, err))?;
    handle_response(site, resp).await
}

/// `GET {site}/api/guild/news` with the sync token: the latest guild news/announcements, newest first.
#[derive(Debug, Clone, Deserialize)]
pub struct GuildNewsItemDto {
    pub id: String,
    pub at: DateTime<Utc>,
    pub text: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct GuildNewsResponse {
    pub items: Vec<GuildNewsItemDto>,
}

fn guild_news_url(site: &str) -> String {
    format!("{}/api/guild/news", site.trim_end_matches('/'))
}

pub async fn guild_news(
    client: &Client,
    site: &str,
    token: &str,
) -> Result<GuildNewsResponse, ApiError> {
    let resp = client
        .get(guild_news_url(site))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|err| map_send_error(site, err))?;
    handle_response(site, resp).await
}

/// Start browser sign-in. `device_name` (e.g. the computer's name) is shown on the authorize page and becomes part
/// of the minted token's name. A site without browser sign-in answers 404 ([`ApiError::NotFound`]).
pub async fn start_device_authorization(
    client: &Client,
    site: &str,
    device_name: &str,
) -> Result<DeviceAuthorization, ApiError> {
    let resp = client
        .post(device_authorizations_url(site))
        .json(&serde_json::json!({ "device_name": device_name }))
        .send()
        .await
        .map_err(|err| map_send_error(site, err))?;
    handle_response(site, resp).await
}

/// Ask whether the officer has approved yet. The token is handed over exactly once, on the first poll after approval.
pub async fn poll_device_token(
    client: &Client,
    site: &str,
    device_code: &str,
) -> Result<DeviceTokenPoll, ApiError> {
    let resp = client
        .post(format!("{}/token", device_authorizations_url(site)))
        .json(&serde_json::json!({ "device_code": device_code }))
        .send()
        .await
        .map_err(|err| map_send_error(site, err))?;
    let body: DeviceTokenBody = handle_response(site, resp).await?;
    Ok(match (body.status.as_str(), body.token) {
        ("approved", Some(token)) if !token.is_empty() => DeviceTokenPoll::Approved { token },
        ("pending", _) => DeviceTokenPoll::Pending,
        ("slow_down", _) => DeviceTokenPoll::SlowDown,
        ("denied", _) => DeviceTokenPoll::Denied,
        _ => DeviceTokenPoll::Expired,
    })
}

fn pluralize(n: u32, noun: &str) -> Option<String> {
    (n > 0).then(|| format!("{n} {noun}{}", if n == 1 { "" } else { "s" }))
}

/// Like [`pluralize`], but for a noun that doesn't take an `-s` plural (e.g. "loot").
fn count_invariant(n: u32, noun: &str) -> Option<String> {
    (n > 0).then(|| format!("{n} {noun}"))
}

/// A one-line summary for the history list, e.g. `2 sessions, 14 loot, 31 awards, roster updated`.
pub fn summary(result: &ImportResult) -> String {
    let mut parts = Vec::new();
    parts.extend(pluralize(result.sessions.new + result.sessions.updated, "session"));
    parts.extend(pluralize(result.encounters.new + result.encounters.updated, "encounter"));
    parts.extend(count_invariant(result.loot.new + result.loot.updated, "loot"));
    parts.extend(pluralize(result.awards.new + result.awards.updated, "award"));
    parts.extend(pluralize(result.bank.map(|b| b.new).unwrap_or(0), "bank entry"));
    parts.extend(pluralize(result.announcements.map(|a| a.new).unwrap_or(0), "announcement"));
    parts.extend(pluralize(result.recruits.map(|r| r.new + r.updated).unwrap_or(0), "recruit"));
    parts.extend(pluralize(
        result.member_notes.map(|m| m.new + m.updated).unwrap_or(0),
        "member note",
    ));
    parts.extend(pluralize(result.signups.map(|s| s.applied).unwrap_or(0), "signup"));
    if result.roster.is_some_and(|r| r.updated > 0) {
        parts.push("roster updated".to_owned());
    }
    if result.professions.is_some_and(|p| p.updated > 0) {
        parts.push("professions updated".to_owned());
    }
    if parts.is_empty() { "No changes".to_owned() } else { parts.join(", ") }
}

// --- Private apps -------------------------------------------------------------------------------------------
//
// The website's generic "private apps" feature: a signed-in member sees only the apps an officer allowlisted
// them for, by slug. Nothing here names a specific product -- `slug`, `name` and `summary` come entirely from
// the site.

fn private_apps_url(site: &str) -> String {
    format!("{}/api/private-apps", site.trim_end_matches('/'))
}

fn private_app_release_url(site: &str, slug: &str) -> String {
    format!("{}/api/private-apps/{}/release", site.trim_end_matches('/'), slug)
}

fn private_app_asset_url(site: &str, slug: &str, name: &str) -> String {
    format!("{}/api/private-apps/{}/release/assets/{}", site.trim_end_matches('/'), slug, name)
}

/// One entry from `GET {site}/api/private-apps`.
#[derive(Debug, Clone, Deserialize)]
pub struct PrivateAppDto {
    pub slug: String,
    pub name: String,
    pub summary: String,
}

/// One asset from `GET {site}/api/private-apps/{slug}/release`, with the checksum the site vouches for
/// (computed from the upstream release's `SHA256SUMS.txt`, so this is the only verification a client needs).
#[derive(Debug, Clone, Deserialize)]
pub struct PrivateAppAssetDto {
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

/// `GET {site}/api/private-apps/{slug}/release`'s body: the app's latest GitHub release, as the site sees it.
#[derive(Debug, Clone, Deserialize)]
pub struct PrivateAppReleaseDto {
    pub tag: String,
    pub version: String,
    pub published_at: Option<DateTime<Utc>>,
    pub notes: String,
    pub assets: Vec<PrivateAppAssetDto>,
}

/// `GET {site}/api/private-apps`: the private apps the signed-in member can access (empty when the feature
/// is off site-side, or the member isn't allowlisted for any).
pub async fn private_apps(
    client: &Client,
    site: &str,
    token: &str,
) -> Result<Vec<PrivateAppDto>, ApiError> {
    let resp = client
        .get(private_apps_url(site))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|err| map_send_error(site, err))?;
    handle_response(site, resp).await
}

/// `GET {site}/api/private-apps/{slug}/release`.
pub async fn private_app_release(
    client: &Client,
    site: &str,
    token: &str,
    slug: &str,
) -> Result<PrivateAppReleaseDto, ApiError> {
    let resp = client
        .get(private_app_release_url(site, slug))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|err| map_send_error(site, err))?;
    handle_response(site, resp).await
}

/// `GET {site}/api/private-apps/{slug}/release/assets/{asset_name}` with the sync token: the site answers
/// with a `302` to GitHub's short-lived signed asset URL, which `client` follows automatically. Because that
/// redirect crosses hosts, reqwest drops the `Authorization` header before following it, so the sync token
/// never reaches GitHub. The bytes are then verified against `expected_sha256` (from the same release
/// listing) before being returned, capped at [`release::APP_MAX_BYTES`] -- the same limit the companion
/// applies to its own update.
pub async fn download_private_app_asset(
    client: &Client,
    site: &str,
    token: &str,
    slug: &str,
    asset_name: &str,
    expected_sha256: &str,
    progress: &(dyn Fn(f32) + Send + Sync),
) -> Result<Vec<u8>> {
    let url = private_app_asset_url(site, slug, asset_name);
    let resp = client
        .get(&url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|err| map_send_error(site, err))?;
    if !resp.status().is_success() {
        return Err(api_error_from_response(resp).await.into());
    }
    let bytes = release::stream_capped(resp, &url, release::APP_MAX_BYTES, progress).await?;
    release::verify_sha256(&bytes, expected_sha256, asset_name)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    async fn poll_with(body: serde_json::Value) -> DeviceTokenPoll {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/epgp/device-authorizations/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
        poll_device_token(&client().unwrap(), &server.uri(), "dc").await.unwrap()
    }

    #[tokio::test]
    async fn device_token_poll_maps_each_status() {
        use serde_json::json;
        assert_eq!(poll_with(json!({"status": "pending"})).await, DeviceTokenPoll::Pending);
        assert_eq!(poll_with(json!({"status": "slow_down"})).await, DeviceTokenPoll::SlowDown);
        assert_eq!(poll_with(json!({"status": "denied"})).await, DeviceTokenPoll::Denied);
        assert_eq!(
            poll_with(json!({"status": "approved", "token": "sqs_x", "name": "n"})).await,
            DeviceTokenPoll::Approved { token: "sqs_x".to_owned() }
        );
        // An approval without a token, or a status this build doesn't know, never counts as signed in.
        assert_eq!(poll_with(json!({"status": "approved"})).await, DeviceTokenPoll::Expired);
        assert_eq!(poll_with(json!({"status": "something_new"})).await, DeviceTokenPoll::Expired);
    }

    #[tokio::test]
    async fn device_authorization_on_an_old_site_is_not_found() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/epgp/device-authorizations"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let err =
            start_device_authorization(&client().unwrap(), &server.uri(), "pc").await.unwrap_err();
        assert!(matches!(err, ApiError::NotFound));
    }

    #[tokio::test]
    async fn upload_parses_success_response() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/epgp/imports"))
            .and(header("authorization", "Bearer sqs_test"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "recorder": "Alice",
                "sessions": {"new": 2, "updated": 0},
                "encounters": {"new": 1, "updated": 0},
                "loot": {"new": 14, "updated": 0, "voided": 0},
                "awards": {"new": 31, "updated": 0, "voided": 0},
                "unlinked_characters": [],
                "attendance": null,
                "roster": {"updated": 1}
            })))
            .mount(&server)
            .await;

        let result =
            upload(&client().unwrap(), &server.uri(), "sqs_test", "SQX1:abc").await.unwrap();
        assert_eq!(result.sessions.new, 2);
        assert_eq!(result.loot.new, 14);
        assert_eq!(result.roster.unwrap().updated, 1);
        assert_eq!(summary(&result), "2 sessions, 1 encounter, 14 loot, 31 awards, roster updated");
    }

    #[tokio::test]
    async fn upload_scope_defaults_to_none_for_an_older_site_and_parses_member_scope() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/epgp/imports"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "recorder": "Alice",
                "sessions": {"new": 0, "updated": 0},
                "encounters": {"new": 0, "updated": 0},
                "loot": {"new": 0, "updated": 0, "voided": 0},
                "awards": {"new": 0, "updated": 0, "voided": 0},
                "unlinked_characters": []
            })))
            .mount(&server)
            .await;
        let result =
            upload(&client().unwrap(), &server.uri(), "sqs_test", "SQX1:abc").await.unwrap();
        assert_eq!(result.scope, None, "an older site that doesn't send scope yet");

        let body: ImportResult = serde_json::from_str(
            r#"{"recorder": "Bob", "sessions": {"new": 0, "updated": 0}, "encounters": {"new": 0, "updated": 0},
                "loot": {"new": 0, "updated": 0, "voided": 0}, "awards": {"new": 0, "updated": 0, "voided": 0},
                "unlinked_characters": [], "signups": {"applied": 1}, "scope": "member"}"#,
        )
        .unwrap();
        assert_eq!(body.scope.as_deref(), Some("member"));
        assert_eq!(body.signups.unwrap().applied, 1);
    }

    #[tokio::test]
    async fn standings_tolerates_extra_and_missing_optional_fields() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/epgp/standings"))
            .and(header("authorization", "Bearer sqs_test"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "generated_at": "2024-01-01T00:00:00Z",
                "rules": {"ep": {}, "gp": {}, "chase_multiplier": 1.0, "legendary_gp": 0, "os_percent": 50,
                    "base_gp": 0, "min_gp": 0, "decay_percent": 10, "trial_days": 14,
                    "weekly_reset_weekday": 1, "weekly_reset_hour_utc": 10},
                "rows": [
                    {"member_id": 1, "name": "Kaelthorne", "main": null, "main_name": null, "class": "mage",
                        "characters": ["Kaelthorne"], "ep": 120.0, "gp": 60.0, "pr": 2.0, "trial": false},
                    {"member_id": 2, "name": "Brightwillow", "main": null, "characters": [], "ep": 10.0,
                        "gp": 10.0, "pr": 1.0, "trial": true}
                ]
            })))
            .mount(&server)
            .await;
        let resp = standings(&client().unwrap(), &server.uri(), "sqs_test").await.unwrap();
        assert_eq!(resp.rows.len(), 2);
        assert_eq!(resp.rows[0].name, "Kaelthorne");
        assert_eq!(resp.rows[0].wow_class.as_deref(), Some("mage"));
        assert_eq!(resp.rows[1].wow_class, None);
    }

    #[tokio::test]
    async fn events_parses_counts_and_tolerates_missing_my_signup() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/events/"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "11111111-1111-1111-1111-111111111111", "kind": "raid", "title": "Hyjal Summit",
                    "starts_at": "2024-06-01T00:00:00Z", "status": "scheduled",
                    "counts": {"signed": 18, "tentative": 2}}
            ])))
            .mount(&server)
            .await;
        let list = events(&client().unwrap(), &server.uri(), "sqs_test").await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].counts.as_ref().unwrap().signed, 18);
        assert!(list[0].my_signup.is_none(), "a site that doesn't report it yet");
    }

    #[tokio::test]
    async fn guild_roster_and_news_parse() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/guild/roster"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "taken_at": "2024-06-01T00:00:00Z",
                "members": [{"member_id": 1, "name": "Kaelthorne", "rank": "Officer", "raid_status": null,
                    "main": null, "characters": [{"name": "Kaelthorne", "class": "mage", "level": 80,
                        "zone": "Orgrimmar", "last_seen_at": "2024-06-01T00:00:00Z", "is_main": true}]}],
                "unlinked": []
            })))
            .mount(&server)
            .await;
        let roster = guild_roster(&client().unwrap(), &server.uri(), "sqs_test").await.unwrap();
        assert_eq!(roster.members.len(), 1);
        assert_eq!(roster.members[0].characters[0].level, 80);

        Mock::given(method("GET"))
            .and(path("/api/guild/news"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "items": [{"id": "22222222-2222-2222-2222-222222222222", "at": "2024-06-01T00:00:00Z",
                    "kind": "boss_kill", "text": "The guild defeated Ragnaros.", "character": null,
                    "item_id": null, "quality": null}]
            })))
            .mount(&server)
            .await;
        let news = guild_news(&client().unwrap(), &server.uri(), "sqs_test").await.unwrap();
        assert_eq!(news.items.len(), 1);
        assert_eq!(news.items[0].text, "The guild defeated Ragnaros.");
    }

    #[tokio::test]
    async fn recruitment_drive_parses_leaders_and_recruits() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/events/11111111-1111-1111-1111-111111111111/recruitment"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "event_id": "11111111-1111-1111-1111-111111111111", "title": "Autumn Drive",
                "starts_at": "2024-06-01T00:00:00Z", "ends_at": "2024-06-15T00:00:00Z",
                "settles_at": "2024-06-22T00:00:00Z", "reward_copper": 10000, "min_level": 10,
                "stay_days": 7, "totals": {"invited": 3, "joined": 2, "counting": 1, "qualified": 1,
                    "disqualified": 0, "paid": 0},
                "leaders": [{"inviter": "Kaelthorne", "member_name": "Kaelthorne", "discord_id": null,
                    "invited": 3, "joined": 2, "counting": 1, "qualified": 1}],
                "recruits": [{"recruit": "Newbie", "inviter": "Kaelthorne", "invited_at": "2024-06-02T00:00:00Z",
                    "joined_at": null, "qualifies_at": null, "status": "invited", "reason": null,
                    "paid_at": null}]
            })))
            .mount(&server)
            .await;
        let drive = recruitment_drive(
            &client().unwrap(),
            &server.uri(),
            "sqs_test",
            "11111111-1111-1111-1111-111111111111",
        )
        .await
        .unwrap();
        assert_eq!(drive.leaders[0].qualified, 1);
        assert_eq!(drive.recruits[0].recruit, "Newbie");
    }

    /// The exact body the real API returned for the addon's `export_v2.txt` fixture: a night with no matching
    /// event (`attendance.event_id` is null) and a section this build doesn't know (`conflicts`).
    #[test]
    fn parses_a_real_site_response_with_no_matching_event() {
        let body = r#"{"recorder": "Officername-Whitemane", "sessions": {"new": 0, "updated": 1},
            "encounters": {"new": 0, "updated": 1}, "loot": {"new": 0, "updated": 1, "voided": 0},
            "awards": {"new": 0, "updated": 4, "voided": 0},
            "unlinked_characters": ["dps1-whitemane", "healy-whitemane", "tanky-whitemane"],
            "attendance": {"event_id": null, "marked": 0}, "conflicts": [], "roster": {"updated": 3},
            "professions": {"updated": 1}, "signups": {"applied": 0, "skipped_older": 0, "unlinked": 1},
            "bank": {"new": 0}, "announcements": {"new": 0}, "recruits": {"new": 0, "updated": 1},
            "member_notes": {"new": 0, "updated": 1, "voided": 0}}"#;
        let result: ImportResult = serde_json::from_str(body).unwrap();
        assert_eq!(result.attendance, Some(Attendance { event_id: None, marked: 0 }));
        assert_eq!(result.unlinked_characters.len(), 3);
    }

    #[tokio::test]
    async fn upload_maps_400_to_bad_request_with_message() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/epgp/imports"))
            .respond_with(
                ResponseTemplate::new(400)
                    .set_body_json(serde_json::json!({"detail": "not a valid SQX1 export"})),
            )
            .mount(&server)
            .await;

        let err =
            upload(&client().unwrap(), &server.uri(), "sqs_test", "garbage").await.unwrap_err();
        assert!(matches!(&err, ApiError::BadRequest(m) if m == "not a valid SQX1 export"));
    }

    #[tokio::test]
    async fn upload_maps_401_to_unauthorized() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/epgp/imports"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let err =
            upload(&client().unwrap(), &server.uri(), "sqs_bad", "SQX1:abc").await.unwrap_err();
        assert!(matches!(err, ApiError::Unauthorized));
    }

    #[tokio::test]
    async fn upload_maps_403_to_forbidden_with_message() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/epgp/imports"))
            .respond_with(
                ResponseTemplate::new(403)
                    .set_body_json(serde_json::json!({"detail": "no longer an officer"})),
            )
            .mount(&server)
            .await;

        let err =
            upload(&client().unwrap(), &server.uri(), "sqs_test", "SQX1:abc").await.unwrap_err();
        assert!(matches!(&err, ApiError::Forbidden(m) if m == "no longer an officer"));
    }

    #[tokio::test]
    async fn upload_maps_500_to_server_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/epgp/imports"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let err =
            upload(&client().unwrap(), &server.uri(), "sqs_test", "SQX1:abc").await.unwrap_err();
        assert!(matches!(err, ApiError::Server(500, _)));
    }

    #[tokio::test]
    async fn test_token_succeeds_on_bad_request_and_fails_on_401() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/epgp/imports"))
            .and(wiremock::matchers::body_json(serde_json::json!({"payload": ""})))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;

        assert!(test_token(&client().unwrap(), &server.uri(), "sqs_ok").await.is_ok());
    }

    #[tokio::test]
    async fn test_token_fails_on_unauthorized() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/epgp/imports"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let err = test_token(&client().unwrap(), &server.uri(), "sqs_bad").await.unwrap_err();
        assert!(matches!(err, ApiError::Unauthorized));
    }

    #[tokio::test]
    async fn game_import_parses_payload_and_generated_at() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/epgp/game-import"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "payload": "SQI1:xyz",
                "generated_at": "2026-01-01T00:00:00Z"
            })))
            .mount(&server)
            .await;

        let result = game_import(&client().unwrap(), &server.uri(), "sqs_test").await.unwrap();
        assert_eq!(result.payload, "SQI1:xyz");
    }

    #[test]
    fn summary_reports_no_changes_when_everything_is_zero() {
        assert_eq!(summary(&ImportResult::default()), "No changes");
    }

    #[tokio::test]
    async fn me_parses_an_officer() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/epgp/sync-tokens/me"))
            .and(header("authorization", "Bearer sqs_officer"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "display_name": "Alice",
                "avatar_url": "https://example.com/a.png",
                "is_officer": true,
                "is_guild_member": true,
                "calendar_url": "https://example.com/cal.ics",
                "token_name": "Alice's PC"
            })))
            .mount(&server)
            .await;

        let me = me(&client().unwrap(), &server.uri(), "sqs_officer").await.unwrap();
        assert_eq!(me.display_name, "Alice");
        assert!(me.is_officer);
        assert_eq!(me.calendar_url.as_deref(), Some("https://example.com/cal.ics"));
    }

    #[tokio::test]
    async fn me_parses_a_member() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/epgp/sync-tokens/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "display_name": "Bob",
                "avatar_url": null,
                "is_officer": false,
                "is_guild_member": true,
                "calendar_url": null,
                "token_name": "Bob's Laptop"
            })))
            .mount(&server)
            .await;

        let me = me(&client().unwrap(), &server.uri(), "sqs_member").await.unwrap();
        assert_eq!(me.display_name, "Bob");
        assert!(!me.is_officer);
        assert_eq!(me.avatar_url, None);
        assert_eq!(me.calendar_url, None);
    }

    #[tokio::test]
    async fn me_maps_403_to_forbidden_when_not_a_guild_member() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/epgp/sync-tokens/me"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;

        let err = me(&client().unwrap(), &server.uri(), "sqs_ex_member").await.unwrap_err();
        assert!(matches!(err, ApiError::Forbidden(_)));
    }

    #[tokio::test]
    async fn me_maps_404_to_not_found_on_an_older_site() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/epgp/sync-tokens/me"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let err = me(&client().unwrap(), &server.uri(), "sqs_old_site").await.unwrap_err();
        assert!(matches!(err, ApiError::NotFound));
    }

    #[tokio::test]
    async fn me_maps_401_to_unauthorized() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/epgp/sync-tokens/me"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let err = me(&client().unwrap(), &server.uri(), "sqs_revoked").await.unwrap_err();
        assert!(matches!(err, ApiError::Unauthorized));
    }

    #[tokio::test]
    async fn revoke_me_succeeds_on_204() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/api/epgp/sync-tokens/me"))
            .and(header("authorization", "Bearer sqs_test"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        revoke_me(&client().unwrap(), &server.uri(), "sqs_test").await.unwrap();
    }

    #[tokio::test]
    async fn revoke_me_fails_on_401_when_already_invalid() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/api/epgp/sync-tokens/me"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let err = revoke_me(&client().unwrap(), &server.uri(), "sqs_bad").await.unwrap_err();
        assert!(matches!(err, ApiError::Unauthorized));
    }

    #[tokio::test]
    async fn upload_pull_sends_gzip_body_and_bearer_auth() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/pulls"))
            .and(header("authorization", "Bearer sqs_test"))
            .and(header("content-encoding", "gzip"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "abc123xyz789",
                "url": "https://sidequest-guild.com/pulls/pull/?id=abc123xyz789",
                "duplicate": false
            })))
            .mount(&server)
            .await;

        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        use std::io::Write as _;
        encoder.write_all(br#"{"v":1}"#).unwrap();
        let gzipped = encoder.finish().unwrap();

        let result =
            upload_pull(&client().unwrap(), &server.uri(), "sqs_test", gzipped).await.unwrap();
        assert_eq!(result.id, "abc123xyz789");
        assert!(!result.duplicate);
        assert!(result.url.contains("abc123xyz789"));
    }

    #[tokio::test]
    async fn upload_pull_duplicate_defaults_false_when_omitted() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/pulls"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "dup123",
                "url": "https://sidequest-guild.com/pulls/pull/?id=dup123"
            })))
            .mount(&server)
            .await;

        let result = upload_pull(&client().unwrap(), &server.uri(), "sqs_test", b"x".to_vec())
            .await
            .unwrap();
        assert!(!result.duplicate);
    }

    #[tokio::test]
    async fn upload_pull_maps_500_to_server_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/pulls"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let err = upload_pull(&client().unwrap(), &server.uri(), "sqs_test", b"x".to_vec())
            .await
            .unwrap_err();
        assert!(matches!(err, ApiError::Server(500, _)));
    }

    fn pull_detail_json(id: &str, review_status: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "url": format!("https://sidequest-guild.com/pulls/pull/?id={id}"),
            "zone": "Onyxia's Lair",
            "encounter_name": "Onyxia",
            "success": false,
            "boss_hp_pct_end": 36.6,
            "fight_ms": 713071,
            "started_at": "2026-12-15T03:38:57.515000Z",
            "attempt": 5,
            "night_id": "night1",
            "uploaded_by": "Coffee",
            "prev_id": null,
            "next_id": null,
            "softres_sheet_id": null,
            "summary": {"units": [], "deaths": []},
            "review": null,
            "review_status": review_status,
        })
    }

    #[tokio::test]
    async fn get_pull_parses_a_pending_review() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/pulls/abc123"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(pull_detail_json("abc123", "pending")),
            )
            .mount(&server)
            .await;

        let detail = get_pull(&client().unwrap(), &server.uri(), "abc123").await.unwrap();
        assert_eq!(detail.review_status, PullReviewStatus::Pending);
        assert_eq!(detail.attempt, 5);
        assert_eq!(detail.encounter_name, "Onyxia");
    }

    #[tokio::test]
    async fn get_pull_maps_404_to_not_found() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/pulls/missing"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let err = get_pull(&client().unwrap(), &server.uri(), "missing").await.unwrap_err();
        assert!(matches!(err, ApiError::NotFound));
    }

    #[tokio::test]
    async fn poll_pull_until_reviewed_stops_as_soon_as_the_status_leaves_pending() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/pulls/abc123"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(pull_detail_json("abc123", "pending")),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/pulls/abc123"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(pull_detail_json("abc123", "done")),
            )
            .mount(&server)
            .await;

        let detail = poll_pull_until_reviewed(
            &client().unwrap(),
            &server.uri(),
            "abc123",
            Duration::from_millis(5),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(detail.review_status, PullReviewStatus::Done);
    }

    #[tokio::test]
    async fn poll_pull_until_reviewed_gives_up_at_the_timeout_and_returns_the_pending_detail() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/pulls/abc123"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(pull_detail_json("abc123", "pending")),
            )
            .mount(&server)
            .await;

        let detail = poll_pull_until_reviewed(
            &client().unwrap(),
            &server.uri(),
            "abc123",
            Duration::from_millis(20),
            Duration::from_millis(50),
        )
        .await
        .unwrap();
        assert_eq!(detail.review_status, PullReviewStatus::Pending);
    }

    #[tokio::test]
    async fn poll_pull_until_reviewed_propagates_a_request_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/pulls/abc123"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let err = poll_pull_until_reviewed(
            &client().unwrap(),
            &server.uri(),
            "abc123",
            Duration::from_millis(5),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ApiError::Server(500, _)));
    }

    #[tokio::test]
    async fn private_apps_lists_accessible_apps() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/private-apps"))
            .and(header("authorization", "Bearer sqs_test"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"slug": "example-app", "name": "Example App", "summary": "A members-only tool."}
            ])))
            .mount(&server)
            .await;

        let apps = private_apps(&client().unwrap(), &server.uri(), "sqs_test").await.unwrap();
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].slug, "example-app");
    }

    #[tokio::test]
    async fn private_app_release_parses_assets() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/private-apps/example-app/release"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "tag": "v1.2.0",
                "version": "1.2.0",
                "published_at": null,
                "notes": "- Fixed a bug",
                "assets": [
                    {"name": "example-app-1.2.0-linux-x86_64.tar.gz", "size": 123, "sha256": "abc"}
                ]
            })))
            .mount(&server)
            .await;

        let release =
            private_app_release(&client().unwrap(), &server.uri(), "sqs_test", "example-app")
                .await
                .unwrap();
        assert_eq!(release.version, "1.2.0");
        assert_eq!(release.assets.len(), 1);
        assert_eq!(release.assets[0].sha256, "abc");
    }

    #[tokio::test]
    async fn download_private_app_asset_accepts_matching_checksum() {
        let server = MockServer::start().await;
        let payload = b"example bytes".to_vec();
        let digest = {
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            hasher.update(&payload);
            hex::encode(hasher.finalize())
        };
        Mock::given(method("GET"))
            .and(path("/api/private-apps/example-app/release/assets/example-app.zip"))
            .and(header("authorization", "Bearer sqs_test"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(payload.clone()))
            .mount(&server)
            .await;

        let bytes = download_private_app_asset(
            &client().unwrap(),
            &server.uri(),
            "sqs_test",
            "example-app",
            "example-app.zip",
            &digest,
            &|_| {},
        )
        .await
        .unwrap();
        assert_eq!(bytes, payload);
    }

    #[tokio::test]
    async fn download_private_app_asset_rejects_checksum_mismatch() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/private-apps/example-app/release/assets/example-app.zip"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"example bytes".to_vec()))
            .mount(&server)
            .await;

        let err = download_private_app_asset(
            &client().unwrap(),
            &server.uri(),
            "sqs_test",
            "example-app",
            "example-app.zip",
            "0000000000000000000000000000000000000000000000000000000000000",
            &|_| {},
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"), "{err}");
    }

    #[tokio::test]
    async fn download_private_app_asset_maps_404_to_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/private-apps/example-app/release/assets/example-app.zip"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let err = download_private_app_asset(
            &client().unwrap(),
            &server.uri(),
            "sqs_test",
            "example-app",
            "example-app.zip",
            "abc",
            &|_| {},
        )
        .await
        .unwrap_err();
        assert!(err.to_string().to_lowercase().contains("doesn't know this request"), "{err}");
    }
}
