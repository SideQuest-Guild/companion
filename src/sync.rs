//! The engine's event loop: watches SavedVariables for changes, uploads new exports, stages game imports back,
//! checks for addon/app updates, and fires raid reminders. Runs entirely inside the tokio runtime spawned by
//! [`crate::engine::start`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::{mpsc, watch};

use crate::api::{self, ApiError};
use crate::combatlog::watcher::{self, WatcherConfig, WatcherEvent};
use crate::engine::Repaint;
use crate::release::{self, VersionStatus};
use crate::state::{
    Account, AccountState, AddonInstall, AddonPackage, CombatLogStatus, Command, ConnectionState,
    Drive, DriveLeader, DriveRecruitRow, EventsState, GuildData, HistoryEntry, HistoryKind,
    InstalledAddon, LoginState, Member, NewsItem, Notice, NoticeLevel, Outcome, PrivateApp,
    PrivateAppAsset, PrivateAppDownload, PrivateAppRelease, PrivateAppsStatus, PullUpload,
    ReminderScope, RosterCharacter, RosterMember, Settings, SiteEvent, Snapshot, Standings,
    StandingsRow, SyncPhase, SyncStatus, TokenState, WowInstall,
};
use crate::ui::format::ago;
use crate::{
    addon_install, config, history, notifications, private_apps, reminders, secrets, self_update,
    wow,
};

const RESCAN_INTERVAL: Duration = Duration::from_secs(60);
/// How often the addon's releases are checked while WoW is closed.
const ADDON_RELEASE_INTERVAL: Duration = Duration::from_secs(3600);
/// How often they're checked while WoW is running, so a fix reaches a session in progress quickly.
const ADDON_RELEASE_INTERVAL_WOW: Duration = Duration::from_secs(15 * 60);
/// Room for timer jitter, so a check due on a tick isn't pushed to the next one.
const ADDON_RELEASE_SLACK: Duration = Duration::from_secs(60);
/// How many addon releases the version picker offers.
const ADDON_RELEASE_LIST_LIMIT: u32 = 20;
const APP_UPDATE_INTERVAL: Duration = Duration::from_secs(3600);
const EVENTS_INTERVAL: Duration = Duration::from_secs(15 * 60);
const REMINDER_TICK: Duration = Duration::from_secs(30);
const WOW_POLL_INTERVAL: Duration = Duration::from_secs(10);
/// How often live guild data (standings, site events, roster, news) is refreshed with the sync token: once
/// at startup, right after every successful upload, and on this interval while running.
const GUILD_DATA_INTERVAL: Duration = Duration::from_secs(120);
/// How often the game import is fetched and staged into every flavor's inbox while WoW is running.
const STAGE_IMPORT_INTERVAL: Duration = Duration::from_secs(5 * 60);
const NOTICE_SWEEP_INTERVAL: Duration = Duration::from_secs(1);
const FS_DEBOUNCE: Duration = Duration::from_secs(2);
const NOTICE_LIFETIME: chrono::Duration = chrono::Duration::seconds(6);
/// Generic fallback for a forced sync that found nothing to upload but none of [`Engine::sync_nothing_new_message`]'s
/// more specific cases applied (e.g. an account is mid-backoff). The specific cases should cover almost everyone.
const NOTHING_NEW_TO_SYNC: &str =
    "Nothing new to sync. Type /sq export in game, then /reload so WoW saves it, and sync again.";
const BASE_BACKOFF: Duration = Duration::from_secs(15);
const MAX_BACKOFF: Duration = Duration::from_secs(15 * 60);
/// How often a signed-in session is re-checked against `/me` (role changes, removal from the guild).
const ACCOUNT_RECHECK_INTERVAL: Duration = Duration::from_secs(6 * 3600);
/// How often a saved token is re-checked after the site couldn't be reached.
const ACCOUNT_RETRY_INTERVAL: Duration = Duration::from_secs(60);

/// Drives the engine until [`Command::Shutdown`] is received, then flushes state and returns.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    state: Arc<RwLock<Snapshot>>,
    mut rx: UnboundedReceiver<Command>,
    repaint: Repaint,
    settings: Settings,
    history: Vec<HistoryEntry>,
    sync_state: config::SyncState,
    token: Option<String>,
    calendar_url: Option<String>,
) {
    let mut engine =
        Engine::new(state, repaint, settings, history, sync_state, token, calendar_url);
    engine.bootstrap().await;

    let (combatlog_events_tx, mut combatlog_events_rx) = mpsc::unbounded_channel();
    tokio::spawn(watcher::run(
        engine.client.clone(),
        engine.combatlog_config_tx.subscribe(),
        combatlog_events_tx,
    ));

    let mut rescan_interval = tokio::time::interval(RESCAN_INTERVAL);
    let mut addon_release_interval = tokio::time::interval(ADDON_RELEASE_INTERVAL_WOW);
    let mut app_update_interval = tokio::time::interval(APP_UPDATE_INTERVAL);
    let mut events_interval = tokio::time::interval(EVENTS_INTERVAL);
    let mut reminder_interval = tokio::time::interval(REMINDER_TICK);
    let mut wow_poll_interval = tokio::time::interval(WOW_POLL_INTERVAL);
    let mut stage_import_interval = tokio::time::interval(STAGE_IMPORT_INTERVAL);
    let mut guild_data_interval = tokio::time::interval(GUILD_DATA_INTERVAL);
    let mut notice_sweep_interval = tokio::time::interval(NOTICE_SWEEP_INTERVAL);
    let mut fs_debounce_until: Option<tokio::time::Instant> = None;
    loop {
        tokio::select! {
            cmd = rx.recv() => {
                match cmd {
                    Some(cmd) => if engine.handle_command(cmd).await { break; },
                    None => break,
                }
            }
            Some(result) = engine.extra_jobs.join_next(), if !engine.extra_jobs.is_empty() => {
                engine.finish_extra(result.unwrap_or_else(|err| Err(err.into())));
            }
            Some(()) = recv_optional(&mut engine.fs_events) => {
                fs_debounce_until = Some(tokio::time::Instant::now() + FS_DEBOUNCE);
            }
            () = sleep_until_optional(fs_debounce_until) => {
                fs_debounce_until = None;
                engine.rescan_and_sync(false).await;
            }
            _ = rescan_interval.tick() => { engine.rescan_and_sync(false).await; }
            _ = addon_release_interval.tick() => {
                if engine.settings.check_addon_updates
                    && addon_release_due(engine.last_addon_check.map(|at| at.elapsed()), engine.wow_running)
                {
                    engine.check_addon_release().await;
                }
            }
            _ = app_update_interval.tick() => { if engine.settings.check_app_updates { engine.check_app_update().await; } }
            _ = events_interval.tick() => {
                engine.refresh_events().await;
                engine.refresh_drivers().await;
            }
            _ = reminder_interval.tick() => { engine.reminder_tick().await; }
            _ = guild_data_interval.tick() => {
                engine.poll_guild_data().await;
                engine.refresh_private_apps().await;
            }
            _ = wow_poll_interval.tick() => { engine.poll_wow_running().await; }
            _ = stage_import_interval.tick() => {
                if engine.wow_running { engine.stage_all_flavors().await; }
            }
            _ = notice_sweep_interval.tick() => { engine.sweep_notices(); }
            Some(event) = combatlog_events_rx.recv() => {
                engine.handle_combatlog_event(event);
            }
            () = sleep_until_optional(engine.login_poll.as_ref().map(|p| p.next_poll_at)) => {
                engine.poll_login().await;
            }
            () = sleep_until_optional(engine.next_account_check) => {
                engine.check_account().await;
            }
        }
    }
    engine.flush();
}

/// Whether the scheduled addon release check should run, given the time since the last check (`None`
/// if never): every 15 minutes while WoW is running, otherwise once an hour.
fn addon_release_due(since_last: Option<Duration>, wow_running: bool) -> bool {
    let interval = if wow_running { ADDON_RELEASE_INTERVAL_WOW } else { ADDON_RELEASE_INTERVAL };
    since_last.is_none_or(|elapsed| elapsed + ADDON_RELEASE_SLACK >= interval)
}

