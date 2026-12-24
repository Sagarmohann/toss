//! What a Mac or a Windows computer does its own way.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::mpsc,
};

use tauri::{AppHandle, Builder, Manager, RunEvent, State, UserAttentionType, WebviewWindow, WindowEvent, Wry};
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;
use toss_core::{NEARBY, Options, Route, Stage, Toss, View, agents::Kind, door};

use crate::{Reply, follow, text, trouble};

/// Opens the system's own picker. On a Mac it takes files and folders alike, elsewhere one or the other.
#[tauri::command]
pub async fn choose(window: WebviewWindow, toss: State<'_, Toss>, to: String, folder: bool) -> Reply {
    let dialog = rfd::AsyncFileDialog::new().set_parent(&window);
    #[cfg(target_os = "macos")]
    let picked = {
        let _ = folder;
        dialog.pick_files_or_folders().await
    };
    #[cfg(not(target_os = "macos"))]
    let picked = if folder { dialog.pick_folders().await } else { dialog.pick_files().await };
    let Some(picked) = picked else { return Ok(()) };
    let paths = picked.iter().map(|f| f.path().to_path_buf()).collect();
    toss.send(&to, paths).map(|_| ()).map_err(text)
}

#[tauri::command]
pub fn copy_invite(app: AppHandle, toss: State<Toss>) -> Reply {
    app.clipboard().write_text(toss.invite()).map_err(text)
}

/// Text to paste to any agent, which then connects itself.
#[tauri::command]
pub fn copy_agent_setup(app: AppHandle) -> Reply {
    let toss = toss_core::cli::command_line().map_err(text)?;
    let words = format!(
        "Please add the MCP server \"toss\" to your settings, for all projects. It runs on this computer over standard input and output. Command: {} Argument: mcp",
        toss.display()
    );
    app.clipboard().write_text(words).map_err(text)
}

#[tauri::command]
pub fn show(app: AppHandle, toss: State<Toss>, job: u64) -> Reply {
    let view = toss.view();
    let Some(done) = view.jobs.iter().find(|j| j.id == job) else { return Ok(()) };
    let here: Vec<_> = done.saved.iter().filter(|p| p.exists()).collect();
    if here.is_empty() {
        return Err("Those files have been moved since.".into());
    }
    app.opener().reveal_items_in_dir(here).map_err(text)
}

#[tauri::command]
pub fn look(window: WebviewWindow, value: String) -> Reply {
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
        // Windows makes up names like DESKTOP-7QK2 that tell nobody anything.
        let computer = std::env::var("COMPUTERNAME").ok();
        let made_up = computer.as_ref().is_none_or(|c| c.starts_with("DESKTOP-") || c.starts_with("LAPTOP-"));
        std::env::var("USERNAME").ok().filter(|_| made_up).map(|u| format!("{u}'s PC")).or(computer)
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

/// Keeps the computer awake until the result is dropped. On Windows the request belongs to the thread that made
/// it, so it gets a thread of its own.
fn stay_awake() -> mpsc::Sender<()> {
    let (hold, released) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        let _awake = keepawake::Builder::default().idle(true).reason("Sending files").app_name("Toss").create();
        let _ = released.recv();
    });
    hold
}

/// Tells the person what happens while they are looking elsewhere.
#[derive(Default)]
struct News {
    asked: u64,
    told: HashSet<u64>,
    joined: HashSet<String>,
    wanted: HashSet<u64>,
    awake: Option<mpsc::Sender<()>>,
}

