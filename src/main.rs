// No console window next to the program on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod api;
mod auth;
mod backend;
mod config;
mod engine;
#[cfg(any(test, feature = "demo"))]
mod fake;
mod model;
mod plan;
mod queue;
mod store;
#[cfg(test)]
mod tests;
mod ui;

use anyhow::Result;
use backend::{Backend, Emit, Endpoints};
use config::{Paths, Settings};
use eframe::egui;
use std::sync::{Arc, mpsc};

fn main() -> eframe::Result {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("groove=info,warn")).init();
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png")).expect("bundled icon");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Groove")
            .with_app_id("groove")
            .with_icon(icon)
            .with_inner_size([1180.0, 760.0])
            .with_min_inner_size([900.0, 560.0]),
        ..Default::default()
    };
    eframe::run_native("Groove", options, Box::new(|cc| Ok(Box::new(start(&cc.egui_ctx)?))))
}

fn start(ctx: &egui::Context) -> Result<ui::App> {
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let _inside = runtime.enter();
    let demo = std::env::args().any(|a| a == "--demo");
    let (paths, ends) = if demo { runtime.block_on(demo_setup())? } else { (Paths::find()?, Endpoints::default()) };
    let mut settings: Settings = config::read_json(&paths.settings()).unwrap_or_default();
    if settings.device_id.is_empty() {
        settings.device_id = librespot_core::SessionConfig::default().device_id;
        config::write_json(&paths.settings(), &settings)?;
    }
    let (tx, rx) = mpsc::channel();
    let repaint = ctx.clone();
    let emit: Emit = Arc::new(move |e| {
        let _ = tx.send(e);
        repaint.request_repaint();
    });
    let backend = Backend::start(paths, settings.clone(), ends, emit)?;
    drop(_inside);
    Ok(ui::App::new(ctx, runtime, backend, rx, settings))
}

#[cfg(feature = "demo")]
async fn demo_setup() -> Result<(Paths, Endpoints)> {
    let root = std::env::temp_dir().join(format!("groove-demo-{}", std::process::id()));
    let paths = Paths::under(&root);
    paths.create()?;
    let world = fake::World::demo();
    fake::invent_history(&store::Store::open(&paths.database())?, &world)?;
    let mut world = world;
    if std::env::args().any(|a| a == "--refuse") {
        world.faults.push_back((403, None));
    }
    let (base, _) = fake::serve(world).await;
    let expires_at = chrono::Utc::now().timestamp() + 86_400;
    let token = auth::Token { access: "demo".into(), refresh: "demo".into(), expires_at };
    // `--demo --login` starts before the login.
    if !std::env::args().any(|a| a == "--login") {
        config::write_json(&paths.token(), &token)?;
    }
    config::write_json(&paths.settings(), &Settings { client_id: "0".repeat(32), ..Default::default() })?;
    Ok((paths, Endpoints { api: format!("{base}/v1"), accounts: base, silent: true, browser: fake::browser }))
}

#[cfg(not(feature = "demo"))]
async fn demo_setup() -> Result<(Paths, Endpoints)> {
    anyhow::bail!("Dieses Programm wurde ohne Demo gebaut: cargo run --features demo -- --demo")
}