async fn recv_optional(rx: &mut Option<tokio::sync::mpsc::UnboundedReceiver<()>>) -> Option<()> {
    match rx {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

async fn sleep_until_optional(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(instant) => tokio::time::sleep_until(instant).await,
        None => std::future::pending().await,
    }
}

/// An in-flight browser sign-in.
struct LoginPoll {
    device_code: String,
    user_code: String,
    verification_uri_complete: String,
    interval: Duration,
    next_poll_at: tokio::time::Instant,
    expires_at: DateTime<Utc>,
}

#[derive(Default)]
struct BackoffEntry {
    failures: u32,
    next_attempt_at: DateTime<Utc>,
}

struct Engine {
    state: Arc<RwLock<Snapshot>>,
    repaint: Repaint,
    client: reqwest::Client,
    app_version: String,

    settings: Settings,
    token: Option<String>,
    /// A private calendar link the user saved by hand in Settings; takes priority over `site_calendar_url`.
    calendar_url: Option<String>,
    /// A private calendar link the site returned from `/me`. Never persisted outside this process.
    site_calendar_url: Option<String>,
    sync_state: config::SyncState,
    history: Vec<HistoryEntry>,
    notice_seq: u64,
    notices: Vec<Notice>,

    paused: bool,
    /// Who is signed in, as the website sees them. Nothing guild-related runs unless this is `SignedIn`.
    account: AccountState,
    connection: ConnectionState,
    sync: SyncStatus,
    installs: Vec<WowInstall>,
    wow_running: bool,

    addon_release: crate::state::ReleaseCheck,
    last_addon_releases: Vec<release::GithubRelease>,
    installing: Option<AddonInstall>,
    extra_jobs: tokio::task::JoinSet<anyhow::Result<()>>,
    /// When the addon's releases were last checked, by schedule or by hand.
    last_addon_check: Option<tokio::time::Instant>,
    app_update: crate::state::AppUpdate,
    last_app_release: Option<release::GithubRelease>,
    events: EventsState,
    guild: GuildData,
    private_apps: Vec<PrivateApp>,
    private_apps_status: PrivateAppsStatus,
    reminder_scheduler: reminders::ReminderScheduler,

    backoff: HashMap<PathBuf, BackoffEntry>,

    watcher: Option<notify::RecommendedWatcher>,
    fs_events: Option<tokio::sync::mpsc::UnboundedReceiver<()>>,

    login: LoginState,
    login_poll: Option<LoginPoll>,
    /// When to next check (or re-check) the saved token against `/me`.
    next_account_check: Option<tokio::time::Instant>,

    /// Pushes config to the combat log watcher task whenever settings or the token change.
    combatlog_config_tx: watch::Sender<WatcherConfig>,
    combat_log: CombatLogStatus,
    /// Pulls this run has uploaded for review, newest first, capped to [`crate::state::MAX_RECENT_PULLS`].
    pulls: Vec<PullUpload>,
}

impl Engine {
    fn new(
        state: Arc<RwLock<Snapshot>>,
        repaint: Repaint,
        settings: Settings,
        history: Vec<HistoryEntry>,
        sync_state: config::SyncState,
        token: Option<String>,
        calendar_url: Option<String>,
    ) -> Self {
        let client = api::client().unwrap_or_else(|err| {
            tracing::error!("falling back to a minimal HTTP client: {err:#}");
            reqwest::Client::new()
        });
        let combatlog_config_tx = watch::channel(WatcherConfig {
            enabled: settings.upload_pulls,
            site_url: settings.site_url.clone(),
            token: token.clone(),
            wow_roots: settings.wow_roots.clone(),
            auto_detect: settings.auto_detect,
            notify_on_pull_upload: settings.notify_on_pull_upload,
            pug: settings.pug_pulls,
        })
        .0;
        Self {
            state,
            repaint,
            client,
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            settings,
            token,
            calendar_url,
            site_calendar_url: None,
            sync_state,
            history,
            notice_seq: 0,
            notices: Vec::new(),
            paused: false,
            account: AccountState::SignedOut,
            connection: ConnectionState::Unknown,
            sync: SyncStatus::default(),
            installs: Vec::new(),
            wow_running: false,
            addon_release: crate::state::ReleaseCheck::NotChecked,
            last_addon_releases: Vec::new(),
            installing: None,
            extra_jobs: tokio::task::JoinSet::new(),
            last_addon_check: None,
            app_update: crate::state::AppUpdate::NotChecked,
            last_app_release: None,
            events: EventsState::default(),
            guild: GuildData::default(),
            private_apps: Vec::new(),
            private_apps_status: PrivateAppsStatus::default(),
            reminder_scheduler: reminders::ReminderScheduler::default(),
            backoff: HashMap::new(),
            watcher: None,
            fs_events: None,
            login: LoginState::Idle,
            login_poll: None,
            next_account_check: None,
            combatlog_config_tx,
            combat_log: CombatLogStatus::default(),
            pulls: Vec::new(),
        }
    }

    // --- Startup ---------------------------------------------------------------------------------------------

    async fn bootstrap(&mut self) {
        if secrets::using_file_fallback() {
            self.push_notice(
                NoticeLevel::Warning,
                "Your OS keyring isn't available; secrets are stored in a local file instead."
                    .to_owned(),
            );
        }
        self.wow_running = wow::process::is_wow_running();
        self.discover_installs();
        self.publish();

        if self.token.is_some() {
            self.account = AccountState::Checking;
            self.publish();
            self.check_account().await;
        } else {
            self.account = AccountState::SignedOut;
            self.set_phase(SyncPhase::NeedsSetup("Sign in to start syncing.".to_owned()));
        }
        self.refresh_private_apps().await;
        self.rescan_and_sync(false).await;
        if self.settings.check_addon_updates {
            self.check_addon_release().await;
        }
        if self.settings.check_app_updates {
            self.check_app_update().await;
        }
        self.stage_all_flavors().await;
        self.refresh_events().await;
        self.poll_guild_data().await;
    }

    // --- Commands ----------------------------------------------------------------------------------------------

    /// Returns `true` when the engine should stop (i.e. on `Shutdown`).
    async fn handle_command(&mut self, cmd: Command) -> bool {
        match cmd {
            Command::SyncNow => self.rescan_and_sync(true).await,
            Command::SetPaused(paused) => {
                self.paused = paused;
                self.set_phase(if paused { SyncPhase::Paused } else { SyncPhase::Watching });
                self.publish();
            }
            Command::SaveSettings(new_settings) => self.save_settings(new_settings).await,
            Command::SetToken(token) => self.set_token(token).await,
            Command::BeginBrowserLogin => self.begin_browser_login().await,
            Command::CancelBrowserLogin => {
                self.login_poll = None;
                self.login = LoginState::Idle;
                self.publish();
            }
            Command::ReopenBrowserLogin => {
                if let Some(poll) = &self.login_poll {
                    open_in_browser(&poll.verification_uri_complete);
                }
            }
            Command::SignOut => self.sign_out().await,
            Command::SetCalendarUrl(url) => self.set_calendar_url(url).await,
            Command::TestConnection => self.test_connection().await,
            Command::Rescan => self.rescan_and_sync(false).await,
            Command::CheckAddonRelease => self.check_addon_release().await,
            Command::InstallExtra(request) => self.start_extra(request),
            Command::InstallAddon { flavor, version } => {
                self.handle_install_addon_command(flavor, version).await
            }
            Command::StageImport { flavor } => self.handle_stage_import_command(flavor).await,
            Command::CheckAppUpdate => self.check_app_update().await,
            Command::InstallAppUpdate => self.install_app_update().await,
            Command::RefreshEvents => self.refresh_events().await,
            Command::RefreshPrivateApps => self.refresh_private_apps().await,
            Command::DownloadPrivateApp { slug } => self.download_private_app(slug).await,
            Command::DismissNotice(id) => {
                self.notices.retain(|n| n.id != id);
                self.publish();
            }
            Command::Shutdown => {
                self.flush();
                return true;
            }
        }
        false
    }

    async fn save_settings(&mut self, mut new_settings: Settings) {
        config::clamp_settings(&mut new_settings);
        let roots_changed = new_settings.wow_roots != self.settings.wow_roots
            || new_settings.auto_detect != self.settings.auto_detect
            || new_settings.disabled_accounts != self.settings.disabled_accounts;
        let launch_changed = new_settings.launch_at_login != self.settings.launch_at_login;
        self.settings = new_settings;
        self.publish_combatlog_config();
        if let Err(err) = config::save_settings(&self.settings) {
            self.push_notice(NoticeLevel::Error, format!("Could not save settings: {err:#}"));
        }
        if launch_changed {
            let enabled = self.settings.launch_at_login;
            let result =
                tokio::task::spawn_blocking(move || crate::autostart::set_launch_at_login(enabled))
                    .await
                    .unwrap_or_else(|err| Err(anyhow::anyhow!(err)));
            if let Err(err) = result {
                self.push_notice(
                    NoticeLevel::Warning,
                    format!("Could not update launch-at-login: {err:#}"),
                );
            }
        }
        if roots_changed {
            self.rescan_and_sync(false).await;
        } else {
            self.publish();
        }
    }

    async fn set_token(&mut self, token: String) {
        if let Err(err) = secrets::set_token(&token) {
            self.push_notice(NoticeLevel::Error, format!("Could not save the sync token: {err:#}"));
            self.publish();
            return;
        }
        self.clear_guild_data();
        self.token = Some(token);
        self.publish_combatlog_config();
        self.backoff.clear();
        self.account = AccountState::Checking;
        self.connection = ConnectionState::Checking;
        self.publish();
        self.check_account().await;
        self.refresh_private_apps().await;
        self.rescan_and_sync(false).await;
        self.refresh_events().await;
    }

    async fn begin_browser_login(&mut self) {
        self.login_poll = None;
        self.login = LoginState::Starting;
        self.publish();
        let device_name = device_name();
        let started =
            api::start_device_authorization(&self.client, &self.settings.site_url, &device_name)
                .await;
        match started {
            Ok(auth) => {
                let interval = Duration::from_secs(auth.interval.clamp(1, 60));
                let expires_at = Utc::now()
                    + chrono::Duration::seconds(i64::try_from(auth.expires_in).unwrap_or(600));
                open_in_browser(&auth.verification_uri_complete);
                self.login = LoginState::Waiting {
                    user_code: auth.user_code.clone(),
                    verification_uri_complete: auth.verification_uri_complete.clone(),
                    expires_at,
                };
                self.login_poll = Some(LoginPoll {
                    device_code: auth.device_code,
                    user_code: auth.user_code,
                    verification_uri_complete: auth.verification_uri_complete,
                    interval,
                    next_poll_at: tokio::time::Instant::now() + interval,
                    expires_at,
                });
            }
            Err(ApiError::NotFound) => {
                self.login = LoginState::Failed(
                    "This site doesn't support signing in from the browser yet. Paste a sync token instead."
                        .to_owned(),
                );
            }
            Err(err) => {
                self.login = LoginState::Failed(format!("Could not start signing in: {err}"))
            }
        }
        self.publish();
    }

    async fn poll_login(&mut self) {
        let Some(poll) = self.login_poll.as_mut() else { return };
        if Utc::now() >= poll.expires_at {
            self.login_poll = None;
            self.login = LoginState::Failed(
                "The sign-in code expired before it was approved. Start again.".to_owned(),
            );
            self.publish();
            return;
        }
        let device_code = poll.device_code.clone();
        // Schedule the next poll first, so an error below never makes the loop spin.
        poll.next_poll_at = tokio::time::Instant::now() + poll.interval;
        let result =
            api::poll_device_token(&self.client, &self.settings.site_url, &device_code).await;
        match result {
            Ok(api::DeviceTokenPoll::Pending) => {}
            Ok(api::DeviceTokenPoll::SlowDown) => {
                if let Some(poll) = self.login_poll.as_mut() {
                    poll.interval += Duration::from_secs(5);
                    poll.next_poll_at = tokio::time::Instant::now() + poll.interval;
                }
            }
            Ok(api::DeviceTokenPoll::Denied) => {
                self.login_poll = None;
                self.login = LoginState::Failed("Sign-in was cancelled on the website.".to_owned());
                self.publish();
            }
            Ok(api::DeviceTokenPoll::Expired) => {
                self.login_poll = None;
                self.login = LoginState::Failed(
                    "The sign-in code expired or was already used. Start again.".to_owned(),
                );
                self.publish();
            }
            Ok(api::DeviceTokenPoll::Approved { token }) => {
                let user_code = self.login_poll.take().map(|p| p.user_code).unwrap_or_default();
                tracing::info!("browser sign-in approved for code {user_code}");
                self.login = LoginState::Done;
                self.push_notice(NoticeLevel::Success, "Signed in. Syncing is ready.".to_owned());
                self.set_token(token).await;
            }
            // Network blips: keep polling until the code expires.
            Err(err) => tracing::warn!("sign-in poll failed: {err}"),
        }
    }

    /// Remove the saved token locally (does not revoke it on the site).
    fn forget_token(&mut self) {
        if let Err(err) = secrets::clear_token() {
            self.push_notice(
                NoticeLevel::Error,
                format!("Could not clear the sync token: {err:#}"),
            );
        }
        self.token = None;
        self.publish_combatlog_config();
        self.backoff.clear();
    }

    /// Stop showing anything guild-related once the user is signed out: the gate hides it anyway, but keep the
    /// engine's own state honest.
    fn clear_guild_data(&mut self) {
        self.events = EventsState::default();
        self.guild = GuildData::default();
        self.private_apps.clear();
        self.private_apps_status = PrivateAppsStatus::default();
        self.site_calendar_url = None;
    }

    async fn sign_out(&mut self) {
        if let Some(token) = self.token.clone()
            && let Err(err) = api::revoke_me(&self.client, &self.settings.site_url, &token).await
        {
            tracing::warn!("could not revoke the sync token on sign out: {err}");
        }
        self.forget_token();
        self.next_account_check = None;
        self.account = AccountState::SignedOut;
        self.connection = ConnectionState::Unknown;
        self.clear_guild_data();
        self.set_phase(SyncPhase::NeedsSetup("Sign in to start syncing.".to_owned()));
        self.publish();
    }

    async fn set_calendar_url(&mut self, url: Option<String>) {
        let result = match &url {
            Some(u) => secrets::set_calendar_url(u),
            None => secrets::clear_calendar_url(),
        };
        if let Err(err) = result {
            self.push_notice(
                NoticeLevel::Error,
                format!("Could not save the calendar link: {err:#}"),
            );
        }
        self.calendar_url = url;
        self.publish();
        self.refresh_events().await;
    }

    /// The private calendar link used for reminders: one saved by hand takes priority over the site's.
    fn effective_calendar_url(&self) -> Option<&str> {
        self.calendar_url.as_deref().or(self.site_calendar_url.as_deref())
    }

    fn is_signed_in(&self) -> bool {
        matches!(self.account, AccountState::SignedIn(_))
    }

    fn is_officer(&self) -> bool {
        matches!(&self.account, AccountState::SignedIn(member) if member.is_officer)
    }

    /// Check (or re-check) the saved token against `GET /me`, updating [`AccountState`] and scheduling the next
    /// check. Also used for `Command::TestConnection`.
    async fn test_connection(&mut self) {
        self.check_account().await;
    }

    async fn check_account(&mut self) {
        let Some(token) = self.token.clone() else {
            self.account = AccountState::SignedOut;
            self.connection = ConnectionState::Unknown;
            self.next_account_check = None;
            self.publish();
            return;
        };
        self.account = AccountState::Checking;
        self.connection = ConnectionState::Checking;
        self.publish();
        match api::me(&self.client, &self.settings.site_url, &token).await {
            Ok(me) => {
                self.on_signed_in(me.display_name, me.avatar_url, me.is_officer, me.calendar_url)
            }
            Err(ApiError::Unauthorized) => {
                self.forget_token();
                self.account = AccountState::SignedOut;
                self.connection =
                    ConnectionState::Unauthorized("Token missing, invalid or revoked.".to_owned());
                self.clear_guild_data();
                self.next_account_check = None;
                self.push_notice(
                    NoticeLevel::Warning,
                    "Your sign-in was revoked. Sign in again.".to_owned(),
                );
                self.set_phase(SyncPhase::NeedsSetup("Sign in to start syncing.".to_owned()));
                self.publish();
            }
            Err(ApiError::Forbidden(message)) => {
                self.forget_token();
                self.account = AccountState::NotInGuild;
                self.connection = ConnectionState::Forbidden(message);
                self.clear_guild_data();
                self.next_account_check = None;
                self.set_phase(SyncPhase::NeedsSetup("Sign in to start syncing.".to_owned()));
                self.publish();
            }
            // An older site without this route yet: fall back to the officer-only token test.
            Err(ApiError::NotFound) => {
                match api::test_token(&self.client, &self.settings.site_url, &token).await {
                    Ok(()) => self.on_signed_in("Officer".to_owned(), None, true, None),
                    Err(ApiError::Unauthorized) | Err(ApiError::Forbidden(_)) => {
                        self.forget_token();
                        self.account = AccountState::SignedOut;
                        self.connection = ConnectionState::Unauthorized(
                            "Token missing, invalid or revoked.".to_owned(),
                        );
                        self.clear_guild_data();
                        self.next_account_check = None;
                        self.set_phase(SyncPhase::NeedsSetup(
                            "Sign in to start syncing.".to_owned(),
                        ));
                        self.publish();
                    }
                    Err(err) => self.on_unverified(err.to_string()),
                }
            }
            Err(err) => self.on_unverified(err.to_string()),
        }
    }

    fn on_signed_in(
        &mut self,
        display_name: String,
        avatar_url: Option<String>,
        is_officer: bool,
        calendar_url: Option<String>,
    ) {
        self.connection = ConnectionState::Ok;
        self.site_calendar_url = calendar_url;
        self.account = AccountState::SignedIn(Member { display_name, avatar_url, is_officer });
        self.next_account_check = Some(tokio::time::Instant::now() + ACCOUNT_RECHECK_INTERVAL);
        self.publish();
    }

    fn on_unverified(&mut self, message: String) {
        self.account = AccountState::Unverified(message.clone());
        self.connection = ConnectionState::Unreachable(message);
        self.next_account_check = Some(tokio::time::Instant::now() + ACCOUNT_RETRY_INTERVAL);
        self.publish();
    }

    fn start_extra(&mut self, request: AddonInstall) {
        if self.installing.is_some() || !self.is_signed_in() {
            return;
        }
        let flavor = &request.flavor;
        if !self
            .installs
            .iter()
            .flat_map(|i| &i.flavors)
            .any(|f| &f.path == flavor && f.dir_name == "_forever_")
            || !flavor.is_dir()
        {
            self.push_notice(
                NoticeLevel::Warning,
                "Rescan your WoW folders in Settings first.".into(),
            );
            self.publish();
            return;
        }
        let addons = flavor.join("Interface/AddOns");
        match &request.package {
            AddonPackage::Express => {
                self.extra_jobs.spawn(install_express_bundle(addons));
            }
            AddonPackage::Private(slug) => {
                let Some(app) = self.private_apps.iter().find(|a| a.slug == *slug) else { return };
                let PrivateAppRelease::Known { addon: Some(asset), .. } = &app.release else {
                    return;
                };
                let Some(token) = self.token.clone() else { return };
                let client = self.client.clone();
                let site = self.settings.site_url.clone();
                let slug = slug.clone();
                let asset = asset.clone();
                self.extra_jobs.spawn(async move {
                    let bytes = api::download_private_app_asset(
                        &client,
                        &site,
                        &token,
                        &slug,
                        &asset.name,
                        &asset.sha256,
                        &|_| {},
                    )
                    .await?;
                    tokio::task::spawn_blocking(move || {
                        addon_install::install_private_addon(&bytes, &addons, &slug)
                    })
                    .await?
                });
            }
        }
        self.installing = Some(request);
        self.publish();
    }

    fn finish_extra(&mut self, result: anyhow::Result<()>) {
        let Some(request) = self.installing.take() else { return };
        let name = match &request.package {
            AddonPackage::Express => "SideQuest Express and Pace",
            AddonPackage::Private(slug) => slug,
        };
        match result {
            Ok(()) => {
                self.push_notice(
                    NoticeLevel::Success,
                    format!("{name} installed. Restart WoW to load it."),
                );
            }
            Err(err) => {
                self.push_notice(NoticeLevel::Error, format!("Could not install {name}: {err:#}"));
            }
        }
        self.discover_installs();
        self.publish();
    }

    async fn handle_install_addon_command(&mut self, flavor: PathBuf, version: Option<String>) {
        if self.last_addon_releases.is_empty() {
            match release::list(&self.client, release::ADDON_REPO, ADDON_RELEASE_LIST_LIMIT).await {
                Ok(releases) => self.last_addon_releases = releases,
                Err(err) => {
                    self.push_notice(
                        NoticeLevel::Error,
                        format!("Could not check for addon releases: {err:#}"),
                    );
                    self.publish();
                    return;
                }
            }
        }
        let Some((release, pin)) =
            select_addon_install(&self.last_addon_releases, version.as_deref())
        else {
            self.push_notice(
                NoticeLevel::Error,
                "That addon release is no longer available.".to_owned(),
            );
            self.publish();
            return;
        };
        let release = release.clone();
        self.set_addon_pin(pin);
        self.install_addon(&release, &flavor).await;
    }

    /// Persists a pinned addon version (or clears it), when it changed.
    fn set_addon_pin(&mut self, pin: Option<String>) {
        if self.settings.addon_pinned_version != pin {
            self.settings.addon_pinned_version = pin;
            if let Err(err) = config::save_settings(&self.settings) {
                tracing::warn!("could not save settings after an addon pin change: {err:#}");
            }
        }
    }

    async fn handle_stage_import_command(&mut self, flavor: PathBuf) {
        if !self.is_officer() {
            self.push_notice(
                NoticeLevel::Warning,
                "Staging a game import is for officers.".to_owned(),
            );
            self.publish();
            return;
        }
        let Some(token) = self.token.clone() else {
            self.push_notice(
                NoticeLevel::Warning,
                "Add a sync token before staging an import.".to_owned(),
            );
            self.publish();
            return;
        };
        self.stage_import_now(&flavor, &token).await;
        self.discover_installs();
        self.publish();
    }

    async fn install_app_update(&mut self) {
        let Some(release) = self.last_app_release.clone() else {
            self.push_notice(NoticeLevel::Warning, "Check for app updates first.".to_owned());
            self.publish();
            return;
        };
        self.app_update = crate::state::AppUpdate::Downloading { progress: 0.0 };
        self.publish();

        let state = self.state.clone();
        let repaint = self.repaint.clone();
        let progress: Box<dyn Fn(f32) + Send + Sync> = Box::new(move |fraction: f32| {
            if let Ok(mut snapshot) = state.write() {
                snapshot.app_update = crate::state::AppUpdate::Downloading { progress: fraction };
            }
            repaint();
        });

        match self_update::download_and_install(&self.client, &release, progress.as_ref()).await {
            Ok(()) => {
                self.app_update = crate::state::AppUpdate::ReadyToRestart(release.to_state());
                self.push_history(
                    HistoryKind::AppUpdated,
                    Outcome::Success,
                    "SideQuest Companion",
                    &format!("Updated to {}", release.version),
                    None,
                );
            }
            Err(err) => {
                // `{:#}` keeps the cause ("Access is denied", ...) after the step that failed.
                let message = format!("{err:#}");
                tracing::warn!("app update failed: {message}");
                self.app_update = crate::state::AppUpdate::Failed(message.clone());
                self.push_history(
                    HistoryKind::AppUpdated,
                    Outcome::Failed,
                    "SideQuest Companion",
                    &message,
                    None,
                );
            }
        }
        self.publish();
    }

    // --- Discovery and syncing ----------------------------------------------------------------------------------

    fn discover_installs(&mut self) {
        let mut installs = wow::discovery::scan_all(
            &self.settings.wow_roots,
            self.settings.auto_detect,
            &self.settings.disabled_accounts,
        );
        for install in &mut installs {
            for flavor in &mut install.flavors {
                wow::discovery::scan_extras(flavor, &self.private_apps);
                for account in &mut flavor.accounts {
                    enrich_account(account, &self.sync_state);
                }
            }
        }
        self.installs = installs;
        self.register_watchers();
    }

    fn register_watchers(&mut self) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let mut watcher =
            match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                if res.is_ok() {
                    let _ = tx.send(());
                }
            }) {
                Ok(watcher) => watcher,
                Err(err) => {
                    tracing::warn!("could not start a SavedVariables file watcher: {err}");
                    self.watcher = None;
                    self.fs_events = None;
                    return;
                }
            };
        for install in &self.installs {
            for flavor in &install.flavors {
                let accounts_dir = flavor.path.join("WTF").join("Account");
                if accounts_dir.is_dir()
                    && let Err(err) = notify::Watcher::watch(
                        &mut watcher,
                        &accounts_dir,
                        notify::RecursiveMode::Recursive,
                    )
                {
                    tracing::warn!("could not watch {}: {err}", accounts_dir.display());
                }
            }
        }
        self.watcher = Some(watcher);
        self.fs_events = Some(rx);
    }

    async fn rescan_and_sync(&mut self, force: bool) {
        self.discover_installs();
        self.publish();

        if !self.is_signed_in() {
            self.needs_setup("Sign in to start syncing.", force);
            return;
        }
        if (self.paused || !self.settings.auto_sync) && !force {
            self.set_phase(SyncPhase::Paused);
            self.publish();
            return;
        }
        let Some(token) = self.token.clone() else {
            self.needs_setup("Add a sync token in Settings to start syncing.", force);
            return;
        };
        self.set_phase(SyncPhase::Watching);
        if force {
            // Sync now is an explicit retry: don't skip accounts still waiting out a failure's backoff.
            self.backoff.clear();
        }
        let attempted = self.upload_pending_exports(&token).await;
        if force && attempted == 0 {
            // Every upload already says how it went; a click that found nothing to send must say so too.
            self.push_notice(NoticeLevel::Info, self.sync_nothing_new_message());
        }
        self.discover_installs();
        self.publish();
    }

    /// Sets a needs-setup phase. A forced sync (Sync now) also says why in a toast, so the click isn't silent.
    fn needs_setup(&mut self, reason: &str, force: bool) {
        self.set_phase(SyncPhase::NeedsSetup(reason.to_owned()));
        if force {
            self.push_notice(NoticeLevel::Warning, format!("Couldn't sync. {reason}"));
        }
        self.publish();
    }

    /// Explains, as specifically as the engine's own discovered state allows, why a forced sync found nothing to
    /// upload. Checked in the order a member would actually hit them: no install, no save file, no export in the
    /// save, every account switched off, or every export already uploaded.
    fn sync_nothing_new_message(&self) -> String {
        if self.installs.is_empty() {
            return if self.settings.auto_detect {
                "No WoW: Forever install found on this computer. If it's installed somewhere Companion can't \
                 see, add its folder in Settings \u{2192} WoW Folders."
                    .to_owned()
            } else {
                "No WoW: Forever install found. Auto-detect is off in Settings; add the WoW folder there, or \
                 turn auto-detect back on."
                    .to_owned()
            };
        }

        let accounts: Vec<&Account> =
            self.installs.iter().flat_map(|i| &i.flavors).flat_map(|f| &f.accounts).collect();
        if accounts.is_empty() {
            let checked = self
                .installs
                .iter()
                .flat_map(|i| &i.flavors)
                .map(|f| {
                    f.path
                        .join("WTF")
                        .join("Account")
                        .join("<name>")
                        .join("SavedVariables")
                        .join("SideQuest.lua")
                })
                .next();
            let where_ = match checked {
                Some(path) => format!(" Companion checked {}.", path.display()),
                None => {
                    let roots: Vec<String> =
                        self.installs.iter().map(|i| i.root.display().to_string()).collect();
                    format!(" No WoW: Forever (_forever_) folder found under {}.", roots.join(", "))
                }
            };
            return format!(
                "WoW hasn't saved SideQuest data yet.{where_} Log in once with the addon enabled, then type \
                 /reload."
            );
        }

        let enabled: Vec<&Account> = accounts.iter().copied().filter(|a| a.enabled).collect();
        if enabled.is_empty() {
            return "Every save file Companion found is switched off in Settings \u{2192} WoW Folders. Turn \
                     one back on to sync it."
                .to_owned();
        }

        if let Some(account) = enabled.iter().find(|a| a.export_hash.is_none()) {
            let path = account.saved_variables.display();
            return format!(
                "{} hasn't got an export yet ({path}). Type /sq export in game, then /reload so WoW saves it \
                 (only officers' exports carry data).",
                account_label(&account.saved_variables)
            );
        }

        if enabled.iter().all(|a| a.export_uploaded) {
            let latest = enabled
                .iter()
                .filter_map(|a| a.export_hash.as_ref())
                .filter_map(|h| self.sync_state.uploaded_hashes.get(h))
                .max();
            return match latest {
                Some(at) => {
                    format!("Nothing new to sync. The latest export was uploaded {}.", ago(*at))
                }
                None => NOTHING_NEW_TO_SYNC.to_owned(),
            };
        }

        NOTHING_NEW_TO_SYNC.to_owned()
    }

    /// Uploads every enabled account's new export; returns how many uploads it tried.
    async fn upload_pending_exports(&mut self, token: &str) -> usize {
        let now = Utc::now();
        let candidates: Vec<(PathBuf, PathBuf, String, String)> = self
            .installs
            .iter()
            .flat_map(|install| install.flavors.iter())
            .flat_map(|flavor| {
                flavor.accounts.iter().map(move |account| (flavor.path.clone(), account))
            })
            .filter(|(_, account)| account.enabled && !account.export_uploaded)
            .filter(|(_, account)| {
                !self.backoff.get(&account.saved_variables).is_some_and(|b| b.next_attempt_at > now)
            })
            .filter_map(|(flavor_path, account)| {
                let text = wow::savedvars::read_text(&account.saved_variables).ok()?;
                let export = wow::savedvars::extract(&text).last_export?;
                Some((flavor_path, account.saved_variables.clone(), account.name.clone(), export))
            })
            .collect();

        let attempted = candidates.len();
        for (flavor_path, saved_variables, account_name, export) in candidates {
            self.upload_one(token, &flavor_path, &saved_variables, &account_name, &export).await;
        }
        attempted
    }

    async fn upload_one(
        &mut self,
        token: &str,
        flavor_path: &Path,
        saved_variables: &Path,
        account_name: &str,
        export: &str,
    ) {
        self.set_phase(SyncPhase::Uploading);
        self.publish();
        match api::upload(&self.client, &self.settings.site_url, token, export).await {
            Ok(result) => {
                let hash = sha256_hex(export);
                self.sync_state.mark_uploaded(&hash, Utc::now());
                if let Err(err) = config::save_state(&self.sync_state) {
                    tracing::warn!("could not persist sync state: {err:#}");
                }
                self.backoff.remove(saved_variables);
                let summary = api::summary(&result);
                self.push_history(
                    HistoryKind::Upload,
                    Outcome::Success,
                    account_name,
                    &summary,
                    None,
                );
                // `scope` is additive (an older site never sends it, meaning "officer"); a member upload only
                // applies their own directory entry and signups, so say that plainly rather than the officer
                // wording, which talks about raid-night sections a member's export never carries.
                let (notify_body, notice_text) = if result.scope.as_deref() == Some("member") {
                    let text = if summary == "No changes" {
                        "Synced your characters.".to_owned()
                    } else {
                        format!("Synced your characters: {summary}")
                    };
                    (text.clone(), text)
                } else {
                    (
                        format!("{account_name}: {summary}"),
                        format!("Synced {account_name}: {summary}"),
                    )
                };
                if self.settings.notify_on_sync {
                    notifications::notify("SideQuest Companion", &notify_body);
                }
                self.push_notice(NoticeLevel::Success, notice_text);
                self.set_phase(SyncPhase::Watching);
                self.sync.last_success = Some(Utc::now());

                self.maybe_stage_import(flavor_path, token).await;
                self.poll_guild_data().await;
                self.refresh_private_apps().await;
            }
            Err(err) => self.handle_upload_error(saved_variables, account_name, err).await,
        }
    }

    async fn handle_upload_error(
        &mut self,
        saved_variables: &Path,
        account_name: &str,
        err: ApiError,
    ) {
        // An older site rejects a non-officer's upload with 403 because it hasn't lifted the officer gate
        // yet; that's not a credential problem the member can fix, so stay quiet instead of alarming them.
        if !self.is_officer() && matches!(err, ApiError::Forbidden(_)) {
            self.backoff.remove(saved_variables);
            self.set_phase(SyncPhase::NeedsSetup(
                "Member uploads aren't on the site yet.".to_owned(),
            ));
            self.push_history(
                HistoryKind::Upload,
                Outcome::Skipped,
                account_name,
                "Member uploads aren't on the site yet.",
                None,
            );
            return;
        }
        let message = err.to_string();
        let mut recheck_account = false;
        match err {
            ApiError::Unauthorized => {
                self.connection = ConnectionState::Unauthorized(message.clone());
                self.set_phase(SyncPhase::NeedsSetup(format!("Sync token problem: {message}")));
                self.backoff.remove(saved_variables);
            }
            ApiError::Forbidden(_) => {
                self.connection = ConnectionState::Forbidden(message.clone());
                self.set_phase(SyncPhase::NeedsSetup(format!("Sync token problem: {message}")));
                self.backoff.remove(saved_variables);
                // The role may have changed since we last checked; re-check who we are.
                recheck_account = true;
            }
            _ => {
                let entry = self.backoff.entry(saved_variables.to_path_buf()).or_default();
                entry.failures += 1;
                entry.next_attempt_at = Utc::now()
                    + chrono::Duration::from_std(backoff_delay(entry.failures))
                        .unwrap_or(chrono::Duration::seconds(60));
                self.set_phase(SyncPhase::Error(message.clone()));
            }
        }
        self.push_history(HistoryKind::Upload, Outcome::Failed, account_name, &message, None);
        if self.settings.notify_on_error {
            notifications::notify("SideQuest Companion sync failed", &message);
        }
        self.push_notice(NoticeLevel::Error, format!("{account_name}: {message}"));
        if recheck_account {
            self.check_account().await;
        }
    }

    /// Fetches the current game import and writes it into `flavor`'s `SideQuest_Inbox` addon folder, when the
    /// `stage_imports` setting is on and the signed-in account is an officer (the game-import endpoint is
    /// officer-only). Runs whether or not WoW is running: WoW only reads addon files at login and `/reload`,
    /// never writes them, so there's nothing to defer.
    async fn maybe_stage_import(&mut self, flavor: &Path, token: &str) {
        if !self.settings.stage_imports || !self.is_officer() {
            return;
        }
        self.stage_import_now(flavor, token).await;
    }

    /// Writes the current game import into every discovered flavor's inbox: on the periodic while-WoW-running
    /// poll and once at startup.
    async fn stage_all_flavors(&mut self) {
        let Some(token) = self.token.clone() else { return };
        let flavors: Vec<PathBuf> =
            self.installs.iter().flat_map(|i| &i.flavors).map(|f| f.path.clone()).collect();
        for flavor in flavors {
            self.maybe_stage_import(&flavor, &token).await;
        }
        self.discover_installs();
        self.publish();
    }

    async fn stage_import_now(&mut self, flavor: &Path, token: &str) {
        let label = flavor_label(flavor);
        match api::game_import(&self.client, &self.settings.site_url, token).await {
            Ok(game_import) => match wow::inbox_file::write(
                flavor,
                &game_import.payload,
                game_import.generated_at,
                Utc::now(),
            ) {
                Ok(()) => {
                    self.push_history(
                        HistoryKind::ImportStaged,
                        Outcome::Success,
                        &label,
                        "Game import staged".to_owned().as_str(),
                        None,
                    );
                }
                Err(err) => {
                    self.push_history(
                        HistoryKind::ImportStaged,
                        Outcome::Failed,
                        &label,
                        &err.to_string(),
                        None,
                    );
                }
            },
            // An old (or unupgraded) site answers 401/403/404 here: it either doesn't support the game-import
            // endpoint yet, or this account isn't an officer there. Either way there's nothing to stage, quietly.
            Err(ApiError::Unauthorized | ApiError::Forbidden(_) | ApiError::NotFound) => {
                tracing::debug!(
                    "game-import not available for this account or site; treating as nothing to stage"
                );
            }
            Err(err) => {
                self.push_history(
                    HistoryKind::ImportStaged,
                    Outcome::Failed,
                    &label,
                    &err.to_string(),
                    None,
                );
            }
        }
    }

    async fn poll_wow_running(&mut self) {
        self.wow_running = wow::process::is_wow_running();
        self.publish();
    }

    // --- Addon / app updates -------------------------------------------------------------------------------------

    async fn check_addon_release(&mut self) {
        self.last_addon_check = Some(tokio::time::Instant::now());
        self.addon_release = crate::state::ReleaseCheck::Checking;
        self.publish();
        match release::list(&self.client, release::ADDON_REPO, ADDON_RELEASE_LIST_LIMIT).await {
            Ok(releases) => {
                self.addon_release = match releases.first() {
                    Some(latest) => crate::state::ReleaseCheck::Known {
                        latest: latest.to_state(),
                        checked_at: Utc::now(),
                    },
                    None => crate::state::ReleaseCheck::Failed("No addon releases found".into()),
                };
                self.last_addon_releases = releases;
                self.publish();
                if self.settings.auto_update_addon {
                    self.auto_install_outdated_addons().await;
                }
            }
            Err(err) => {
                self.addon_release = crate::state::ReleaseCheck::Failed(err.to_string());
                self.publish();
            }
        }
    }

    async fn auto_install_outdated_addons(&mut self) {
        if self.settings.addon_pinned_version.is_some() {
            return;
        }
        let Some(release) = self.last_addon_releases.first().cloned() else { return };
        let outdated_flavors: Vec<PathBuf> = self
            .installs
            .iter()
            .flat_map(|install| install.flavors.iter())
            .filter(|flavor| {
                matches!(&flavor.addon, InstalledAddon::Installed { version, .. } if release::compare(version, &release.version) == VersionStatus::Outdated)
            })
            .map(|flavor| flavor.path.clone())
            .collect();
        for flavor_path in outdated_flavors {
            self.install_addon(&release, &flavor_path).await;
        }
    }

    async fn install_addon(&mut self, release: &release::GithubRelease, flavor_dir: &Path) {
        let label =
            flavor_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        match addon_install::install_latest(&self.client, release, flavor_dir).await {
            Ok(version) => {
                self.push_history(
                    HistoryKind::AddonInstalled,
                    Outcome::Success,
                    &label,
                    &format!("Installed addon {version}"),
                    None,
                );
                // WoW reads addon files only at login and /reload, so a running game keeps the old
                // version until then.
                let hint =
                    if self.wow_running { " \u{2014} type /reload in game to load it" } else { "" };
                self.push_notice(
                    NoticeLevel::Success,
                    format!("Addon updated to {version} ({label}){hint}"),
                );
            }
            Err(err) => {
                self.push_history(
                    HistoryKind::AddonInstalled,
                    Outcome::Failed,
                    &label,
                    &err.to_string(),
                    None,
                );
                let hint = if self.wow_running {
                    " \u{2014} if it keeps failing, close WoW and try again"
                } else {
                    ""
                };
                self.push_notice(
                    NoticeLevel::Error,
                    format!("Addon install failed ({label}): {err}{hint}"),
                );
            }
        }
        self.discover_installs();
        self.publish();
    }

    async fn check_app_update(&mut self) {
        self.app_update = crate::state::AppUpdate::Checking;
        self.publish();
        match release::latest(&self.client, release::APP_REPO).await {
            Ok(release) => {
                self.last_app_release = Some(release.clone());
                self.app_update = match release::compare(&self.app_version, &release.version) {
                    VersionStatus::Outdated => {
                        crate::state::AppUpdate::Available(release.to_state())
                    }
                    _ => crate::state::AppUpdate::UpToDate { checked_at: Utc::now() },
                };
            }
            Err(err) => {
                tracing::warn!("checking for an app update failed: {err:#}");
                self.app_update = crate::state::AppUpdate::Failed(format!("{err:#}"));
            }
        }
        self.publish();

        let auto_version = match &self.app_update {
            crate::state::AppUpdate::Available(latest)
                if should_auto_update_app(
                    &self.settings,
                    self_update::can_self_update(),
                    self.sync_state.auto_update_attempted.as_deref(),
                    &latest.version,
                ) =>
            {
                Some(latest.version.clone())
            }
            _ => None,
        };
        if let Some(version) = auto_version {
            self.auto_update_app(version).await;
        }
    }

    /// Installs the update a check just found and restarts into it. The version is recorded first, so a
    /// relaunch that still finds itself outdated can't install and restart over and over.
    async fn auto_update_app(&mut self, version: String) {
        self.sync_state.auto_update_attempted = Some(version.clone());
        if let Err(err) = config::save_state(&self.sync_state) {
            tracing::warn!(
                "could not persist the auto-update attempt, not updating automatically: {err:#}"
            );
            return;
        }
        tracing::info!(%version, "installing app update automatically");
        self.install_app_update().await;
        if !matches!(self.app_update, crate::state::AppUpdate::ReadyToRestart(_)) {
            return; // the failure is in the snapshot and history; the Install button stays
        }
        notifications::notify(
            "SideQuest Companion",
            &format!("Updated to v{version}; restarting to finish."),
        );
        self.flush();
        if self_update::INSTALLER_RESTARTS_APP {
            return; // setup closes this app through `--quit` and starts the new version
        }
        match self_update::relaunch() {
            Ok(()) => std::process::exit(0),
            Err(err) => tracing::warn!("installed v{version} but could not relaunch: {err:#}"),
        }
    }

    // --- Events and reminders -----------------------------------------------------------------------------------

    async fn refresh_events(&mut self) {
        if !self.is_signed_in() {
            return;
        }
        let result = if self.settings.reminders.scope == ReminderScope::SignedUp {
            match self.effective_calendar_url().map(str::to_owned) {
                Some(url) => reminders::fetch_calendar(&self.client, &url).await,
                None => Err(anyhow::anyhow!("no private calendar link saved; add one in Settings")),
            }
        } else {
            reminders::fetch_public_events(
                &self.client,
                &self.settings.site_url,
                &self.settings.reminders.kinds,
            )
            .await
        };
        match result {
            Ok(events) => {
                self.events =
                    EventsState { upcoming: events, fetched_at: Some(Utc::now()), error: None };
            }
            Err(err) => self.events.error = Some(err.to_string()),
        }
        self.publish();
    }

    /// Keeps the list of Warlocks the Hitchhiker addon can ask current, wherever Hitchhiker is installed. Needs no
    /// account, and a failure is only logged: the lists already there stay useful.
    async fn refresh_drivers(&self) {
        for flavor in self.installs.iter().flat_map(|install| &install.flavors) {
            let lists = wow::drivers_file::LISTS_URL;
            if let Err(err) = wow::drivers_file::refresh(&self.client, lists, &flavor.path).await {
                tracing::warn!("could not refresh Hitchhiker's driver lists: {err:#}");
            }
        }
    }

    async fn reminder_tick(&mut self) {
        if !self.is_signed_in() || self.events.upcoming.is_empty() {
            return;
        }
        let due = self.reminder_scheduler.due(
            &self.events.upcoming,
            &self.settings.reminders,
            Utc::now(),
        );
        if due.is_empty() {
            return;
        }
        for event in &due {
            let body = format!("{} starts at {}", event.title, event.starts_at.format("%H:%M UTC"));
            notifications::notify(&format!("Upcoming: {}", event.title), &body);
            self.push_notice(
                NoticeLevel::Info,
                format!("Reminder: {} at {}", event.title, event.starts_at.format("%H:%M UTC")),
            );
        }
        self.publish();
    }

    // --- Live guild data ------------------------------------------------------------------------------------

    /// Refreshes [`GuildData`] with the sync token: standings, site events, a running recruitment drive,
    /// roster and news. Runs once at startup, right after every successful upload, and every
    /// [`GUILD_DATA_INTERVAL`] while running. 401/403/404 from an older or non-member site are tolerated
    /// quietly, section by section: that section is simply left empty, with no notice raised.
    async fn poll_guild_data(&mut self) {
        let display_name = match &self.account {
            AccountState::SignedIn(member) => member.display_name.clone(),
            _ => return,
        };
        let Some(token) = self.token.clone() else { return };
        let site = self.settings.site_url.clone();

        let standings = self.fetch_standings(&site, &token, &display_name).await;
        let (site_events, drive) = self.fetch_events_and_drive(&site, &token, &display_name).await;
        let roster = self.fetch_roster(&site, &token).await;
        let news = self.fetch_news(&site, &token).await;

        self.guild =
            GuildData { standings, site_events, drive, roster, news, fetched_at: Some(Utc::now()) };
        self.publish();
    }

    async fn fetch_standings(&self, site: &str, token: &str, you: &str) -> Option<Standings> {
        match api::standings(&self.client, site, token).await {
            Ok(resp) => Some(build_standings(resp, you)),
            Err(err) => {
                tracing::debug!("standings not available: {err:#}");
                None
            }
        }
    }

    async fn fetch_events_and_drive(
        &self,
        site: &str,
        token: &str,
        you: &str,
    ) -> (Vec<SiteEvent>, Option<Drive>) {
        let list = match api::events(&self.client, site, token).await {
            Ok(list) => list,
            Err(err) => {
                tracing::debug!("events not available: {err:#}");
                return (Vec::new(), None);
            }
        };
        let now = Utc::now();
        let running_drive = list.iter().find(|event| {
            event.kind == "recruitment"
                && event.status == "scheduled"
                && event.starts_at <= now
                && event.ends_at.is_none_or(|ends_at| now <= ends_at)
        });
        let drive = match running_drive {
            Some(event) => match api::recruitment_drive(&self.client, site, token, &event.id).await
            {
                Ok(dto) => Some(build_drive(dto, you)),
                Err(err) => {
                    tracing::debug!("recruitment drive not available: {err:#}");
                    None
                }
            },
            None => None,
        };
        let site_events = list
            .into_iter()
            .map(|event| SiteEvent {
                id: event.id,
                kind: event.kind,
                title: event.title,
                starts_at: event.starts_at,
                ends_at: event.ends_at,
                status: event.status,
                going: event.counts.as_ref().map(|c| c.signed).unwrap_or(0),
                maybe: event.counts.as_ref().map(|c| c.tentative).unwrap_or(0),
                my_answer: event.my_signup.map(|m| m.status),
            })
            .collect();
        (site_events, drive)
    }

    async fn fetch_roster(&self, site: &str, token: &str) -> Vec<RosterMember> {
        match api::guild_roster(&self.client, site, token).await {
            Ok(resp) => resp
                .members
                .into_iter()
                .map(|member| RosterMember {
                    name: member.name,
                    rank: member.rank,
                    characters: member
                        .characters
                        .into_iter()
                        .map(|character| RosterCharacter {
                            name: character.name,
                            class: character.wow_class,
                            level: character.level,
                            last_seen_at: character.last_seen_at,
                        })
                        .collect(),
                })
                .collect(),
            Err(err) => {
                tracing::debug!("guild roster not available: {err:#}");
                Vec::new()
            }
        }
    }

    async fn fetch_news(&self, site: &str, token: &str) -> Vec<NewsItem> {
        match api::guild_news(&self.client, site, token).await {
            Ok(resp) => resp
                .items
                .into_iter()
                .map(|item| NewsItem { id: item.id, at: item.at, text: item.text })
                .collect(),
            Err(err) => {
                tracing::debug!("guild news not available: {err:#}");
                Vec::new()
            }
        }
    }

    // --- Private apps ---------------------------------------------------------------------------------------

    /// Refreshes the private apps (generic member downloads) the signed-in member can access: the list, then
    /// each one's latest release and this platform's asset. Only a successful response grants access.
    async fn refresh_private_apps(&mut self) {
        if !self.is_signed_in() {
            return;
        }
        let Some(token) = self.token.clone() else { return };
        let site = self.settings.site_url.clone();
        self.private_apps_status = PrivateAppsStatus::Checking;
        self.publish();
        let listed = match api::private_apps(&self.client, &site, &token).await {
            Ok(apps) => apps,
            Err(err) => {
                tracing::warn!("could not check member apps: {err}");
                self.private_apps.clear();
                self.private_apps_status = PrivateAppsStatus::Failed(err.to_string());
                self.publish();
                return;
            }
        };
        let mut apps = Vec::with_capacity(listed.len());
        for dto in listed {
            let release =
                match api::private_app_release(&self.client, &site, &token, &dto.slug).await {
                    Ok(r) => PrivateAppRelease::Known {
                        version: r.version,
                        notes: r.notes,
                        published_at: r.published_at,
                        addon: private_apps::pick_addon(&dto.slug, &r.assets).map(|a| {
                            PrivateAppAsset {
                                name: a.name.clone(),
                                size: a.size,
                                sha256: a.sha256.clone(),
                            }
                        }),
                        asset: private_apps::pick_asset(&r.assets).map(|a| PrivateAppAsset {
                            name: a.name.clone(),
                            size: a.size,
                            sha256: a.sha256.clone(),
                        }),
                    },
                    Err(err) => {
                        tracing::debug!("release for private app {}: {err:#}", dto.slug);
                        PrivateAppRelease::Failed(err.to_string())
                    }
                };
            // Keep an in-progress or finished download across a refresh instead of resetting it to Idle.
            let download = self
                .private_apps
                .iter()
                .find(|a| a.slug == dto.slug)
                .map(|a| a.download.clone())
                .unwrap_or_default();
            apps.push(PrivateApp {
                slug: dto.slug,
                name: dto.name,
                summary: dto.summary,
                release,
                download,
            });
        }
        if apps.len() != self.private_apps.len() {
            tracing::info!(count = apps.len(), "member apps available");
        }
        self.private_apps = apps;
        self.private_apps_status = PrivateAppsStatus::Ready;
        for flavor in self.installs.iter_mut().flat_map(|install| &mut install.flavors) {
            wow::discovery::scan_extras(flavor, &self.private_apps);
        }
        self.publish();
    }

    /// Downloads and verifies `slug`'s release asset for this platform, saves it to the user's Downloads
    /// folder, and hands it to the user (launches a Windows setup, or reveals the folder otherwise).
    async fn download_private_app(&mut self, slug: String) {
        let Some(app) = self.private_apps.iter().find(|a| a.slug == slug).cloned() else { return };
        let PrivateAppRelease::Known { asset: Some(asset), .. } = app.release else {
            self.push_notice(
                NoticeLevel::Warning,
                format!("{} has no build for this computer yet.", app.name),
            );
            self.publish();
            return;
        };
        let Some(token) = self.token.clone() else { return };
        let site = self.settings.site_url.clone();

        self.set_private_app_download(&slug, PrivateAppDownload::Downloading { progress: 0.0 });
        self.publish();

        let state = self.state.clone();
        let repaint = self.repaint.clone();
        let progress_slug = slug.clone();
        let progress: Box<dyn Fn(f32) + Send + Sync> = Box::new(move |fraction: f32| {
            if let Ok(mut snapshot) = state.write()
                && let Some(entry) =
                    snapshot.private_apps.iter_mut().find(|a| a.slug == progress_slug)
            {
                entry.download = PrivateAppDownload::Downloading { progress: fraction };
            }
            repaint();
        });

        let result = api::download_private_app_asset(
            &self.client,
            &site,
            &token,
            &slug,
            &asset.name,
            &asset.sha256,
            progress.as_ref(),
        )
        .await;
        match result {
            Ok(bytes) => match private_apps::save_to_downloads(&asset.name, &bytes) {
                Ok(path) => {
                    self.set_private_app_download(
                        &slug,
                        PrivateAppDownload::Done { path: path.clone() },
                    );
                    private_apps::reveal_or_launch(&path);
                }
                Err(err) => {
                    let message = format!("{err:#}");
                    tracing::warn!("saving {}: {message}", asset.name);
                    self.set_private_app_download(&slug, PrivateAppDownload::Failed(message));
                }
            },
            Err(err) => {
                let message = format!("{err:#}");
                tracing::warn!("downloading {}: {message}", asset.name);
                self.set_private_app_download(&slug, PrivateAppDownload::Failed(message));
            }
        }
        self.publish();
    }

    fn set_private_app_download(&mut self, slug: &str, download: PrivateAppDownload) {
        if let Some(app) = self.private_apps.iter_mut().find(|a| a.slug == slug) {
            app.download = download;
        }
    }

    // --- Notices, history, publishing ----------------------------------------------------------------------------

    fn push_notice(&mut self, level: NoticeLevel, text: String) {
        self.notice_seq += 1;
        self.notices.push(Notice { id: self.notice_seq, level, text, at: Utc::now() });
    }

    fn sweep_notices(&mut self) {
        let cutoff = Utc::now() - NOTICE_LIFETIME;
        let before = self.notices.len();
        self.notices.retain(|n| n.at > cutoff);
        if self.notices.len() != before {
            self.publish();
        }
    }

    fn push_history(
        &mut self,
        kind: HistoryKind,
        outcome: Outcome,
        subject: &str,
        summary: &str,
        detail: Option<String>,
    ) {
        history::append(
            &mut self.history,
            HistoryEntry {
                at: Utc::now(),
                kind,
                outcome,
                subject: subject.to_owned(),
                summary: summary.to_owned(),
                detail,
            },
        );
        if let Err(err) = history::save(&self.history) {
            tracing::warn!("could not persist history: {err:#}");
        }
    }

    fn set_phase(&mut self, phase: SyncPhase) {
        self.sync.phase = phase;
        self.sync.last_attempt = Some(Utc::now());
    }

    /// Builds the combat log watcher's config from current settings/token and pushes it if changed; called
    /// whenever either changes (the watcher runs independently and only re-reads this via the channel).
    fn publish_combatlog_config(&self) {
        let cfg = WatcherConfig {
            enabled: self.settings.upload_pulls,
            site_url: self.settings.site_url.clone(),
            token: self.token.clone(),
            wow_roots: self.settings.wow_roots.clone(),
            auto_detect: self.settings.auto_detect,
            notify_on_pull_upload: self.settings.notify_on_pull_upload,
            pug: self.settings.pug_pulls,
        };
        self.combatlog_config_tx.send_if_modified(|current| {
            if *current == cfg {
                false
            } else {
                *current = cfg.clone();
                true
            }
        });
    }

    fn handle_combatlog_event(&mut self, event: WatcherEvent) {
        match event {
            WatcherEvent::CombatLog(status) => self.combat_log = status,
            WatcherEvent::PullUploaded(pull) => {
                self.pulls.insert(0, pull);
                self.pulls.truncate(crate::state::MAX_RECENT_PULLS);
            }
            WatcherEvent::PullReviewUpdated { id, attempt, review_status } => {
                if let Some(entry) = self.pulls.iter_mut().find(|p| p.id == id) {
                    if attempt.is_some() {
                        entry.attempt = attempt;
                    }
                    entry.review_status = review_status;
                }
            }
        }
        self.publish();
    }

    fn publish(&self) {
        let snapshot = Snapshot {
            settings: self.settings.clone(),
            token: self
                .token
                .as_deref()
                .map(|t| TokenState::Present { masked: secrets::masked(t) })
                .unwrap_or(TokenState::Missing),
            calendar_linked: self.effective_calendar_url().is_some(),
            login: self.login.clone(),
            account: self.account.clone(),
            connection: self.connection.clone(),
            sync: self.sync.clone(),
            installs: self.installs.clone(),
            history: self.history.clone(),
            addon_release: self.addon_release.clone(),
            addon_releases: self.last_addon_releases.iter().map(|r| r.to_state()).collect(),
            installing: self.installing.clone(),
            app_update: self.app_update.clone(),
            events: self.events.clone(),
            guild: self.guild.clone(),
            wow_running: self.wow_running,
            notices: self.notices.clone(),
            app_version: self.app_version.clone(),
            combat_log: self.combat_log.clone(),
            pulls: self.pulls.clone(),
            private_apps: self.private_apps.clone(),
            private_apps_status: self.private_apps_status.clone(),
        };
        match self.state.write() {
            Ok(mut guard) => *guard = snapshot,
            Err(poisoned) => *poisoned.into_inner() = snapshot,
        }
        (self.repaint)();
    }

    /// Persist everything that isn't already saved incrementally, so a restart loses nothing.
    fn flush(&mut self) {
        if let Err(err) = config::save_settings(&self.settings) {
            tracing::warn!("flush: could not save settings: {err:#}");
        }
        if let Err(err) = config::save_state(&self.sync_state) {
            tracing::warn!("flush: could not save sync state: {err:#}");
        }
        if let Err(err) = history::save(&self.history) {
            tracing::warn!("flush: could not save history: {err:#}");
        }
    }
}

