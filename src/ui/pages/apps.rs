//! Members-only app downloads (the website's generic "private apps" feature): this page only shows what the
//! signed-in member's own access lists -- name, summary, latest version, and a Download button for this
//! platform's release asset once it's verified.

use gpui_kit::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit::{Div, IntoElement, ParentElement as _, Styled as _, div};

use crate::engine::EngineHandle;
use crate::state::{Command, PrivateApp, PrivateAppDownload, PrivateAppRelease, Snapshot};
use crate::ui::theme::palette;
use crate::ui::widgets::{chamber_with, empty_state};

pub fn render(snapshot: &Snapshot, engine: &EngineHandle) -> impl IntoElement {
    let mut page = div().flex().flex_col().gap_4().p_4();
    if snapshot.private_apps.is_empty() {
        page =
            page.child(chamber_with("Apps", empty_state("No private apps available to you yet.")));
    } else {
        for app in &snapshot.private_apps {
            page = page.child(app_chamber(app, engine));
        }
    }
    page
}

fn app_chamber(app: &PrivateApp, engine: &EngineHandle) -> Div {
    let header = div()
        .flex()
        .items_center()
        .justify_between()
        .child(div().text_lg().text_color(palette::ink()).child(app.name.clone()))
        .child(version_tag(&app.release));
    let summary = div().text_sm().text_color(palette::mist2()).child(app.summary.clone());
    let body = div()
        .flex()
        .flex_col()
        .gap_2()
        .child(header)
        .child(summary)
        .child(download_area(app, engine));
    chamber_with(app.name.clone(), body)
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
        PrivateAppDownload::Idle => div().child(button("Download", "download")),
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
            .child(button("Download again", "redownload")),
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
