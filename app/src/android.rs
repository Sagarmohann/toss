//! What a phone does its own way: files that only the system can open, the notification, staying awake.
//! The other half is Kotlin, in gen/android. The engine belongs to this half and not to the window, so what is
//! moving can finish while another app is in front. After that nothing of Toss keeps running.

use std::{
    collections::HashSet,
    fs::File,
    io,
    os::fd::FromRawFd,
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex, OnceLock},
    time::{Duration, UNIX_EPOCH},
};

use jni::{
    JNIEnv, JavaVM,
    objects::{GlobalRef, JClass, JObject, JString, JValue},
};
use serde::Deserialize;
use tauri::{AppHandle, Builder, Emitter, Manager, RunEvent, State, WebviewWindowBuilder, Wry};
use tokio::{runtime::Runtime, sync::watch};
use toss_core::{Documents, Entry, Item, NEARBY, Options, Route, Stage, Toss, View};

use crate::{Reply, follow, text, trouble};

static BRIDGE: OnceLock<(JavaVM, GlobalRef)> = OnceLock::new();
/// The engine has threads of its own, because it goes on for a while when the window is gone.
static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| Runtime::new().expect("the system gives us threads"));
type Started = Option<Result<Toss, String>>;
static ENGINE: LazyLock<watch::Sender<Started>> = LazyLock::new(|| watch::Sender::new(None));
/// What another app handed over, until the person taps who gets it.
static SHARED: LazyLock<watch::Sender<Vec<Item>>> = LazyLock::new(|| watch::Sender::new(vec![]));

type Open = LazyLock<Mutex<Vec<(String, File)>>>;
/// Shared files are opened at once and kept open, because Android takes the permission back with the window.
static HELD: Open = LazyLock::new(Mutex::default);
/// Saves asking Android again for every piece.
static RECENT: Open = LazyLock::new(Mutex::default);

// ---- Asking Android ----

fn ask<T>(f: impl FnOnce(&mut JNIEnv, &JObject) -> jni::errors::Result<T>) -> io::Result<T> {
    let (vm, bridge) = BRIDGE.get().ok_or_else(|| io::Error::other("Android isn't ready"))?;
    let mut env = vm.attach_current_thread_permanently().map_err(io::Error::other)?;
    let out = env.with_local_frame(16, |env| f(env, bridge.as_obj()));
    if out.is_err() && env.exception_check().unwrap_or(false) {
        let _ = env.exception_describe();
        let _ = env.exception_clear();
    }
    out.map_err(io::Error::other)
}

fn ask_text(method: &str, about: &str) -> io::Result<String> {
    ask(|env, bridge| {
        let about = env.new_string(about)?;
        let out = env.call_method(bridge, method, "(Ljava/lang/String;)Ljava/lang/String;", &[(&about).into()])?.l()?;
        let out = JString::from(out);
        let text: String = env.get_string(&out)?.into();
        Ok(text)
    })
}

fn tell_text(method: &str, about: &str) {
    let _ = ask(|env, bridge| {
        let about = env.new_string(about)?;
        env.call_method(bridge, method, "(Ljava/lang/String;)V", &[(&about).into()])?.v()
    });
}

fn tell_two(method: &str, title: &str, text: &str) {
    let _ = ask(|env, bridge| {
        let (title, text) = (env.new_string(title)?, env.new_string(text)?);
        env.call_method(bridge, method, "(Ljava/lang/String;Ljava/lang/String;)V", &[(&title).into(), (&text).into()])?.v()
    });
}

// ---- Files ----

fn open_new(uri: &str) -> io::Result<File> {
    let fd = ask(|env, bridge| {
        let uri = env.new_string(uri)?;
        env.call_method(bridge, "open", "(Ljava/lang/String;)I", &[(&uri).into()])?.i()
    })?;
    match fd {
        // SAFETY: Kotlin detached this descriptor, so it is ours alone.
        0.. => Ok(unsafe { File::from_raw_fd(fd) }),
        -1 => Err(io::ErrorKind::NotFound.into()),
        -3 => Err(io::ErrorKind::NotSeekable.into()),
        _ => Err(io::ErrorKind::PermissionDenied.into()),
    }
}

fn already(list: &Open, uri: &str) -> Option<io::Result<File>> {
    list.lock().unwrap().iter().find(|(u, _)| u == uri).map(|(_, f)| f.try_clone())
}

struct Phone;

impl Documents for Phone {
    fn list(&self, uri: &str) -> io::Result<Vec<Entry>> {
        RECENT.lock().unwrap().clear();
        if let Some(file) = already(&HELD, uri) {
            let meta = file?.metadata()?;
            let when = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
            let modified = when.map_or(0, |d| d.as_nanos() as i64);
            return Ok(vec![Entry { path: String::new(), uri: uri.into(), size: meta.len(), modified, folder: false }]);
        }
        match ask_text("list", uri)?.as_str() {
            "gone" => Err(io::ErrorKind::NotFound.into()),
            "denied" => Err(io::ErrorKind::PermissionDenied.into()),
            "stream" => Err(io::ErrorKind::NotSeekable.into()),
            all => serde_json::from_str(all).map_err(io::Error::other),
        }
    }