/// The computer's name for the authorize page and the token name, e.g. `Coffee's MacBook Pro`.
fn device_name() -> String {
    sysinfo::System::host_name()
        .ok()
        .map(|name| name.trim().trim_end_matches(".local").to_owned())
        .filter(|name| !name.is_empty())
        .map(|name| name.chars().take(40).collect())
        .unwrap_or_else(|| "this computer".to_owned())
}

fn open_in_browser(url: &str) {
    if let Err(err) = open::that_detached(url) {
        tracing::warn!("could not open the browser: {err}");
    }
}

fn enrich_account(account: &mut Account, sync_state: &config::SyncState) {
    let text = match wow::savedvars::read_text(&account.saved_variables) {
        Ok(text) => text,
        Err(err) => {
            account.read_problem = Some(format!("{err:#}"));
            return;
        }
    };
    account.read_problem = wow::savedvars::parse_problem(&text);
    let parsed = wow::savedvars::extract(&text);
    account.pending = parsed.pending;
    match parsed.last_export {
        Some(export) => {
            let hash = sha256_hex(&export);
            account.export_uploaded = sync_state.is_uploaded(&hash);
            account.export_hash = Some(hash);
        }
        None => {
            account.export_hash = None;
            account.export_uploaded = false;
        }
    }
}

