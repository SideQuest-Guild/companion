//! Members-only app downloads (the website's generic "private apps" feature): this page only shows what the
//! signed-in member's own access lists -- name, summary, latest version, and a Download button for this
//! platform's release asset once it's verified.

use gpui_kit::base::Disableable as _;
use gpui_kit::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit::{Div, IntoElement, ParentElement as _, Styled as _, div};

use crate::engine::EngineHandle;
use crate::state::{
    AddonPackage, Command, PrivateApp, PrivateAppDownload, PrivateAppRelease, PrivateAppsStatus,
    Snapshot,
};
use crate::ui::addon_widgets;
use crate::ui::theme::palette;
use crate::ui::widgets::chamber_with;

pub fn render(snapshot: &Snapshot, engine: &EngineHandle) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_4()
        .p_4()
        .child(catalog_status(snapshot, engine))
        .children(snapshot.private_apps.iter().map(|app| app_chamber(app, snapshot, engine)))
}

fn catalog_status(snapshot: &Snapshot, engine: &EngineHandle) -> Div {
    let (message, action, color) = match &snapshot.private_apps_status {
        PrivateAppsStatus::Checking => {
            ("Checking for member apps…".to_owned(), "Checking…", palette::mist2())
        }
        PrivateAppsStatus::Failed(err) => {
            (format!("Couldn’t load member apps. {err}"), "Retry", palette::warm_error())
        }
        PrivateAppsStatus::Ready if snapshot.private_apps.is_empty() => (
            "No apps are shared with your current Discord roles.".to_owned(),
            "Refresh",
            palette::mist2(),
        ),
        PrivateAppsStatus::Ready => {
            ("Apps shared with your Discord roles".to_owned(), "Refresh", palette::mist2())
        }
    };
    let engine = engine.clone();
    div()
        .flex()
        .items_center()
        .gap_3()
        .bg(palette::night2())
        .px_3()
        .py_2()
        .child(div().flex_1().text_sm().text_color(color).child(message))
        .child(
            Button::new("refresh-member-apps")
                .ghost()
                .small()
                .disabled(matches!(snapshot.private_apps_status, PrivateAppsStatus::Checking))
                .label(action)
                .on_click(move |_, _, _| engine.send(Command::RefreshPrivateApps)),
        )
}

/// Keep the installer and desktop download together for apps that also ship a WoW addon.
pub(super) fn addon_chambers<'a>(
    snapshot: &'a Snapshot,
    engine: &'a EngineHandle,
) -> impl Iterator<Item = Div> + 'a {
    let failure = matches!(snapshot.private_apps_status, PrivateAppsStatus::Failed(_))
        || snapshot.private_apps.iter().any(|a| matches!(a.release, PrivateAppRelease::Failed(_)));
    failure.then(|| catalog_status(snapshot, engine)).into_iter().chain(
        snapshot.private_apps.iter().filter_map(|app| match app.release {
            PrivateAppRelease::Known { addon: Some(_), .. } | PrivateAppRelease::Failed(_) => {
                Some(app_chamber(app, snapshot, engine))
            }
            _ => None,
        }),
    )
}

fn app_chamber(app: &PrivateApp, snapshot: &Snapshot, engine: &EngineHandle) -> Div {
    let mut body = div()
        .flex()
        .flex_col()
        .gap_3()
        .child(div().text_sm().text_color(palette::mist2()).child(app.summary.clone()));
    if let PrivateAppRelease::Known { addon: Some(_), .. } = &app.release {
        body = body.child(addon_widgets::game_installs(
            snapshot,
            engine,
            AddonPackage::Private(app.slug.clone()),
        ));
    }
    let desktop = div()
        .flex()
        .items_center()
        .gap_2()
        .child(div().text_sm().text_color(palette::ink()).child("Desktop app"))
        .child(version_tag(&app.release));
    chamber_with(app.name.clone(), body.child(desktop).child(download_area(app, engine)))
}

fn version_tag(release: &PrivateAppRelease) -> Div {
    match release {
        PrivateAppRelease::NotChecked | PrivateAppRelease::Checking => {
            div().text_xs().text_color(palette::mist2()).child("Checking\u{2026}")
        }
        PrivateAppRelease::Known { version, .. } => {
            div().text_xs().text_color(palette::mist2()).child(format!("v{version}"))
        }
        PrivateAppRelease::Failed(_) => {
            div().text_xs().text_color(palette::warm_error()).child("Unavailable")
        }
    }
}

fn download_area(app: &PrivateApp, engine: &EngineHandle) -> Div {
    match &app.release {
        PrivateAppRelease::NotChecked | PrivateAppRelease::Checking => {
            div().text_xs().text_color(palette::mist2()).child("Checking for a release\u{2026}")
        }
        PrivateAppRelease::Failed(err) => div()
            .text_xs()
            .text_color(palette::warm_error())
            .child(format!("Couldn't check for a release: {err}")),
        PrivateAppRelease::Known { asset: None, .. } => {
            div().text_xs().text_color(palette::mist2()).child("No build for this computer yet.")
        }
        PrivateAppRelease::Known { asset: Some(_), .. } => download_control(app, engine),
    }
}

fn download_control(app: &PrivateApp, engine: &EngineHandle) -> Div {
    let engine_click = engine.clone();
    let slug = app.slug.clone();
    let button = |label: &'static str, id_prefix: &str| {
        let engine = engine_click.clone();
        let slug = slug.clone();
        Button::new(format!("{id_prefix}-{}", app.slug)).primary().xsmall().label(label).on_click(
            move |_, _, _| engine.send(Command::DownloadPrivateApp { slug: slug.clone() }),
        )
    };
    match &app.download {
        PrivateAppDownload::Idle => div().flex().child(button("Download desktop app", "download")),
        PrivateAppDownload::Downloading { progress } => div()
            .text_xs()
            .text_color(palette::mist2())
            .child(format!("Downloading\u{2026} {:.0}%", progress * 100.0)),
        PrivateAppDownload::Done { path } => div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .text_color(palette::mist2())
                    .child(format!("Saved to {}", path.display())),
            )
            .child(div().flex().child(button("Download desktop app again", "redownload"))),
        PrivateAppDownload::Failed(err) => div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .text_color(palette::warm_error())
                    .child(format!("Download failed: {err}")),
            )
            .child(button("Try again", "retry-download")),
    }
}
