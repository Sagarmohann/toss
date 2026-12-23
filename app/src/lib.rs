//! The window around toss-core.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use tauri::{AppHandle, Emitter, Manager, RunEvent, State, UserAttentionType, WebviewWindow, WindowEvent};
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;
use toss_core::{NEARBY, Options, Route, Stage, Toss, View};

type Reply<T = ()> = Result<T, String>;

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[tauri::command]
fn view(toss: State<Toss>) -> View {
    toss.view()
}

#[tauri::command]
fn send(toss: State<Toss>, to: String, paths: Vec<PathBuf>) -> Reply<u64> {
    toss.send(&to, paths).map_err(text)
}

/// Opens the system's own picker. On a Mac it takes files and folders alike.
#[tauri::command]
async fn choose(window: WebviewWindow, toss: State<'_, Toss>, to: String) -> Reply {
    let dialog = rfd::AsyncFileDialog::new().set_parent(&window);
    #[cfg(target_os = "macos")]
    let picked = dialog.pick_files_or_folders().await;
    #[cfg(not(target_os = "macos"))]
    let picked = dialog.pick_files().await;
    let Some(picked) = picked else { return Ok(()) };
    let paths = picked.iter().map(|f| f.path().to_path_buf()).collect();
    toss.send(&to, paths).map(|_| ()).map_err(text)
}

#[tauri::command]
fn answer(toss: State<Toss>, offer: u64, yes: bool, always: bool) {
    toss.answer(offer, yes, always)
}

#[tauri::command]
fn cancel(toss: State<Toss>, job: u64) {
    toss.cancel(job)
}

#[tauri::command]
fn copy_invite(app: AppHandle, toss: State<Toss>) -> Reply {
    app.clipboard().write_text(toss.invite()).map_err(text)
}

#[tauri::command]
fn add(toss: State<Toss>, link: String) -> Reply<String> {
    toss.add(&link).map_err(text)
}

#[tauri::command]
fn confirm(toss: State<Toss>, person: String, right: bool) {
    toss.confirm(&person, right)
}

#[tauri::command]
fn keep(toss: State<Toss>, person: String) {
    toss.keep(&person)
}

#[tauri::command]
fn remove(toss: State<Toss>, person: String) {
    toss.remove(&person)
}

#[tauri::command]
fn trust(toss: State<Toss>, person: String, trusted: bool) {
    toss.set_trusted(&person, trusted)
}

#[tauri::command]
fn rename(toss: State<Toss>, name: String) {
    toss.rename_me(&name)
}

#[tauri::command]
fn hide(toss: State<Toss>, hidden: bool) {
    toss.set_hidden(hidden)
}

#[tauri::command]
fn show(app: AppHandle, toss: State<Toss>, job: u64) -> Reply {
    let view = toss.view();
    let Some(done) = view.jobs.iter().find(|j| j.id == job) else { return Ok(()) };
    let here: Vec<_> = done.saved.iter().filter(|p| p.exists()).collect();
    if here.is_empty() {
        return Err("Those files have been moved since.".into());
    }
    app.opener().reveal_items_in_dir(here).map_err(text)
}

#[tauri::command]
fn look(window: WebviewWindow, value: String) -> Reply {
    let theme = match value.as_str() {
        "white" => Some(tauri::Theme::Light),
        "black" => Some(tauri::Theme::Dark),
        _ => None,
    };
    window.set_theme(theme).map_err(text)
}

/// What others see until the person picks a name of their own.
fn device_name() -> String {
    let run = |cmd: &str, args: &[&str]| {
        let out = std::process::Command::new(cmd).args(args).output().ok()?;
        let name = String::from_utf8(out.stdout).ok()?.trim().to_string();
        (!name.is_empty()).then_some(name)
    };
    let found = if cfg!(target_os = "macos") {
        run("/usr/sbin/scutil", &["--get", "ComputerName"])
    } else if cfg!(windows) {
        std::env::var("COMPUTERNAME").ok()
    } else {
        std::fs::read_to_string("/etc/hostname").ok()
    };
    found.unwrap_or_else(|| "My device".into())
}

