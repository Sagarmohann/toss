//! The window around toss-core.

use std::{path::PathBuf, time::Duration};

use tauri::{AppHandle, Emitter, State};
use toss_core::{Toss, View};

#[cfg_attr(target_os = "android", path = "android.rs")]
#[cfg_attr(not(target_os = "android"), path = "desktop.rs")]
mod system;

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

#[tauri::command]
fn answer(toss: State<Toss>, offer: u64, yes: bool, always: bool) {
    toss.answer(offer, yes, always)
}

#[tauri::command]
fn cancel(toss: State<Toss>, job: u64) {
    toss.cancel(job)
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
fn block(toss: State<Toss>, person: String) {
    toss.block(&person)
}

#[tauri::command]
fn unblock(toss: State<Toss>, code: String) {
    toss.unblock(&code)
}

#[tauri::command]
fn trust(toss: State<Toss>, person: String, trusted: bool) {
    toss.set_trusted(&person, trusted)
}

#[tauri::command]
fn answer_agent(toss: State<Toss>, ask: u64, yes: bool, always: bool) {
    toss.answer_agent(ask, yes, always)
}

#[tauri::command]
fn let_agents(toss: State<Toss>, allowed: bool) {
    toss.let_agents(allowed)
}

#[tauri::command]
fn forget_rule(toss: State<Toss>, index: usize) {
    toss.forget_rule(index)
}

#[tauri::command]
fn rename(toss: State<Toss>, name: String) {
    toss.rename_me(&name)
}

#[tauri::command]
fn hide(toss: State<Toss>, hidden: bool) {
    toss.set_hidden(hidden)
}

/// Passes news to the window. `also` is for what else a system does with it.
async fn follow(app: AppHandle, toss: Toss, mut also: impl FnMut(&View)) {
    let mut changes = toss.changes();
    loop {
        let view = toss.view();
        let _ = app.emit("view", &view);
        also(&view);
        tokio::time::sleep(Duration::from_millis(80)).await;
        // Looks again now and then even without news, so that staying awake and leaving come to an end.
        if let Ok(Err(_)) = tokio::time::timeout(Duration::from_secs(10), changes.changed()).await {
            return;
        }
    }
}

/// The page may not be listening yet, so it is said for a while.
async fn trouble(app: AppHandle, e: String) {
    for _ in 0..20 {
        let _ = app.emit("trouble", format!("Toss couldn't start. {e}"));
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let built = system::builder()
        .invoke_handler(tauri::generate_handler![
            view, send, answer, cancel, add, confirm, keep, remove, block, unblock, trust, rename, hide, answer_agent, let_agents, forget_rule,
            system::choose, system::copy_invite, system::show, system::look,
            #[cfg(desktop)]
            system::copy_agent_setup,
            #[cfg(mobile)]
            system::shared,
        ])
        .build(tauri::generate_context!());
    match built {
        Ok(app) => app.run(system::on_event),
        Err(e) => system::could_not_start(&e.to_string()),
    }
}
