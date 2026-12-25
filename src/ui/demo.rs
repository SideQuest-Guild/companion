//! Fake [`Snapshot`] for `--demo`, so every page can be previewed and screenshotted before the
//! engine (CoreSync/CoreUpdates) is wired up. Keep this: it stays useful after launch too.

use std::path::PathBuf;

use chrono::{DateTime, Duration, Utc};

use crate::state::*;

/// Which demo snapshot to show, selected by CLI flag (`--demo`, `--demo-member`, `--demo-gate`,
/// `--demo-login`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DemoMode {
    /// `--demo`: a signed-in officer.
    Officer,
    /// `--demo-member`: a signed-in member (no sync token message differs; otherwise the same pages as an
    /// officer, since every signed-in member now syncs and sees sync status).
    Member,
    /// `--demo-gate`: signed out, the gate's default state.
    Gate,
    /// `--demo-login`: the gate mid browser sign-in, waiting on the website.
    Login,
}

impl DemoMode {
    pub fn from_flags(args: &[String]) -> Option<Self> {
        if args.iter().any(|a| a == "--demo-login") {
            Some(Self::Login)
        } else if args.iter().any(|a| a == "--demo-member") {
            Some(Self::Member)
        } else if args.iter().any(|a| a == "--demo-gate") {
            Some(Self::Gate)
        } else if args.iter().any(|a| a == "--demo") {
            Some(Self::Officer)
        } else {
            None
        }
    }

    pub fn snapshot(self) -> Snapshot {
        match self {
            DemoMode::Officer => snapshot(),
            DemoMode::Member => snapshot_member(),
            DemoMode::Gate => snapshot_gate(),
            DemoMode::Login => snapshot_login_waiting(),
        }
    }
}