/// Builds [`Standings`] from [`api::StandingsResponse`]: the top 10 rows by PR, and the signed-in member's own
/// row and rank (matched by display name), when they're on the list.
fn build_standings(resp: api::StandingsResponse, you: &str) -> Standings {
    let mut rows: Vec<StandingsRow> = resp
        .rows
        .into_iter()
        .map(|row| StandingsRow {
            name: row.name,
            class: row.wow_class,
            ep: row.ep,
            gp: row.gp,
            pr: row.pr,
            trial: row.trial,
        })
        .collect();
    rows.sort_by(|a, b| b.pr.partial_cmp(&a.pr).unwrap_or(std::cmp::Ordering::Equal));
    let your_rank = rows.iter().position(|row| row.name == you).map(|ix| ix + 1);
    let you_row = your_rank.map(|rank| rows[rank - 1].clone());
    let top = rows.into_iter().take(10).collect();
    Standings { top, you: you_row, your_rank }
}

/// Builds a [`Drive`] from [`api::RecruitmentDriveDto`]: the leaderboard, and the recruits the signed-in
/// member invited.
fn build_drive(dto: api::RecruitmentDriveDto, you: &str) -> Drive {
    let leaders = dto
        .leaders
        .into_iter()
        .map(|leader| DriveLeader {
            inviter: leader.inviter,
            invited: leader.invited,
            potential: leader.counting,
            qualified: leader.qualified,
        })
        .collect();
    let your_recruits = dto
        .recruits
        .into_iter()
        .filter(|recruit| recruit.inviter == you)
        .map(|recruit| DriveRecruitRow {
            recruit: recruit.recruit,
            status: recruit.status,
            qualifies_at: recruit.qualifies_at,
            reason: recruit.reason,
        })
        .collect();
    Drive { event_id: dto.event_id, title: dto.title, leaders, your_recruits }
}