fn front(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

/// Passes news to the window, and to the person when they are looking elsewhere.
async fn follow(app: AppHandle, toss: Toss) {
    let mut changes = toss.changes();
    let mut asked = 0;
    let mut told = std::collections::HashSet::new();
    let mut joined = std::collections::HashSet::new();
    let mut awake = None;
    loop {
        let view = toss.view();
        let _ = app.emit("view", &view);

        let away = app.get_webview_window("main").is_none_or(|w| !w.is_focused().unwrap_or(false));
        let notify = |title: String, body: String| {
            if away {
                let _ = app.notification().builder().title(title).body(body).show();
            }
        };
        for o in view.offers.iter().filter(|o| o.id > asked) {
            notify(format!("{} is sending you {}", o.name, o.title), "Open Toss to accept.".into());
            if let Some(w) = app.get_webview_window("main") {
                // Only people in the list may keep the Dock icon jumping.
                let how = if o.contact { UserAttentionType::Critical } else { UserAttentionType::Informational };
                let _ = w.show();
                let _ = w.request_user_attention(Some(how));
            }
        }
        for j in &view.joined {
            if joined.insert(j.id.clone()) {
                notify(format!("{} used your link", j.name), "Open Toss to add them.".into());
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.show();
                    let _ = w.request_user_attention(Some(UserAttentionType::Informational));
                }
            }
        }
        asked = view.offers.iter().map(|o| o.id).max().unwrap_or(asked).max(asked);
        for j in view.jobs.iter().filter(|j| j.stage == Stage::Done && j.size > 0) {
            if told.insert(j.id) {
                let who = view.people.iter().find(|p| p.id == j.peer).map_or("them", |p| &p.name);
                if j.sending {
                    notify(format!("Delivered to {who}"), j.title.clone());
                } else {
                    notify(format!("Received from {who}"), j.title.clone());
                }
            }
        }

        // The computer shouldn't fall asleep halfway through.
        let moving = view.jobs.iter().any(|j| j.stage == Stage::Moving);
        if moving && awake.is_none() {
            awake = keepawake::Builder::default().idle(true).reason("Sending files").app_name("Toss").create().ok();
        } else if !moving {
            awake = None;
        }

        tokio::time::sleep(Duration::from_millis(80)).await;
        if changes.changed().await.is_err() {
            return;
        }
    }
}

fn folder(var: &str, usual: Option<PathBuf>, last: &Path) -> PathBuf {
    std::env::var_os(var).map(PathBuf::from).or(usual).unwrap_or_else(|| last.into())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let mut builder = tauri::Builder::default();
    // A second copy would fight over the same key, so it brings the first one forward instead.
    if std::env::var_os("TOSS_HOME").is_none() {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _, _| front(app)));
    }
    builder
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .setup(|app| {
            let data = app.path().app_data_dir()?;
            let options = Options {
                home: folder("TOSS_HOME", Some(data.clone()), &data),
                downloads: folder("TOSS_DOWNLOADS", app.path().download_dir().ok(), &data),
                name: std::env::var("TOSS_NAME").unwrap_or_else(|_| device_name()),
                route: Route::Best,
                nearby: std::env::var("TOSS_NEARBY").unwrap_or_else(|_| NEARBY.into()),
            };
            // The window comes first. Starting can wait on a question from macOS, and must not leave it blank.
            let app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                match Toss::start(options).await {
                    Ok(toss) => {
                        app.manage(toss.clone());
                        follow(app, toss).await;
                    }
                    Err(e) => {
                        for _ in 0..20 {
                            let _ = app.emit("trouble", format!("Toss couldn't start. {e:#}"));
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                    }
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            // On a Mac closing the window leaves the app running, so files can still arrive.
            if let WindowEvent::CloseRequested { api, .. } = event
                && cfg!(target_os = "macos")
            {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            view, send, choose, answer, cancel, copy_invite, add, confirm, keep, remove, trust, rename, hide, show, look
        ])
        .build(tauri::generate_context!())
        .expect("Toss couldn't start")
        .run(|app, event| match event {
            #[cfg(target_os = "macos")]
            RunEvent::Reopen { .. } => front(app),
            RunEvent::Exit => {
                if let Some(toss) = app.try_state::<Toss>() {
                    tauri::async_runtime::block_on(toss.close());
                }
            }
            _ => {}
        });
}