pub fn snapshot() -> Snapshot {
    let now = Utc::now();

    let pending = PendingCounts {
        sessions: 2,
        encounters: 6,
        loot: 14,
        awards: 31,
        roster: true,
        professions: 3,
        signups: 5,
        bank: 0,
        announcements: 1,
        recruits: 0,
        member_notes: 2,
    };

    let accounts = vec![
        Account {
            name: "DEMOACCOUNT".into(),
            saved_variables: PathBuf::from(
                "/Applications/World of Warcraft/_forever_/WTF/Account/DEMOACCOUNT/SavedVariables/SideQuest.lua",
            ),
            enabled: true,
            modified: Some(now - Duration::minutes(12)),
            pending: Some(pending.clone()),
            export_hash: Some("9f3a2b1c".into()),
            export_uploaded: false,
            read_problem: None,
        },
        Account {
            name: "ALTACCOUNT".into(),
            saved_variables: PathBuf::from(
                "/Applications/World of Warcraft/_forever_/WTF/Account/ALTACCOUNT/SavedVariables/SideQuest.lua",
            ),
            enabled: true,
            modified: Some(now - Duration::days(1)),
            pending: Some(PendingCounts::default()),
            export_hash: Some("1a2b3c4d".into()),
            export_uploaded: true,
            read_problem: None,
        },
    ];

    let installs = vec![WowInstall {
        root: PathBuf::from("/Applications/World of Warcraft"),
        source: InstallSource::Detected,
        flavors: vec![Flavor {
            dir_name: "_forever_".into(),
            path: PathBuf::from("/Applications/World of Warcraft/_forever_"),
            addon: InstalledAddon::Installed {
                version: "0.2.0".into(),
                path: PathBuf::from(
                    "/Applications/World of Warcraft/_forever_/Interface/AddOns/SideQuest",
                ),
            },
            accounts,
            extra_versions: Default::default(),
            inbox_staged_at: Some(now - Duration::minutes(8)),
        }],
    }];

    let history = vec![
        HistoryEntry {
            at: now - Duration::minutes(12),
            kind: HistoryKind::Upload,
            outcome: Outcome::Success,
            subject: "_forever_ \u{b7} DEMOACCOUNT".into(),
            summary: "2 sessions, 14 loot, 31 awards".into(),
            detail: Some(
                "recorder: Demo1\nsessions: 2 new\nencounters: 6 new\nloot: 14 new\nawards: 31 new\nunlinked_characters: []"
                    .into(),
            ),
        },
        HistoryEntry {
            at: now - Duration::hours(1),
            kind: HistoryKind::ImportStaged,
            outcome: Outcome::Success,
            subject: "_forever_ \u{b7} ALTACCOUNT".into(),
            summary: "standings staged for next login".into(),
            detail: None,
        },
        HistoryEntry {
            at: now - Duration::hours(3),
            kind: HistoryKind::AddonInstalled,
            outcome: Outcome::Success,
            subject: "addon v0.2.0".into(),
            summary: "installed into _forever_".into(),
            detail: None,
        },
        HistoryEntry {
            at: now - Duration::days(1),
            kind: HistoryKind::Upload,
            outcome: Outcome::Failed,
            subject: "_forever_ \u{b7} DEMOACCOUNT".into(),
            summary: "401 Unauthorized".into(),
            detail: Some("the sync token was rejected by sidequest-guild.com".into()),
        },
        HistoryEntry {
            at: now - Duration::days(2),
            kind: HistoryKind::AppUpdated,
            outcome: Outcome::Success,
            subject: "companion v0.1.0".into(),
            summary: "updated from v0.0.9".into(),
            detail: None,
        },
    ];

    let events = EventsState {
        upcoming: vec![
            UpcomingEvent {
                id: "evt-1".into(),
                title: "Hyjal Summit".into(),
                kind: "raid".into(),
                starts_at: now + Duration::hours(6),
                ends_at: Some(now + Duration::hours(9)),
                location: "Hyjal Summit".into(),
                my_status: Some("signed".into()),
                cancelled: false,
                url: "https://sidequest-guild.com/events/evt-1".into(),
            },
            UpcomingEvent {
                id: "evt-2".into(),
                title: "Movie Night".into(),
                kind: "social".into(),
                starts_at: now + Duration::days(2),
                ends_at: None,
                location: "Guild Discord".into(),
                my_status: Some("tentative".into()),
                cancelled: false,
                url: "https://sidequest-guild.com/events/evt-2".into(),
            },
            UpcomingEvent {
                id: "evt-3".into(),
                title: "Doom Lord Kazzak".into(),
                kind: "world_boss".into(),
                starts_at: now + Duration::days(5),
                ends_at: None,
                location: "Hellfire Peninsula".into(),
                my_status: None,
                cancelled: false,
                url: "https://sidequest-guild.com/events/evt-3".into(),
            },
        ],
        fetched_at: Some(now - Duration::minutes(5)),
        error: None,
    };

    let addon_release = ReleaseCheck::Known {
        latest: Release {
            version: "0.3.0".into(),
            tag: "v0.3.0".into(),
            published_at: Some(now - Duration::days(3)),
            notes: "- Adds profession tracking\n- Fixes loot history export for Vanilla realms"
                .into(),
            html_url: "https://github.com/SideQuest-Guild/addon/releases/tag/v0.3.0".into(),
        },
        checked_at: now - Duration::minutes(5),
    };
    // Newest first, as `release::list` returns them; the version picker's dropdown shows these.
    let addon_releases = vec![
        Release {
            version: "0.3.0".into(),
            tag: "v0.3.0".into(),
            published_at: Some(now - Duration::days(3)),
            notes: "- Adds profession tracking\n- Fixes loot history export for Vanilla realms"
                .into(),
            html_url: "https://github.com/SideQuest-Guild/addon/releases/tag/v0.3.0".into(),
        },
        Release {
            version: "0.2.0".into(),
            tag: "v0.2.0".into(),
            published_at: Some(now - Duration::days(20)),
            notes: "- Loot council standings panel".into(),
            html_url: "https://github.com/SideQuest-Guild/addon/releases/tag/v0.2.0".into(),
        },
        Release {
            version: "0.1.0".into(),
            tag: "v0.1.0".into(),
            published_at: Some(now - Duration::days(45)),
            notes: "- First public release".into(),
            html_url: "https://github.com/SideQuest-Guild/addon/releases/tag/v0.1.0".into(),
        },
    ];

    let guild = guild_data(now);
    let private_apps = vec![
        PrivateApp {
            slug: "example-app".into(),
            name: "Example App".into(),
            summary: "A members-only companion tool.".into(),
            release: PrivateAppRelease::Known {
                version: "1.2.0".into(),
                notes: "- Faster startup\n- Fixed a crash on sign-in".into(),
                published_at: Some(now - Duration::days(3)),
                addon: Some(PrivateAppAsset {
                    name: "example-app-addon-1.1.0.zip".into(),
                    size: 200_000,
                    sha256: "0".repeat(64),
                }),
                asset: Some(PrivateAppAsset {
                    name: "example-app-1.2.0-macos-universal.zip".into(),
                    size: 18_400_000,
                    sha256: "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
                        .into(),
                }),
            },
            download: PrivateAppDownload::Idle,
        },
        PrivateApp {
            slug: "example-tracker".into(),
            name: "Example Tracker".into(),
            summary: "Tracks something else members-only.".into(),
            release: PrivateAppRelease::Known {
                version: "0.4.1".into(),
                notes: "- Initial public release".into(),
                published_at: Some(now - Duration::days(30)),
                addon: None,
                asset: None,
            },
            download: PrivateAppDownload::Idle,
        },
    ];

    Snapshot {
        settings: Settings::default(),
        token: TokenState::Present { masked: "sqs_\u{2026}a1B2".into() },
        calendar_linked: true,
        login: LoginState::Idle,
        account: AccountState::SignedIn(Member {
            display_name: "Kaelthorne".into(),
            avatar_url: None,
            is_officer: true,
        }),
        connection: ConnectionState::Ok,
        sync: SyncStatus {
            phase: SyncPhase::Watching,
            last_success: Some(now - Duration::minutes(12)),
            last_attempt: Some(now - Duration::minutes(12)),
        },
        installs,
        history,
        addon_release,
        addon_releases,
        installing: None,
        app_update: AppUpdate::UpToDate { checked_at: now - Duration::hours(1) },
        events,
        guild,
        wow_running: false,
        notices: Vec::new(),
        app_version: "0.1.0-demo".into(),
        combat_log: CombatLogStatus::Watching { log_file: "WoWCombatLog-121126_201500.txt".into() },
        pulls: vec![
            PullUpload {
                id: "demo2".into(),
                success: false,
                encounter_name: "Ancient of Decay".into(),
                boss_hp_pct_end: Some(421),
                attempt: Some(7),
                uploaded_at: now - Duration::minutes(6),
                url: "https://sidequest-guild.com/pulls/pull/?id=demo2".into(),
                review_status: PullReviewState::Done,
            },
            PullUpload {
                id: "demo1".into(),
                success: false,
                encounter_name: "Ancient of Decay".into(),
                boss_hp_pct_end: Some(580),
                attempt: Some(6),
                uploaded_at: now - Duration::minutes(19),
                url: "https://sidequest-guild.com/pulls/pull/?id=demo1".into(),
                review_status: PullReviewState::Pending,
            },
        ],
        private_apps,
        private_apps_status: PrivateAppsStatus::Ready,
    }
}