fn sha256_hex(payload: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(payload.as_bytes());
    hex::encode(hasher.finalize())
}

fn account_label(saved_variables: &Path) -> String {
    // .../<ACCOUNT>/SavedVariables/SideQuest.lua -> "<flavor> · <ACCOUNT>"
    let account = saved_variables
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned());
    let flavor = saved_variables.ancestors().find_map(|p| {
        let name = p.file_name()?.to_string_lossy();
        (name.starts_with('_') && name.ends_with('_')).then(|| name.into_owned())
    });
    match (flavor, account) {
        (Some(flavor), Some(account)) => format!("{flavor} · {account}"),
        (None, Some(account)) => account,
        _ => saved_variables.display().to_string(),
    }
}

/// A flavor path's label for history entries, e.g. `_forever_`.
fn flavor_label(flavor: &Path) -> String {
    flavor
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| flavor.display().to_string())
}

/// Whether a check that found `latest` should install it unattended: the user left both update switches on,
/// this install can replace itself, and this version hasn't been tried automatically before.
fn should_auto_update_app(
    settings: &Settings,
    can_self_update: bool,
    already_attempted: Option<&str>,
    latest: &str,
) -> bool {
    settings.check_app_updates
        && settings.auto_update_app
        && can_self_update
        && already_attempted != Some(latest)
}