    fn open(&self, uri: &str) -> io::Result<File> {
        if let Some(file) = already(&HELD, uri).or_else(|| already(&RECENT, uri)) {
            return file;
        }
        let file = open_new(uri)?;
        let mut recent = RECENT.lock().unwrap();
        if recent.len() >= 32 {
            recent.remove(0);
        }
        recent.push((uri.into(), file.try_clone()?));
        Ok(file)
    }

    fn publish(&self, paths: &[PathBuf]) {
        // Names never contain a line break here, the engine replaces them.
        let all: Vec<_> = paths.iter().map(|p| p.to_string_lossy()).collect();
        tell_text("publish", &all.join("\n"));
    }
}

// ---- The engine, with or without a window ----

#[derive(Deserialize)]
struct About {
    home: PathBuf,
    downloads: PathBuf,
    name: String,
}

async fn launch() -> Result<Toss, String> {
    let about: About = serde_json::from_str(&ask_text("about", "").map_err(text)?).map_err(text)?;
    let options =
        Options { home: about.home, downloads: about.downloads, name: about.name, route: Route::Best, nearby: NEARBY.into(), asks: true };
    Toss::start_with(options, Some(Arc::new(Phone))).await.map_err(|e| format!("{e:#}"))
}

async fn engine() -> Result<Toss, String> {
    let mut engine = ENGINE.subscribe();
    let started = engine.wait_for(Option::is_some).await.map_err(text)?;
    started.clone().expect("waited for it")
}

/// Keeps the notifications and the wake lock current.
async fn tell(toss: Toss) {
    let mut changes = toss.changes();
    let mut asked: HashSet<String> = HashSet::new();
    let mut told: HashSet<u64> = HashSet::new();
    let mut kept: Vec<String> = vec![];
    loop {
        let view = toss.view();
        let busy = toss.is_sharing();
        let offers = view.offers.iter().map(|o| (format!("offer {}", o.id), format!("{} is sending you {}", o.name, o.title), "Open Toss to accept."));
        let joined = view.joined.iter().map(|j| (format!("joined {}", j.id), format!("{} used your link", j.name), "Open Toss to add them."));
        let mut open = HashSet::new();
        for (key, title, what) in offers.chain(joined) {
            if !asked.contains(&key) {
                tell_two("question", &key, &format!("{title}\n{what}"));
            }
            open.insert(key);
        }
        asked.difference(&open).for_each(|key| tell_text("answered", key));
        asked = open;
        for j in view.jobs.iter().filter(|j| j.stage == Stage::Done && j.size > 0) {
            if told.insert(j.id) {
                tell_two("news", &format!("{} {}", if j.sending { "Delivered to" } else { "Received from" }, j.who), &j.title);
            }
        }
        status(&view, busy);

        // Permissions and open files that nobody waits for any more.
        let mut want = toss.waiting_documents();
        want.extend(SHARED.borrow().iter().filter_map(|i| if let Item::Document { uri, .. } = i { Some(uri.clone()) } else { None }));
        if want != kept {
            HELD.lock().unwrap().retain(|(uri, _)| want.contains(uri));
            tell_text("keepOnly", &want.join("\n"));
            kept = want;
        }

        tokio::time::sleep(Duration::from_secs(1)).await;
        // Looks again now and then even without news, so that staying awake comes to an end.
        if let Ok(Err(_)) = tokio::time::timeout(Duration::from_secs(20), changes.changed()).await {
            return;
        }
    }
}

fn status(view: &View, busy: bool) {
    let moving: Vec<_> = view.jobs.iter().filter(|j| j.stage == Stage::Moving).collect();
    let (moved, size) = moving.iter().fold((0u128, 0u128), |(m, s), j| (m + j.moved as u128, s + j.size as u128));
    let percent = (moved * 100).checked_div(size).unwrap_or(0) as i32;
    let line = match moving.as_slice() {
        [] => if busy { "Waiting for the other side".into() } else { String::new() },
        [j] => format!("{} {} {}", j.title, if j.sending { "to" } else { "from" }, j.who),
        many => format!("{} transfers", many.len()),
    };
    let _ = ask(|env, bridge| {
        let line = env.new_string(&line)?;
        env.call_method(bridge, "status", "(ILjava/lang/String;Z)V", &[JValue::Int(percent), (&line).into(), JValue::Bool(busy as u8)])?.v()
    });
}

// ---- What the page asks for ----

#[tauri::command]
pub fn choose(toss: State<Toss>, to: String, folder: bool) -> Reply {
    let shared = SHARED.send_replace(vec![]);
    if !shared.is_empty() {
        return toss.send_items(&to, shared).map(|_| ()).map_err(text);
    }
    ask(|env, bridge| {
        let to = env.new_string(&to)?;
        env.call_method(bridge, "pick", "(Ljava/lang/String;Z)V", &[(&to).into(), JValue::Bool(folder as u8)])?.v()
    })
    .map_err(text)
}