/// Sample live guild data (standings, site events, a running recruitment drive, roster, news) so the
/// Standings, Events and Guild pages have something to show in `--demo`.
fn guild_data(now: DateTime<Utc>) -> GuildData {
    let top = vec![
        StandingsRow {
            name: "Kaelthorne".into(),
            class: Some("warrior".into()),
            ep: 420.0,
            gp: 180.0,
            pr: 2.33,
            trial: false,
        },
        StandingsRow {
            name: "Brightwillow".into(),
            class: Some("priest".into()),
            ep: 310.0,
            gp: 150.0,
            pr: 2.07,
            trial: false,
        },
        StandingsRow {
            name: "Moonfall".into(),
            class: Some("druid".into()),
            ep: 290.0,
            gp: 200.0,
            pr: 1.45,
            trial: true,
        },
    ];
    let you = top.first().cloned();

    GuildData {
        standings: Some(Standings { top, you, your_rank: Some(1) }),
        site_events: vec![
            SiteEvent {
                id: "evt-1".into(),
                kind: "raid".into(),
                title: "Hyjal Summit".into(),
                starts_at: now + Duration::hours(6),
                ends_at: Some(now + Duration::hours(9)),
                status: "scheduled".into(),
                going: 18,
                maybe: 2,
                my_answer: Some("signed".into()),
            },
            SiteEvent {
                id: "evt-4".into(),
                kind: "recruitment".into(),
                title: "Autumn Recruitment Drive".into(),
                starts_at: now - Duration::days(3),
                ends_at: Some(now + Duration::days(12)),
                status: "scheduled".into(),
                going: 0,
                maybe: 0,
                my_answer: None,
            },
        ],
        drive: Some(Drive {
            event_id: "evt-4".into(),
            title: "Autumn Recruitment Drive".into(),
            leaders: vec![
                DriveLeader {
                    inviter: "Kaelthorne".into(),
                    invited: 5,
                    potential: 1,
                    qualified: 3,
                },
                DriveLeader {
                    inviter: "Brightwillow".into(),
                    invited: 2,
                    potential: 0,
                    qualified: 2,
                },
            ],
            your_recruits: vec![
                DriveRecruitRow {
                    recruit: "Newbie".into(),
                    status: "qualified".into(),
                    qualifies_at: None,
                    reason: None,
                },
                DriveRecruitRow {
                    recruit: "Freshface".into(),
                    status: "counting".into(),
                    qualifies_at: Some(now + Duration::days(3)),
                    reason: None,
                },
                DriveRecruitRow {
                    recruit: "Latejoiner".into(),
                    status: "invited".into(),
                    qualifies_at: None,
                    reason: None,
                },
                DriveRecruitRow {
                    recruit: "Dropout".into(),
                    status: "disqualified".into(),
                    qualifies_at: None,
                    reason: Some("left".into()),
                },
            ],
        }),
        roster: vec![
            RosterMember {
                name: "Kaelthorne".into(),
                rank: Some("Officer".into()),
                characters: vec![
                    RosterCharacter {
                        name: "Kaelthorne".into(),
                        class: Some("warrior".into()),
                        level: 80,
                        last_seen_at: Some(now - Duration::minutes(5)),
                    },
                    RosterCharacter {
                        name: "Kaelalt".into(),
                        class: Some("mage".into()),
                        level: 80,
                        last_seen_at: Some(now - Duration::days(2)),
                    },
                ],
            },
            RosterMember {
                name: "Brightwillow".into(),
                rank: Some("Member".into()),
                characters: vec![RosterCharacter {
                    name: "Brightwillow".into(),
                    class: Some("priest".into()),
                    level: 80,
                    last_seen_at: None,
                }],
            },
        ],
        news: vec![
            NewsItem {
                id: "news-1".into(),
                at: now - Duration::hours(2),
                text: "The guild defeated Ragnaros.".into(),
            },
            NewsItem {
                id: "news-2".into(),
                at: now - Duration::days(1),
                text: "Brightwillow joined the guild.".into(),
            },
        ],
        fetched_at: Some(now - Duration::minutes(2)),
    }
}

