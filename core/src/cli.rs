//! The command line. It asks the Toss that is already running, and becomes one itself when there is none.
//! People and agents use the same commands and meet the same rules.

use std::{
    collections::HashSet,
    fs::OpenOptions,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{ExitCode, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::{
    Options, Route, Stage, Toss,
    agents::{self, Kind, No},
    door::{self, Door},
    mcp, store,
};

/// The same folder the app uses, so both have one key and one list.
const FOLDER: &str = "io.github.sagarmohansingh02-cloud.toss";
const COMMANDS: &[&str] = &["people", "send", "status", "wait", "stop", "invite", "add", "listen", "allow", "mcp", "setup", "help", "--help", "-h"];

const HELP: &str = "toss people                       who is in the list, and who can be reached
toss send <name> <path>...        send files or folders, and wait until they have arrived
toss status [id]                  how transfers stand
toss wait [--from <name>]         wait for files and print where they are
toss stop <id>                    stop something an agent is sending
toss invite                       a link for someone to join your list
toss add <link>                   add someone
toss listen [--yes]               stay online without a window; --yes accepts from people in the list
toss allow [<folder> <name>]      let agents in; with a folder, let them send from it without asking
toss mcp [--wait <seconds>]       for AI agents that speak MCP
toss setup                        how to connect Claude, Codex, Cursor and others

With the Toss app installed, adding people and letting agents in happens in its window.
At a terminal these questions keep out a mistaken agent, not one that can use a shell as you.

--json prints one line of JSON.   --seconds <n> gives up waiting after that long.
Ends with 0 done, 1 failed, 2 wrong use, 3 nobody by that name, 4 not allowed here, 5 declined by them,
6 not over yet, 7 Toss isn't running.";

/// The app this command belongs to, if it does. Its window asks the questions then. A terminal can't, because an
/// agent with a shell can make one and answer itself.
pub fn app() -> Option<PathBuf> {
    let me = std::env::current_exe().ok()?;
    let me = me.canonicalize().unwrap_or(me);
    let near = me.with_file_name(if cfg!(windows) { "toss-app.exe" } else { "toss-app" });
    let bundle = me.ancestors().find(|p| p.extension().is_some_and(|e| e == "app")).map(PathBuf::from);
    bundle.or_else(|| near.exists().then_some(near))
}

/// Opens the app behind everything else, and waits until it answers.
pub async fn open(app: &Path, door: &Door, mut news: impl FnMut()) {
    let mut start = if app.extension().is_some_and(|e| e == "app") {
        let mut open = std::process::Command::new("/usr/bin/open");
        open.arg("-g").arg(app);
        open
    } else {
        std::process::Command::new(app)
    };
    // The app outlives this command and must not keep its pipes open, or whoever reads them waits forever.
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation},
            System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
        };
        for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: only changes a flag on this program's own handles.
            unsafe { SetHandleInformation(GetStdHandle(which), HANDLE_FLAG_INHERIT, 0) };
        }
    }
    // Standard output may belong to a protocol.
    let _ = start.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    let end = Instant::now() + Duration::from_secs(20);
    while !door.is_open().await && Instant::now() < end {
        news();
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

pub fn knows(args: &[String]) -> bool {
    args.first().is_some_and(|a| COMMANDS.contains(&a.as_str()))
}

pub fn main(args: Vec<String>) -> ExitCode {
    // TOSS_LOG=toss_core=debug shows what goes on underneath.
    let log = tracing_subscriber::EnvFilter::try_from_env("TOSS_LOG").unwrap_or_else(|_| "off".into());
    tracing_subscriber::fmt().with_env_filter(log).with_writer(std::io::stderr).init();
    let json = args.iter().any(|a| a == "--json");
    let runtime = tokio::runtime::Runtime::new().expect("the system gives us threads");
    let done = runtime.block_on(run(args));
    // A question at the terminal that nobody answered must not hold up the end.
    runtime.shutdown_background();
    match done {
        Ok(code) => ExitCode::from(code),
        Err(no) => {
            if json {
                println!("{}", json!({ "error": { "code": no.code, "message": no.text } }));
            } else {
                eprintln!("{}", no.text);
            }
            ExitCode::from(match no.code.as_str() {
                "wrong_input" => 2,
                "nobody" => 3,
                "not_allowed" | "never" | "refused_here" => 4,
                "waiting_for_approval" | "slow" | "busy" => 6,
                "not_running" => 7,
                _ => 1,
            })
        }
    }
}

fn failed(e: impl std::fmt::Display) -> No {
    No::new("failed", format!("{e:#}"))
}

fn usage() -> No {
    No::new("wrong_input", HELP)
}

fn folder(var: &str, usual: Option<PathBuf>) -> Result<PathBuf, No> {
    std::env::var_os(var).map(PathBuf::from).or(usual).ok_or_else(|| No::new("failed", format!("Set {var} to a folder.")))
}

struct Args {
    json: bool,
    yes: bool,
    from: Option<String>,
    after: Option<String>,
    door: Option<String>,
    seconds: Option<u64>,
    wait: Option<u64>,
    words: Vec<String>,
}

fn parse(args: Vec<String>) -> Result<Args, No> {
    let mut a = Args { json: false, yes: false, from: None, after: None, door: None, seconds: None, wait: None, words: vec![] };
    let mut args = args.into_iter();
    while let Some(word) = args.next() {
        let mut next = || args.next().ok_or_else(usage);
        match word.as_str() {
            "--json" => a.json = true,
            "--yes" => a.yes = true,
            "--from" => a.from = Some(next()?),
            "--after" => a.after = Some(next()?),
            "--door" => a.door = Some(next()?),
            "--seconds" => a.seconds = Some(next()?.parse().map_err(|_| usage())?),
            "--wait" => a.wait = Some(next()?.parse().map_err(|_| usage())?),
            // After this everything is a name, also if it looks like an option.
            "--" => a.words.extend(args.by_ref()),
            w if w.starts_with("--") && !a.words.is_empty() => return Err(usage()),
            _ => a.words.push(word),
        }
    }
    Ok(a)
}

enum Way {
    Door(Door),
    Own(Toss),
}

impl Way {
    async fn ask(&self, tool: &str, with: Value) -> Result<Value, No> {
        let show = |line: &str| if !line.is_empty() { eprintln!("{line}") };
        match self {
            Way::Door(d) => d.call("The toss command", tool, &with, show).await,
            Way::Own(t) => {
                let (news, mut told) = mpsc::channel(4);
                let work = t.act("The toss command", tool, with, news);
                tokio::pin!(work);
                loop {
                    tokio::select! {
                        r = &mut work => return r,
                        Some(line) = told.recv() => show(&line),
                    }
                }
            }
        }
    }
}

async fn run(args: Vec<String>) -> Result<u8, No> {
    let a = parse(args)?;
    let home = folder("TOSS_HOME", dirs::data_local_dir().map(|d| d.join(FOLDER)))?;
    let shared = a.door.clone().map(PathBuf::from).or(std::env::var_os("TOSS_DOOR").map(PathBuf::from));
    let door = Door(shared.clone().unwrap_or_else(|| home.join("door")));
    let words: Vec<&str> = a.words.iter().map(String::as_str).collect();
    let app = app();
    match words.as_slice() {
        ["allow" | "invite" | "add" | "listen", ..] if app.is_some() => {
            return Err(No::new("not_allowed", "Only the person at this computer can do that, in the Toss window."));
        }
        [] | ["help" | "--help" | "-h"] => {
            println!("{HELP}");
            return Ok(0);
        }
        ["mcp"] => return mcp::serve(door, a.wait.unwrap_or(mcp::USUAL_WAIT).min(3600)).await.map(|()| 0).map_err(failed),
        ["setup"] => {
            println!("{}", setup());
            return Ok(0);
        }
        ["allow", rest @ ..] => {
            let rule = match rest {
                [] => None,
                [from, name] => Some((std::path::absolute(from).map_err(failed)?, *name)),
                _ => return Err(usage()),
            };
            let what: String = match &rule {
                None => "Let AI agents on this computer see your list and ask to send files?".into(),
                Some((from, name)) => format!("Let AI agents send anything from {from:?} to {name:?} without asking you?"),
            };
            return match at_terminal(&what) {
                Some(true) => agents::allow(&home, rule.as_ref().map(|(f, n)| (f.as_path(), *n))).map(|()| 0).map_err(failed),
                Some(false) => Ok(4),
                None => Err(No::new("not_allowed", "Only a person at a terminal can allow this.")),
            };
        }
        _ => {}
    }

    if let Some(app) = &app
        && !door.is_open().await
    {
        open(app, &door, || ()).await;
    }
    let way = if app.is_some() || door.is_open().await {
        Way::Door(door)
    } else {
        let toss = Toss::start(Options {
            home,
            downloads: folder("TOSS_DOWNLOADS", dirs::download_dir().or_else(dirs::home_dir))?,
            name: std::env::var("TOSS_NAME").unwrap_or_else(|_| "Toss".into()),
            route: match std::env::var("TOSS_ROUTE").as_deref() {
                Ok("local") => Route::LocalOnly,
                Ok("relay") => Route::RelayOnly,
                _ => Route::Best,
            },
            nearby: std::env::var("TOSS_NEARBY").unwrap_or_else(|_| crate::NEARBY.into()),
            asks: terminal().is_some(),
        })
        .await
        .map_err(failed)?;
        tokio::spawn(questions(toss.clone()));
        Way::Own(toss)
    };
    let done = tokio::select! {
        d = command(&way, &a, &words, shared) => d,
        _ = tokio::signal::ctrl_c() => Ok(if words.first() == Some(&"listen") { 0 } else { 6 }),
    };
    if let Way::Own(toss) = &way {
        toss.close().await;
    }
    done
}

async fn command(way: &Way, a: &Args, words: &[&str], shared: Option<PathBuf>) -> Result<u8, No> {
    let seconds = |usual: u64| a.seconds.unwrap_or(usual);
    let show = |v: &Value, text: String| if a.json { println!("{v}") } else { println!("{text}") };
    match words {
        ["people"] => {
            if let Way::Own(_) = way {
                tokio::time::sleep(Duration::from_secs(4)).await;
            }
            let v = way.ask("list_people", json!({})).await?;
            let lines = v["people"].as_array().into_iter().flatten();
            let lines: Vec<_> = lines.map(|p| format!("{}  {}  {}", text(&p["name"]), text(&p["code"]), text(&p["reach"]))).collect();
            show(&v, lines.join("\n"));
            Ok(0)
        }
        ["send", who, paths @ ..] if !paths.is_empty() => {
            let paths = paths.iter().map(std::path::absolute).collect::<std::io::Result<Vec<_>>>().map_err(failed)?;
            let end = a.seconds.map(|s| Instant::now() + Duration::from_secs(s));
            let left = || end.map_or(30, |e| e.saturating_duration_since(Instant::now()).as_secs().min(30));
            let mut v = way.ask("send_files", json!({ "to": who, "paths": paths, "seconds": left() })).await?;
            while verdict(&v) == 6 && end.is_none_or(|e| Instant::now() < e) {
                v = way.ask("check_transfers", json!({ "transfer": v["transfer"], "seconds": left() })).await?;
            }
            show(&v, sentence(&v));
            Ok(verdict(&v))
        }
        ["status"] => {
            let v = way.ask("check_transfers", json!({})).await?;
            let all = ["going_on", "over"].iter().flat_map(|k| v[*k].as_array().into_iter().flatten());
            show(&v, all.map(sentence).collect::<Vec<_>>().join("\n"));
            Ok(0)
        }
        ["status", id] => {
            let v = way.ask("check_transfers", json!({ "transfer": id, "seconds": seconds(0) })).await?;
            show(&v, sentence(&v));
            Ok(verdict(&v))
        }
        ["wait"] => {
            let mut with = json!({ "seconds": seconds(3600) });
            for (k, v) in [("from", &a.from), ("after", &a.after)] {
                if let Some(v) = v {
                    with[k] = json!(v);
                }
            }
            let v = way.ask("wait_for_files", with).await?;
            let files = v["files"].as_array().into_iter().flatten();
            let saved: Vec<_> = files.flat_map(|f| f["saved"].as_array().into_iter().flatten()).map(text).collect();
            show(&v, saved.join("\n"));
            Ok(if saved.is_empty() { 6 } else { 0 })
        }
        ["stop", id] => way.ask("stop_sending", json!({ "transfer": id })).await.map(|v| {
            show(&v, "Stopped.".into());
            0
        }),
        ["invite" | "add", ..] if matches!(way, Way::Door(_)) => {
            Err(No::new("not_allowed", "Stop \"toss listen\" first, so that you can be asked here who it is."))
        }
        ["add", link] => {
            let Way::Own(toss) = way else { return Err(usage()) };
            let (id, _, name) = store::read_link(link).map_err(|e| No::new("wrong_input", e.to_string()))?;
            match at_terminal(&format!("Add {name}, whose code is {}?", store::code(&id))) {
                Some(true) => {}
                Some(false) => return Ok(4),
                None => return Err(No::new("not_allowed", "Only a person at a terminal can add someone.")),
            }
            toss.add(link).map_err(failed)?;
            eprintln!("Looking for {name}...");
            let mut changes = toss.changes();
            while !toss.view().people.iter().any(|p| p.contact && p.online && p.id == id.to_string()) {
                changes.changed().await.map_err(failed)?;
            }
            show(&json!({ "state": "added", "name": name }), format!("Added {name}. If they ask, your code is {}.", toss.view().code));
            tokio::time::sleep(Duration::from_secs(1)).await;
            Ok(0)
        }
        ["invite"] => {
            let Way::Own(toss) = way else { return Err(usage()) };
            if terminal().is_none() {
                return Err(No::new("not_allowed", "Somebody has to say here who used the link, so this needs a terminal."));
            }
            let link = toss.invite();
            show(&json!({ "link": link }), link.clone());
            eprintln!("Keep this open until they have added you.");
            let mut changes = toss.changes();
            let known = toss.view().people.iter().filter(|p| p.contact).count();
            while toss.view().people.iter().filter(|p| p.contact).count() == known {
                changes.changed().await.map_err(failed)?;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            Ok(0)
        }
        ["listen"] => {
            let Way::Own(toss) = way else { return Err(No::new("failed", "Toss is already running on this computer.")) };
            let folder = shared.clone().unwrap_or_else(|| toss.home().join("door"));
            let door = tokio::spawn(door::serve(toss.clone(), folder, shared.is_some()));
            let mut changes = toss.changes();
            let mut told = HashSet::new();
            while !door.is_finished() {
                let view = toss.view();
                for o in &view.offers {
                    if o.contact && a.yes {
                        toss.answer(o.id, true, false);
                    } else if told.insert(o.id) {
                        let v = json!({ "event": "refused", "from": o.name, "name": o.title, "size": o.size });
                        show(&v, format!("{} wants to send {}. Start with --yes to take files from people in the list.", o.name, o.title));
                    }
                }
                for j in view.jobs.iter().filter(|j| !j.sending && matches!(j.stage, Stage::Done | Stage::Failed) && told.insert(j.id)) {
                    let v = json!({ "event": if j.stage == Stage::Done { "received" } else { "failed" }, "from": j.who, "name": j.title, "saved": j.saved, "problem": j.error });
                    show(&v, format!("{}: {} from {} {:?}", text(&v["event"]), j.title, j.who, j.saved));
                }
                let _ = tokio::time::timeout(Duration::from_secs(5), changes.changed()).await;
            }
            door.await.map_err(failed)?.map(|()| 0).map_err(failed)
        }
        _ => Err(usage()),
    }
}

fn text(v: &Value) -> String {
    v.as_str().unwrap_or_default().into()
}

fn sentence(t: &Value) -> String {
    let other = t["to"].as_str().or(t["from"].as_str()).unwrap_or("somebody");
    let why = t["problem"].as_str().map(|p| format!(". {p}")).unwrap_or_default();
    format!("{}  {}  {}  {}{why}", text(&t["transfer"]), text(&t["state"]).replace('_', " "), text(&t["name"]), other)
}

fn verdict(t: &Value) -> u8 {
    match t["state"].as_str() {
        Some("delivered" | "received") => 0,
        Some("failed") => 1,
        Some("refused_here") => 4,
        Some("declined_by_them") => 5,
        _ => 6,
    }
}

// ---- The terminal, when there is no window ----

/// The terminal itself and not standard input, so "yes | toss" answers nothing, and a program that runs without
/// a terminal has nobody to ask.
fn terminal() -> Option<(std::fs::File, std::fs::File)> {
    let (from, to) = if cfg!(windows) { ("CONIN$", "CONOUT$") } else { ("/dev/tty", "/dev/tty") };
    let open = |name| OpenOptions::new().read(true).write(true).open(name).ok();
    Some((open(from)?, open(to)?))
}

fn at_terminal(question: &str) -> Option<bool> {
    let (from, mut to) = terminal()?;
    write!(to, "{question} [y/N] ").ok()?;
    let mut answer = String::new();
    BufReader::new(from).read_line(&mut answer).ok()?;
    Some(answer.trim().eq_ignore_ascii_case("y"))
}

/// Stands in for the window.
async fn questions(toss: Toss) {
    let mut changes = toss.changes();
    loop {
        let view = toss.view();
        if let Some(j) = view.joined.first().cloned() {
            let q = format!("{} used your link. Their code is {}. Is that the right person?", j.name, j.code);
            match tokio::task::spawn_blocking(move || at_terminal(&q)).await {
                Ok(Some(right)) => toss.confirm(&j.id, right),
                _ => return,
            }
            continue;
        }
        if let Some(a) = view.asks.first().cloned() {
            let worry = if a.worries.is_empty() { String::new() } else { format!(" It contains {}, which looks like a password or key.", a.worries.join(", ")) };
            let q = match a.kind {
                Kind::Use => "Let AI agents and commands on this computer see your list and ask to send files?".into(),
                Kind::Send => format!("Send {:?} to {} ({})? {} files, {} MB, from {:?}.{worry} Asked for by {:?}.", a.title, a.who, a.code, a.files, a.size / 1_000_000, a.place, a.agent),
            };
            match tokio::task::spawn_blocking(move || at_terminal(&q)).await {
                Ok(Some(yes)) => toss.answer_agent(a.id, yes, false),
                _ => return,
            }
            continue;
        }
        if changes.changed().await.is_err() {
            return;
        }
    }
}

/// How to start "toss mcp" from here. On Windows the app has no console, so the command lies next to it.
pub fn command_line() -> Result<PathBuf> {
    let me = std::env::current_exe()?;
    if me.components().any(|c| c.as_os_str() == "AppTranslocation") {
        bail!("Move Toss to the Applications folder first, then open it from there.");
    }
    let me = if cfg!(windows) { me.with_file_name("toss.exe") } else { me };
    me.exists().then_some(me).context("The toss command is missing. Install Toss again.")
}

pub fn setup() -> String {
    let toss = match command_line() {
        Ok(p) => p.display().to_string(),
        Err(e) => return e.to_string(),
    };
    let entry = json!({ "mcpServers": { "toss": { "command": toss, "args": ["mcp"] } } });
    let codex = json!(toss);
    format!(
        "Claude Code    claude mcp add --scope user toss -- \"{toss}\" mcp --wait 1500
Codex          codex mcp add toss -- \"{toss}\" mcp
  or in ~/.codex/config.toml:
    [mcp_servers.toss]
    command = {codex}
    args = [\"mcp\"]
Claude Desktop, Cursor and most others take this in their MCP settings:
{entry:#}"
    )
}