/// What another app handed over. It waits for a tap on a person, and `forget` lets it go.
#[tauri::command]
pub fn shared(forget: bool) -> Option<String> {
    if forget {
        SHARED.send_replace(vec![]);
    }
    match SHARED.borrow().as_slice() {
        [] => None,
        [Item::Document { name, .. }] => Some(name.clone()),
        many => Some(format!("{} items", many.len())),
    }
}

/// Opens the share sheet with the link, which saves copying and pasting.
#[tauri::command]
pub fn copy_invite(toss: State<Toss>) {
    tell_text("share", &toss.invite());
}

#[tauri::command]
pub fn show(toss: State<Toss>, job: u64) -> Reply {
    let view = toss.view();
    let Some(done) = view.jobs.iter().find(|j| j.id == job) else { return Ok(()) };
    let here: Vec<_> = done.saved.iter().filter(|p| p.exists()).collect();
    match here.as_slice() {
        [] => return Err("Those files have been moved since.".into()),
        [one] => tell_text("show", &one.to_string_lossy()),
        _ => tell_text("show", ""),
    }
    Ok(())
}

/// The clock and the battery sign have to stay readable on white and on black.
#[tauri::command]
pub fn look(value: String) {
    tell_text("look", &value);
}

pub fn builder() -> Builder<Wry> {
    Builder::default().setup(|app| {
        let (page, app) = (app.handle().clone(), app.handle().clone());
        tauri::async_runtime::spawn(async move {
            let mut shared = SHARED.subscribe();
            while shared.changed().await.is_ok() {
                let _ = page.emit("shared", ());
            }
        });
        tauri::async_runtime::spawn(async move {
            match engine().await {
                Ok(toss) => {
                    app.manage(toss.clone());
                    follow(app, toss, |_| ()).await;
                }
                Err(e) => trouble(app, e).await,
            }
        });
        Ok(())
    })
}

pub fn on_event(app: &AppHandle, event: RunEvent) {
    match event {
        // The window may go before a transfer is over. Kotlin ends Toss when nothing moves any more.
        RunEvent::ExitRequested { api, .. } => api.prevent_exit(),
        // Opened again after the window was swiped away.
        RunEvent::ActivityRequested { activity_id, .. } => {
            let config = app.config().app.windows[0].clone();
            if let Ok(window) = WebviewWindowBuilder::from_config(app, &config) {
                let _ = window.activity_id(activity_id).build();
            }
        }
        _ => {}
    }
}

pub fn could_not_start(why: &str) {
    eprintln!("Toss couldn't start: {why}");
    tell_two("question", "start", &format!("Toss couldn't start\n{why}"));
}

// ---- What Kotlin calls ----

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_sagarmohansingh02cloud_toss_Native_start(env: JNIEnv, _: JClass, bridge: JObject) {
    let (Ok(vm), Ok(bridge)) = (env.get_java_vm(), env.new_global_ref(bridge)) else { return };
    if BRIDGE.set((vm, bridge)).is_err() {
        return; // It runs already.
    }
    RUNTIME.spawn(async {
        let started = launch().await;
        if let Ok(toss) = &started {
            tokio::spawn(tell(toss.clone()));
        }
        ENGINE.send_replace(Some(started));
    });
}

/// `to` is empty when the files come from the share sheet.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_sagarmohansingh02cloud_toss_Native_picked(mut env: JNIEnv, _: JClass, to: JString, items: JString) {
    let to: String = env.get_string(&to).map(Into::into).unwrap_or_default();
    let items: String = env.get_string(&items).map(Into::into).unwrap_or_default();
    let Ok(items) = serde_json::from_str::<Vec<Item>>(&items) else { return };
    if to.is_empty() {
        for i in items.iter().take(500) {
            if let Item::Document { uri, .. } = i
                && let Ok(file) = open_new(uri)
            {
                // Many apps share everything under the same address, and the newest is the one that is meant.
                let mut held = HELD.lock().unwrap();
                held.retain(|(u, _)| u != uri);
                held.push((uri.clone(), file));
            }
        }
        SHARED.send_replace(items);
        return;
    }
    RUNTIME.spawn(async move {
        // Android may have restarted Toss while the picker was open.
        if let Ok(toss) = engine().await {
            let _ = toss.send_items(&to, items);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_sagarmohansingh02cloud_toss_Native_networkChanged(_: JNIEnv, _: JClass) {
    if let Some(Ok(toss)) = &*ENGINE.borrow() {
        toss.network_changed();
    }
}

/// Waits until half-finished transfers have noted how far they got.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_sagarmohansingh02cloud_toss_Native_stop(_: JNIEnv, _: JClass) {
    let toss = ENGINE.borrow().clone();
    if let Some(Ok(toss)) = toss {
        RUNTIME.block_on(toss.close());
    }
}