/// A variant of [`snapshot`] for previewing the browser sign-in flow's `Waiting` state: no token
/// saved yet, the app is waiting on the user to approve the code on the website.
pub fn snapshot_login_waiting() -> Snapshot {
    let now = Utc::now();
    Snapshot {
        token: TokenState::Missing,
        account: AccountState::SignedOut,
        connection: ConnectionState::Unknown,
        login: LoginState::Waiting {
            user_code: "WXYZ-1234".into(),
            verification_uri_complete: "https://sidequest-guild.com/authorize?user_code=WXYZ-1234"
                .into(),
            expires_at: now + Duration::minutes(8),
        },
        ..snapshot()
    }
}

/// A variant of [`snapshot`] previewing a member (not an officer). Every signed-in member now syncs and
/// sees sync status, so this mostly differs in copy; some officer-only controls (staging, addon-release
/// version picker) still hide for a member.
pub fn snapshot_member() -> Snapshot {
    Snapshot {
        account: AccountState::SignedIn(Member {
            display_name: "Brightwillow".into(),
            avatar_url: None,
            is_officer: false,
        }),
        token: TokenState::Present { masked: "sqs_\u{2026}c3D4".into() },
        ..snapshot()
    }
}

/// A variant of [`snapshot`] previewing the gate (`AccountState::SignedOut`), the only screen
/// reachable before sign-in.
pub fn snapshot_gate() -> Snapshot {
    Snapshot {
        account: AccountState::SignedOut,
        token: TokenState::Missing,
        login: LoginState::Idle,
        ..snapshot()
    }
}