impl News {
    fn tell(&mut self, app: &AppHandle, toss: &Toss, view: &View) {
        let away = app.get_webview_window("main").is_none_or(|w| !w.is_focused().unwrap_or(false));
        let notify = |title: String, body: String| {
            if away {
                let _ = app.notification().builder().title(title).body(body).show();
            }
        };
        for o in view.offers.iter().filter(|o| o.id > self.asked) {
            notify(format!("{} is sending you {}", o.name, o.title), "Open Toss to accept.".into());
            if let Some(w) = app.get_webview_window("main") {
                // Only people in the list may keep the Dock icon jumping.
                let how = if o.contact { UserAttentionType::Critical } else { UserAttentionType::Informational };
                let _ = w.show();
                let _ = w.request_user_attention(Some(how));
            }
        }
        for j in &view.joined {
            if self.joined.insert(j.id.clone()) {
                notify(format!("{} used your link", j.name), "Open Toss to add them.".into());
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.show();
                    let _ = w.request_user_attention(Some(UserAttentionType::Informational));
                }
            }
        }
        for a in &view.asks {
            if self.wanted.insert(a.id) {
                match a.kind {
                    Kind::Use => notify("An AI agent wants to use Toss".into(), "Open Toss to say whether it may.".into()),
                    Kind::Send => notify(format!("Send {} to {}?", a.title, a.who), "An AI agent asks. Open Toss to say yes or no.".into()),
                }
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.show();
                    let _ = w.request_user_attention(Some(UserAttentionType::Informational));
                }
            }
        }
        self.asked = view.offers.iter().map(|o| o.id).max().unwrap_or(0).max(self.asked);
        for j in view.jobs.iter().filter(|j| j.stage == Stage::Done && j.size > 0) {
            if self.told.insert(j.id) {
                let who = view.people.iter().find(|p| p.id == j.peer).map_or("them", |p| &p.name);
                if j.sending {
                    notify(format!("Delivered to {who}"), j.title.clone());
                } else {
                    notify(format!("Received from {who}"), j.title.clone());
                }
            }
        }

        // The computer shouldn't fall asleep halfway through, nor while the line is down for a while.
        match toss.is_busy() {
            true if self.awake.is_none() => self.awake = Some(stay_awake()),
            false => self.awake = None,
            _ => {}
        }
    }
}

fn folder(var: &str, usual: Option<PathBuf>, last: &Path) -> PathBuf {
    std::env::var_os(var).map(PathBuf::from).or(usual).unwrap_or_else(|| last.into())
}

/// Windows has no Dock, so a closed window comes back through an icon next to the clock.
#[cfg(windows)]
fn tray(app: &tauri::App) -> tauri::Result<()> {
    use tauri::{
        menu::{Menu, MenuItem},
        tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    };
    let open = MenuItem::with_id(app, "open", "Open Toss", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Toss", true, None::<&str>)?;
    let mut tray = TrayIconBuilder::with_id("toss")
        .tooltip("Toss")
        .menu(&Menu::with_items(app, &[&open, &quit])?)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, e| match e.id.as_ref() {
            "open" => front(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, e| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                front(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    Ok(())
}

/// Said once, or people think the app is gone.
#[cfg(windows)]
fn still_here(app: &AppHandle) {
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| {
        let text = "Files can still arrive. To quit, right-click the Toss icon near the clock.";
        let _ = app.notification().builder().title("Toss is still running").body(text).show();
    });
}

fn start(app: &tauri::App) -> tauri::Result<()> {
    #[cfg(windows)]
    tray(app)?;
    let data = app.path().app_local_data_dir()?;
    let options = Options {
        home: folder("TOSS_HOME", Some(data.clone()), &data),
        downloads: folder("TOSS_DOWNLOADS", app.path().download_dir().ok(), &data),
        name: std::env::var("TOSS_NAME").unwrap_or_else(|_| device_name()),
        route: Route::Best,
        nearby: std::env::var("TOSS_NEARBY").unwrap_or_else(|_| NEARBY.into()),
        asks: true,
    };
    // The window comes first. Starting can wait on a question from macOS, and must not leave it blank.
    let app = app.handle().clone();
    tauri::async_runtime::spawn(async move {
        let toss = match Toss::start(options).await {
            Ok(toss) => toss,
            Err(e) => return trouble(app, format!("{e:#}")).await,
        };
        app.manage(toss.clone());
        tauri::async_runtime::spawn(door::serve(toss.clone(), toss.home().join("door"), false));
        let (mut news, a, t) = (News::default(), app.clone(), toss.clone());
        follow(app, toss, move |view| news.tell(&a, &t, view)).await;
    });
    Ok(())
}

pub fn builder() -> Builder<Wry> {
    let mut builder = Builder::default();
    // A second copy would fight over the same key, so it brings the first one forward instead.
    if std::env::var_os("TOSS_HOME").is_none() {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _, _| front(app)));
    }
    builder
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .setup(|app| Ok(start(app)?))
        .on_window_event(|window, event| {
            // Closing the window leaves the app running, so files can still arrive.
            if let WindowEvent::CloseRequested { api, .. } = event
                && cfg!(any(target_os = "macos", windows))
            {
                api.prevent_close();
                let _ = window.hide();
                #[cfg(windows)]
                still_here(window.app_handle());
            }
        })
}

pub fn on_event(app: &AppHandle, event: RunEvent) {
    match event {
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } => front(app),
        RunEvent::Exit => {
            if let Some(toss) = app.try_state::<Toss>() {
                tauri::async_runtime::block_on(toss.close());
            }
        }
        _ => {}
    }
}

pub fn could_not_start(why: &str) {
    rfd::MessageDialog::new().set_title("Toss couldn't start").set_description(why).show();
}