/// Which release `version` (`None` = latest) picks out of `releases` (newest first) to install, and what the
/// pin should become afterwards: `None` to clear it (installing the latest, by any path, always clears the
/// pin), `Some` to set it (installing anything older pins that version so auto-update leaves it alone).
fn select_addon_install<'a>(
    releases: &'a [release::GithubRelease],
    version: Option<&str>,
) -> Option<(&'a release::GithubRelease, Option<String>)> {
    let latest = releases.first()?;
    let target = version.unwrap_or(latest.version.as_str());
    let release = releases.iter().find(|r| r.version == target)?;
    let pin = (release.version != latest.version).then(|| release.version.clone());
    Some((release, pin))
}

async fn install_express_bundle(addons: PathBuf) -> anyhow::Result<()> {
    // Polestar is ~95 MiB. Do not use the sync client's 30-second timeout or block sync while it downloads.
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(600))
        .build()?;
    let guide = release::download_express(&client).await?;
    let polestar = if addons.join("Polestar/Polestar.toc").try_exists()? {
        None
    } else {
        Some(release::download_polestar(&client).await?)
    };
    tokio::task::spawn_blocking(move || {
        addon_install::install_express(&guide, polestar.as_deref(), &addons)
    })
    .await?
}

fn backoff_delay(failures: u32) -> Duration {
    let multiplier = 1u32.checked_shl(failures.saturating_sub(1).min(10)).unwrap_or(u32::MAX);
    let candidate = BASE_BACKOFF.saturating_mul(multiplier);
    candidate.min(MAX_BACKOFF)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addon_release_checks_every_15_minutes_with_wow_running_and_hourly_otherwise() {
        let mins = |m: u64| Some(Duration::from_secs(m * 60));
        assert!(addon_release_due(None, false), "never checked");
        // Ticks land a little early or late; a 15-minute tick must still count.
        assert!(addon_release_due(mins(15), true));
        assert!(addon_release_due(Some(Duration::from_secs(14 * 60 + 30)), true));
        assert!(!addon_release_due(mins(5), true), "a manual check just ran");
        assert!(!addon_release_due(mins(15), false));
        assert!(!addon_release_due(mins(45), false));
        assert!(addon_release_due(mins(60), false));
        assert!(addon_release_due(Some(Duration::from_secs(59 * 60 + 30)), false));
    }

    #[test]
    fn backoff_delay_doubles_and_caps() {
        assert_eq!(backoff_delay(1), Duration::from_secs(15));
        assert_eq!(backoff_delay(2), Duration::from_secs(30));
        assert_eq!(backoff_delay(3), Duration::from_secs(60));
        assert_eq!(backoff_delay(20), MAX_BACKOFF);
    }

    #[test]
    fn account_label_combines_flavor_and_account_name() {
        let path = PathBuf::from(
            "/Applications/World of Warcraft/_retail_/WTF/Account/MYACCOUNT/SavedVariables/SideQuest.lua",
        );
        assert_eq!(account_label(&path), "_retail_ · MYACCOUNT");
    }

    fn test_engine(site_url: String, roots: Vec<PathBuf>) -> Engine {
        let settings =
            Settings { site_url, wow_roots: roots, auto_detect: false, ..Settings::default() };
        let mut engine = Engine::new(
            Arc::new(RwLock::new(Snapshot::default())),
            Arc::new(|| {}),
            settings,
            Vec::new(),
            config::SyncState::default(),
            Some("sqs_test".to_owned()),
            None,
        );
        engine.account = AccountState::SignedIn(crate::state::Member {
            display_name: "Officer".to_owned(),
            avatar_url: None,
            is_officer: true,
        });
        engine
    }

    #[tokio::test]
    async fn sync_now_with_nothing_new_says_so() {
        let mut engine = test_engine("http://127.0.0.1:9".to_owned(), Vec::new());
        engine.rescan_and_sync(true).await;
        assert!(engine.notices.iter().any(|n| n.text == engine.sync_nothing_new_message()));

        // A background rescan finding nothing stays quiet.
        engine.notices.clear();
        engine.rescan_and_sync(false).await;
        assert!(engine.notices.is_empty());
    }

    fn write_account(root: &Path, flavor: &str, account: &str, body: &str) -> PathBuf {
        let sv_dir =
            root.join(flavor).join("WTF").join("Account").join(account).join("SavedVariables");
        std::fs::create_dir_all(&sv_dir).unwrap();
        let path = sv_dir.join("SideQuest.lua");
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn nothing_new_message_says_no_install_found() {
        let mut engine = test_engine("http://127.0.0.1:9".to_owned(), Vec::new());
        engine.discover_installs();
        assert_eq!(
            engine.sync_nothing_new_message(),
            "No WoW: Forever install found. Auto-detect is off in Settings; add the WoW folder there, or \
             turn auto-detect back on."
        );
    }

    #[test]
    fn nothing_new_message_says_no_save_file_yet() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("_forever_")).unwrap();
        let mut engine =
            test_engine("http://127.0.0.1:9".to_owned(), vec![root.path().to_path_buf()]);
        engine.discover_installs();
        let message = engine.sync_nothing_new_message();
        assert!(message.starts_with("WoW hasn't saved SideQuest data yet."), "{message}");
        let accounts = Path::new("WTF").join("Account");
        assert!(message.contains(&accounts.display().to_string()));
    }

    #[test]
    fn nothing_new_message_names_the_save_with_no_export() {
        let root = tempfile::tempdir().unwrap();
        let sv = write_account(root.path(), "_forever_", "ACC", "SideQuestDB = {\n}\n");
        let mut engine =
            test_engine("http://127.0.0.1:9".to_owned(), vec![root.path().to_path_buf()]);
        engine.discover_installs();
        let message = engine.sync_nothing_new_message();
        assert!(message.contains(&sv.display().to_string()), "{message}");
        assert!(message.contains("/sq export"), "{message}");
    }

    #[test]
    fn nothing_new_message_says_every_account_switched_off() {
        let root = tempfile::tempdir().unwrap();
        let sv = write_account(
            root.path(),
            "_forever_",
            "ACC",
            "SideQuestDB = {\n    [\"lastExport\"] = \"SQX1:abc\",\n}\n",
        );
        let mut engine =
            test_engine("http://127.0.0.1:9".to_owned(), vec![root.path().to_path_buf()]);
        engine.settings.disabled_accounts = vec![sv];
        engine.discover_installs();
        assert!(
            engine
                .sync_nothing_new_message()
                .starts_with("Every save file Companion found is switched off")
        );
    }

    #[test]
    fn nothing_new_message_says_when_the_latest_export_was_uploaded() {
        let root = tempfile::tempdir().unwrap();
        write_account(
            root.path(),
            "_forever_",
            "ACC",
            "SideQuestDB = {\n    [\"lastExport\"] = \"SQX1:abc\",\n}\n",
        );
        let mut sync_state = config::SyncState::default();
        sync_state.mark_uploaded(&sha256_hex("SQX1:abc"), Utc::now());
        let mut engine =
            test_engine("http://127.0.0.1:9".to_owned(), vec![root.path().to_path_buf()]);
        engine.sync_state = sync_state;
        engine.discover_installs();
        let message = engine.sync_nothing_new_message();
        assert!(
            message.starts_with("Nothing new to sync. The latest export was uploaded"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn staging_an_import_writes_the_inbox_file_immediately_even_while_wow_is_running() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/epgp/game-import"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "payload": "SQI1:xyz",
                "generated_at": "2026-01-01T00:00:00Z",
            })))
            .mount(&server)
            .await;

        let root = tempfile::tempdir().unwrap();
        let flavor = root.path().join("_forever_");
        std::fs::create_dir_all(&flavor).unwrap();

        let mut engine = test_engine(server.uri(), Vec::new());
        // The old contract refused to stage until this went false; the new one must ignore it entirely.
        engine.wow_running = true;

        engine.handle_stage_import_command(flavor.clone()).await;

        let lua =
            std::fs::read_to_string(flavor.join("Interface/AddOns/SideQuest_Inbox/Inbox.lua"))
                .unwrap();
        assert!(lua.contains("SQI1:xyz"), "{lua}");
        assert!(
            engine.notices.iter().all(|n| !n.text.contains("Close WoW")),
            "staging must not ask to close WoW anymore: {:?}",
            engine.notices
        );
        assert!(
            engine
                .history
                .iter()
                .any(|h| h.kind == HistoryKind::ImportStaged && h.outcome == Outcome::Success)
        );
    }

    #[tokio::test]
    async fn stage_import_treats_401_403_404_as_nothing_to_stage_without_a_failure_entry() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for status in [401, 403, 404] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/api/epgp/game-import"))
                .respond_with(ResponseTemplate::new(status))
                .mount(&server)
                .await;

            let root = tempfile::tempdir().unwrap();
            let flavor = root.path().join("_forever_");
            std::fs::create_dir_all(&flavor).unwrap();
            let mut engine = test_engine(server.uri(), Vec::new());

            engine.stage_import_now(&flavor, "sqs_test").await;

            assert!(
                engine.history.is_empty(),
                "status {status} must not record a failed import-staged entry: {:?}",
                engine.history
            );
            assert!(
                !flavor.join("Interface/AddOns/SideQuest_Inbox/Inbox.lua").exists(),
                "status {status} must not write anything"
            );
        }
    }

    #[test]
    fn nothing_new_message_falls_back_for_mixed_backoff_state() {
        let mut engine = test_engine("http://127.0.0.1:9".to_owned(), Vec::new());
        let saved_variables =
            PathBuf::from("/tmp/fake/_forever_/WTF/Account/ACC/SavedVariables/SideQuest.lua");
        engine.installs = vec![WowInstall {
            root: PathBuf::from("/tmp/fake"),
            source: crate::state::InstallSource::UserAdded,
            flavors: vec![crate::state::Flavor {
                dir_name: "_forever_".to_owned(),
                path: PathBuf::from("/tmp/fake/_forever_"),
                addon: InstalledAddon::Missing,
                extra_versions: Default::default(),
                accounts: vec![Account {
                    name: "ACC".to_owned(),
                    saved_variables,
                    enabled: true,
                    modified: None,
                    pending: None,
                    export_hash: Some("deadbeef".to_owned()),
                    export_uploaded: false,
                    read_problem: None,
                }],
                inbox_staged_at: None,
            }],
        }];
        assert_eq!(engine.sync_nothing_new_message(), NOTHING_NEW_TO_SYNC);
    }

    #[tokio::test]
    async fn member_upload_is_no_longer_refused() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/epgp/imports"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "recorder": "Member",
                "sessions": {"new": 0, "updated": 0},
                "encounters": {"new": 0, "updated": 0},
                "loot": {"new": 0, "updated": 0, "voided": 0},
                "awards": {"new": 0, "updated": 0, "voided": 0},
                "unlinked_characters": [],
                "signups": {"applied": 1},
                "scope": "member"
            })))
            .mount(&server)
            .await;

        let root = tempfile::tempdir().unwrap();
        write_account(
            root.path(),
            "_forever_",
            "ACC",
            "SideQuestDB = {\n    [\"lastExport\"] = \"SQX1:abc\",\n}\n",
        );
        let mut engine = test_engine(server.uri(), vec![root.path().to_path_buf()]);
        engine.account = AccountState::SignedIn(crate::state::Member {
            display_name: "Member".to_owned(),
            avatar_url: None,
            is_officer: false,
        });

        engine.rescan_and_sync(true).await;

        assert!(
            !matches!(&engine.sync.phase, SyncPhase::NeedsSetup(reason) if reason.contains("officer")),
            "a member must not be told sync is for officers: {:?}",
            engine.sync.phase
        );
        assert!(
            engine
                .history
                .iter()
                .any(|h| h.kind == HistoryKind::Upload && h.outcome == Outcome::Success),
            "a member's upload must succeed: {:?}",
            engine.history
        );
        assert!(
            engine.notices.iter().any(|n| n.text.contains("Synced your characters")),
            "a member's success message should use member wording: {:?}",
            engine.notices
        );
    }

    #[test]
    fn auto_update_installs_each_version_once_and_respects_the_switches() {
        let on = Settings::default();
        assert!(on.auto_update_app, "on by default");
        assert!(should_auto_update_app(&on, true, None, "0.2.2"));
        assert!(
            should_auto_update_app(&on, true, Some("0.2.1"), "0.2.2"),
            "a newer version is tried"
        );
        assert!(
            !should_auto_update_app(&on, true, Some("0.2.2"), "0.2.2"),
            "never twice: no restart loop"
        );
        assert!(
            !should_auto_update_app(&on, false, None, "0.2.2"),
            "a read-only install waits for the user"
        );

        let off = Settings { auto_update_app: false, ..Settings::default() };
        assert!(!should_auto_update_app(&off, true, None, "0.2.2"));
        let no_checks = Settings { check_app_updates: false, ..Settings::default() };
        assert!(!should_auto_update_app(&no_checks, true, None, "0.2.2"));
    }

    #[test]
    fn settings_saved_before_auto_update_existed_turn_it_on() {
        let old: Settings = serde_json::from_str(r#"{"check_app_updates": true}"#).unwrap();
        assert!(old.auto_update_app);
    }

    #[tokio::test]
    async fn sync_now_retries_an_account_waiting_out_a_backoff() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/epgp/imports"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let root = tempfile::tempdir().unwrap();
        let sv_dir = root.path().join("_forever_/WTF/Account/ACC/SavedVariables");
        std::fs::create_dir_all(&sv_dir).unwrap();
        let saved_variables = sv_dir.join("SideQuest.lua");
        std::fs::write(
            &saved_variables,
            "SideQuestDB = {\n    [\"lastExport\"] = \"SQX1:abc\",\n}\n",
        )
        .unwrap();

        let mut engine = test_engine(server.uri(), vec![root.path().to_path_buf()]);
        engine.backoff.insert(
            saved_variables,
            BackoffEntry {
                failures: 3,
                next_attempt_at: Utc::now() + chrono::Duration::minutes(5),
            },
        );

        engine.rescan_and_sync(false).await;
        assert_eq!(server.received_requests().await.unwrap().len(), 0, "auto sync waits");

        engine.rescan_and_sync(true).await;
        assert_eq!(server.received_requests().await.unwrap().len(), 1, "Sync now retries");
        assert!(engine.notices.iter().any(|n| n.level == NoticeLevel::Error));
        assert!(!engine.notices.iter().any(|n| n.text == NOTHING_NEW_TO_SYNC));
    }

    fn addon_zip(root: &str, version: &str) -> Vec<u8> {
        use zip::write::SimpleFileOptions;
        let toc = format!("## Interface: 16001\n## Version: {version}\n## Title: {root}\n");
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = SimpleFileOptions::default();
        writer.start_file(format!("{root}/{root}.toc"), options).unwrap();
        std::io::Write::write_all(&mut writer, toc.as_bytes()).unwrap();
        writer.finish().unwrap().into_inner()
    }

    /// A release whose asset zip and `SHA256SUMS.txt` are served by `server`, so
    /// [`addon_install::install_latest`]'s checksum verification passes.
    async fn mocked_release(
        server: &wiremock::MockServer,
        version: &str,
    ) -> release::GithubRelease {
        use sha2::{Digest, Sha256};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let zip = addon_zip("SideQuest", version);
        let mut hasher = Sha256::new();
        hasher.update(&zip);
        let digest = hex::encode(hasher.finalize());
        let zip_path = format!("/{version}/SideQuest.zip");
        let sums_path = format!("/{version}/SHA256SUMS.txt");
        Mock::given(method("GET"))
            .and(path(&zip_path))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(zip))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path(&sums_path))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(format!("{digest}  SideQuest.zip\n")),
            )
            .mount(server)
            .await;
        release::GithubRelease {
            tag: format!("v{version}"),
            version: version.to_owned(),
            name: format!("v{version}"),
            body: String::new(),
            html_url: format!("https://github.com/SideQuest-Guild/addon/releases/tag/v{version}"),
            published_at: None,
            assets: vec![
                release::Asset {
                    name: "SideQuest.zip".into(),
                    url: format!("{}{zip_path}", server.uri()),
                    size: 0,
                },
                release::Asset {
                    name: "SHA256SUMS.txt".into(),
                    url: format!("{}{sums_path}", server.uri()),
                    size: 0,
                },
            ],
        }
    }

    #[test]
    fn select_addon_install_picks_version_and_sets_or_clears_the_pin() {
        let releases: Vec<release::GithubRelease> = ["0.3.0", "0.2.0", "0.1.0"]
            .iter()
            .map(|v| release::GithubRelease {
                tag: format!("v{v}"),
                version: (*v).to_owned(),
                name: String::new(),
                body: String::new(),
                html_url: String::new(),
                published_at: None,
                assets: Vec::new(),
            })
            .collect();

        let (release, pin) = select_addon_install(&releases, None).unwrap();
        assert_eq!(release.version, "0.3.0", "no version requested installs the latest");
        assert_eq!(pin, None, "installing the latest clears any pin");

        let (release, pin) = select_addon_install(&releases, Some("0.2.0")).unwrap();
        assert_eq!(release.version, "0.2.0");
        assert_eq!(pin, Some("0.2.0".to_owned()), "an older version pins itself");

        let (release, pin) = select_addon_install(&releases, Some("0.3.0")).unwrap();
        assert_eq!(release.version, "0.3.0");
        assert_eq!(pin, None, "re-requesting the latest by its own version also clears the pin");

        assert!(select_addon_install(&releases, Some("9.9.9")).is_none(), "unknown version");
        assert!(select_addon_install(&[], None).is_none(), "nothing to install from");
    }

    #[tokio::test]
    async fn installing_a_specific_version_installs_that_releases_zip() {
        let server = wiremock::MockServer::start().await;
        let older = mocked_release(&server, "0.2.0").await;

        let mut engine = test_engine("http://127.0.0.1:9".to_owned(), Vec::new());
        let addons_dir = tempfile::tempdir().unwrap();
        engine.install_addon(&older, addons_dir.path()).await;

        let toc = addons_dir.path().join("Interface/AddOns/SideQuest/SideQuest.toc");
        let text = std::fs::read_to_string(&toc).unwrap();
        assert!(text.contains("0.2.0"), "installed the requested release's zip, not the latest");
        assert!(
            engine
                .history
                .iter()
                .any(|h| h.outcome == Outcome::Success && h.summary == "Installed addon 0.2.0"),
            "{:?}",
            engine.history
        );
    }

    #[tokio::test]
    async fn auto_install_outdated_addons_skips_while_pinned() {
        let server = wiremock::MockServer::start().await;
        let latest = mocked_release(&server, "0.2.0").await;

        let root = tempfile::tempdir().unwrap();
        let addon_dir = root.path().join("_forever_/Interface/AddOns/SideQuest");
        std::fs::create_dir_all(&addon_dir).unwrap();
        std::fs::write(
            addon_dir.join("SideQuest.toc"),
            "## Interface: 110000\n## Version: 0.1.0\n## Title: SideQuest\n",
        )
        .unwrap();

        let mut engine =
            test_engine("http://127.0.0.1:9".to_owned(), vec![root.path().to_path_buf()]);
        engine.discover_installs();
        engine.last_addon_releases = vec![latest];
        engine.settings.addon_pinned_version = Some("0.1.0".to_owned());

        engine.auto_install_outdated_addons().await;

        let toc_text = std::fs::read_to_string(addon_dir.join("SideQuest.toc")).unwrap();
        assert!(toc_text.contains("0.1.0"), "pinned install must not be touched by auto-update");
        assert!(engine.history.is_empty(), "no install should have been attempted");

        engine.settings.addon_pinned_version = None;
        engine.auto_install_outdated_addons().await;
        let toc_text = std::fs::read_to_string(addon_dir.join("SideQuest.toc")).unwrap();
        assert!(toc_text.contains("0.2.0"), "unpinning lets auto-update resume");
    }

    #[tokio::test]
    async fn guild_data_poll_lands_in_snapshot() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/epgp/standings"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "rows": [
                    {"name": "Officer", "class": "warrior", "characters": [], "ep": 10.0,
                        "gp": 5.0, "pr": 2.0, "trial": false}
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/events/"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/guild/roster"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"members": []})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/guild/news"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"items": []})),
            )
            .mount(&server)
            .await;

        let mut engine = test_engine(server.uri(), Vec::new());
        engine.poll_guild_data().await;

        let standings = engine.guild.standings.clone().expect("standings must be populated");
        assert_eq!(standings.top.len(), 1);
        assert_eq!(standings.top[0].name, "Officer");
        assert_eq!(standings.your_rank, Some(1), "the signed-in display name matches the one row");
        assert!(engine.guild.fetched_at.is_some());

        // The same data reaches the UI's Snapshot, not only the engine's own field.
        let snapshot = match engine.state.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        assert!(snapshot.guild.standings.is_some(), "poll results must land in Snapshot");
        assert_eq!(snapshot.guild.standings.unwrap().top.len(), 1);
    }

    #[tokio::test]
    async fn guild_data_poll_tolerates_404_from_an_older_site_without_a_notice() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        for route in ["/api/epgp/standings", "/api/events/", "/api/guild/roster", "/api/guild/news"]
        {
            Mock::given(method("GET"))
                .and(path(route))
                .respond_with(ResponseTemplate::new(404))
                .mount(&server)
                .await;
        }

        let mut engine = test_engine(server.uri(), Vec::new());
        engine.poll_guild_data().await;

        assert!(engine.guild.standings.is_none());
        assert!(engine.guild.site_events.is_empty());
        assert!(engine.guild.drive.is_none());
        assert!(engine.guild.roster.is_empty());
        assert!(engine.guild.news.is_empty());
        assert!(
            engine.guild.fetched_at.is_some(),
            "a tolerated 404 still counts as a completed poll"
        );
        assert!(
            engine.notices.is_empty(),
            "a 404 from an older site must not raise a notice: {:?}",
            engine.notices
        );
    }

    #[tokio::test]
    async fn refresh_private_apps_lands_this_platforms_asset_in_snapshot() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/private-apps"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"slug": "example-app", "name": "Example App", "summary": "A members-only tool."}
            ])))
            .mount(&server)
            .await;
        // One asset for every platform the companion ships, so this test passes no matter which
        // platform runs it.
        Mock::given(method("GET"))
            .and(path("/api/private-apps/example-app/release"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "tag": "v1.2.0",
                "version": "1.2.0",
                "published_at": null,
                "notes": "- First release",
                "assets": [
                    {"name": "example-app-addon-0.2.0.zip", "size": 2, "sha256": "d"},
                    {"name": "example-app-1.2.0-windows-x86_64-setup.exe", "size": 1, "sha256": "a"},
                    {"name": "example-app-1.2.0-macos-universal.zip", "size": 1, "sha256": "b"},
                    {"name": "example-app-1.2.0-linux-x86_64.tar.gz", "size": 1, "sha256": "c"}
                ]
            })))
            .mount(&server)
            .await;

        let mut engine = test_engine(server.uri(), Vec::new());
        engine.refresh_private_apps().await;

        assert_eq!(engine.private_apps.len(), 1);
        let app = &engine.private_apps[0];
        assert_eq!(app.slug, "example-app");
        assert_eq!(app.name, "Example App");
        let PrivateAppRelease::Known { version, asset, addon, .. } = &app.release else {
            panic!("expected a known release, got {:?}", app.release);
        };
        assert_eq!(version, "1.2.0");
        assert_eq!(addon.as_ref().unwrap().name, "example-app-addon-0.2.0.zip");
        assert!(asset.is_some(), "this platform always has a build in the mocked assets");
        assert!(matches!(app.download, PrivateAppDownload::Idle));

        let snapshot = match engine.state.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        assert_eq!(snapshot.private_apps.len(), 1, "the refresh must land in Snapshot too");
    }

    #[tokio::test]
    async fn private_addon_installs_only_into_the_selected_detected_forever_folder() {
        use sha2::{Digest, Sha256};
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let root = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let target = second.path().join("_forever_");
        let other = root.path().join("_forever_");
        let retail = root.path().join("_retail_");
        for folder in [&target, &other, &retail] {
            std::fs::create_dir(folder).unwrap();
        }
        let mut engine = test_engine(server.uri(), vec![root.path().into(), second.path().into()]);
        let zip = addon_zip("Example", "0.2.0");
        let asset = PrivateAppAsset {
            name: "example-addon-0.2.0.zip".into(),
            size: zip.len() as u64,
            sha256: hex::encode(Sha256::digest(&zip)),
        };
        Mock::given(method("GET"))
            .and(path("/api/private-apps/example/release/assets/example-addon-0.2.0.zip"))
            .and(header("authorization", "Bearer sqs_test"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(zip))
            .expect(1)
            .mount(&server)
            .await;
        engine.private_apps.push(PrivateApp {
            slug: "example".into(),
            name: "Example".into(),
            summary: String::new(),
            release: PrivateAppRelease::Known {
                version: "0.3.0".into(),
                notes: String::new(),
                published_at: None,
                asset: None,
                addon: Some(asset),
            },
            download: PrivateAppDownload::Idle,
        });
        engine.discover_installs();
        let install = |dir: &Path, slug: &str| AddonInstall {
            flavor: dir.into(),
            package: AddonPackage::Private(slug.into()),
        };
        engine.start_extra(install(&retail, "example"));
        engine.start_extra(install(&target, "unauthorized"));
        assert!(engine.extra_jobs.is_empty());
        engine.handle_command(Command::InstallExtra(install(&target, "example"))).await;
        engine.start_extra(install(&other, "example"));
        let result = engine.extra_jobs.join_next().await.unwrap().unwrap();
        engine.finish_extra(result);
        assert!(target.join("Interface/AddOns/Example/Example.toc").is_file());
        assert!(!other.join("Interface/AddOns/Example").exists());
        assert!(!retail.join("Interface/AddOns/Example").exists());
        let snapshot = engine.state.read().unwrap();
        let flavor =
            snapshot.installs.iter().flat_map(|i| &i.flavors).find(|f| f.path == target).unwrap();
        assert_eq!(flavor.extra_versions["example"], "0.2.0");
        assert!(snapshot.installing.is_none());
    }

    #[tokio::test]
    async fn private_apps_retry_recovers_for_a_member_and_drops_revoked_access() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let mut engine = test_engine(server.uri(), Vec::new());
        let AccountState::SignedIn(member) = &mut engine.account else { unreachable!() };
        member.is_officer = false;
        let catalog = || {
            Mock::given(method("GET"))
                .and(path("/api/private-apps"))
                .and(header("Authorization", "Bearer sqs_test"))
        };
        let state = engine.state.clone();
        let outage =
            catalog().respond_with(ResponseTemplate::new(503)).mount_as_scoped(&server).await;
        engine.refresh_private_apps().await;
        assert!(matches!(
            &state.read().unwrap().private_apps_status,
            PrivateAppsStatus::Failed(message) if message.contains("503")
        ));
        drop(outage);

        let grant = catalog()
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"slug": "example", "name": "Example", "summary": "Member tool"}
            ])))
            .mount_as_scoped(&server)
            .await;
        engine.handle_command(Command::RefreshPrivateApps).await;
        {
            let view = state.read().unwrap();
            assert_eq!(view.private_apps_status, PrivateAppsStatus::Ready);
            assert_eq!(view.private_apps[0].name, "Example");
            // A missing release must not hide the authorized app.
            assert!(matches!(view.private_apps[0].release, PrivateAppRelease::Failed(_)));
        }
        drop(grant);

        let denied =
            catalog().respond_with(ResponseTemplate::new(403)).mount_as_scoped(&server).await;
        engine.refresh_private_apps().await;
        assert!(state.read().unwrap().private_apps.is_empty());
        assert!(matches!(state.read().unwrap().private_apps_status, PrivateAppsStatus::Failed(_)));
        drop(denied);

        catalog()
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        engine.handle_command(Command::RefreshPrivateApps).await;
        let view = state.read().unwrap();
        assert_eq!(view.private_apps_status, PrivateAppsStatus::Ready);
        assert!(view.private_apps.is_empty());
    }

    #[tokio::test]
    async fn refresh_private_apps_tolerates_404_from_an_older_site() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/private-apps"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let mut engine = test_engine(server.uri(), Vec::new());
        engine.refresh_private_apps().await;

        assert!(engine.private_apps.is_empty());
        assert!(
            engine.notices.is_empty(),
            "a 404 from an older site must not raise a notice: {:?}",
            engine.notices
        );
    }
}
