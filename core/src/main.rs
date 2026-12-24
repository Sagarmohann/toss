//! Toss without a window, for servers and for testing.

use std::{path::PathBuf, time::Duration};

use anyhow::{Context, Result, bail};
use toss_core::{Options, Route, Stage, Toss};

const HELP: &str = "toss listen [--yes]        stay online; --yes accepts from people in your list
toss invite                show a link for someone to add you
toss add <link>            add someone
toss people                show who is in your list and who is online
toss send <name> <path>..  send files or folders";

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if matches!(args.first(), None | Some(&"help" | &"--help" | &"-h")) {
        println!("{HELP}");
        return Ok(());
    }
    // TOSS_LOG=toss_core=debug shows what goes on underneath.
    let log = tracing_subscriber::EnvFilter::try_from_env("TOSS_LOG").unwrap_or_else(|_| "off".into());
    tracing_subscriber::fmt().with_env_filter(log).with_writer(std::io::stderr).init();
    let dir = |var: &str, usual: Option<PathBuf>| std::env::var_os(var).map(PathBuf::from).or(usual);
    let toss = Toss::start(Options {
        home: dir("TOSS_HOME", dirs::data_local_dir().map(|d| d.join("Toss"))).context("no home folder")?,
        downloads: dir("TOSS_DOWNLOADS", dirs::download_dir().or_else(dirs::home_dir)).context("no Downloads folder")?,
        name: std::env::var("TOSS_NAME").unwrap_or_else(|_| "Toss".into()),
        route: match std::env::var("TOSS_ROUTE").as_deref() {
            Ok("local") => Route::LocalOnly,
            Ok("relay") => Route::RelayOnly,
            _ => Route::Best,
        },
        nearby: std::env::var("TOSS_NEARBY").unwrap_or_else(|_| toss_core::NEARBY.into()),
    })
    .await?;
    let result = run(&toss, &args).await;
    toss.close().await;
    result
}

async fn run(toss: &Toss, args: &[&str]) -> Result<()> {
    let mut changes = toss.changes();
    match args {
        ["invite"] => {
            println!("{}", toss.invite());
            eprintln!("Keep this open until they have added you.");
            let joined = loop {
                if let Some(j) = toss.view().joined.first() {
                    break j.clone();
                }
                changes.changed().await?;
            };
            eprint!("{} used your link. Their code is {}. Is that the right person? [y/N] ", joined.name, joined.code);
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            let right = answer.trim().eq_ignore_ascii_case("y");
            toss.confirm(&joined.id, right);
            eprintln!("{}", if right { "Added." } else { "Not added." });
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        ["add", link] => {
            let name = toss.add(link)?;
            eprintln!("Looking for {name}...");
            while !toss.view().people.iter().any(|p| p.contact && p.online) {
                changes.changed().await?;
            }
            eprintln!("Added {name}. If they ask, your code is {}.", toss.view().code);
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        ["people"] => {
            tokio::time::sleep(Duration::from_secs(4)).await;
            for p in toss.view().people {
                let at = if p.nearby { "nearby" } else if p.relayed { "online, through a relay" } else if p.online { "online" } else { "offline" };
                println!("{}  {}  {}{}", p.name, p.platform, at, if p.contact { "" } else { "  (not in your list)" });
            }
        }
        ["listen", rest @ ..] => {
            let yes = rest.contains(&"--yes");
            let mut told = std::collections::HashSet::new();
            loop {
                let view = toss.view();
                for o in &view.offers {
                    if yes && o.contact {
                        toss.answer(o.id, true, false);
                    } else if told.insert(o.id) {
                        println!("{} wants to send {} ({} bytes). Run with --yes to accept.", o.name, o.title, o.size);
                    }
                }
                for j in view.jobs.iter().filter(|j| !j.sending && matches!(j.stage, Stage::Done | Stage::Failed)) {
                    if told.insert(j.id) {
                        println!("{:?}: {} {:?} {}", j.stage, j.title, j.saved, j.error.as_deref().unwrap_or(""));
                    }
                }
                tokio::select! {
                    c = changes.changed() => c?,
                    _ = tokio::signal::ctrl_c() => return Ok(()),
                }
            }
        }
        ["send", who, paths @ ..] if !paths.is_empty() => {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            let person = loop {
                let found: Vec<_> = toss.view().people.into_iter().filter(|p| p.name == *who || p.id == *who).collect();
                match found.len() {
                    0 => {}
                    1 => break found[0].clone(),
                    _ => bail!("there is more than one {who}; use the id"),
                }
                if tokio::time::timeout_at(deadline, changes.changed()).await.is_err() {
                    bail!("there is nobody called {who} in your list or nearby");
                }
            };
            let paths = paths.iter().map(std::path::absolute).collect::<std::io::Result<Vec<_>>>()?;
            let id = toss.send(&person.id, paths)?;
            let mut last = String::new();
            loop {
                let view = toss.view();
                let Some(j) = view.jobs.iter().find(|j| j.id == id) else { return Ok(()) };
                let relayed = view.people.iter().any(|p| p.id == person.id && p.relayed);
                let line = match j.stage {
                    Stage::Moving if j.size > 0 => format!("{}% at {} MB/s{}", j.moved * 100 / j.size, j.rate / 1_000_000, if relayed { " through a relay" } else { "" }),
                    s => format!("{s:?}"),
                };
                if line != last {
                    eprintln!("{line}");
                    last = line;
                }
                match j.stage {
                    Stage::Done => return Ok(()),
                    Stage::Declined => bail!("they declined"),
                    Stage::Failed => bail!("{}", j.error.clone().unwrap_or_default()),
                    _ => changes.changed().await?,
                }
            }
        }
        _ => bail!("{HELP}"),
    }
    Ok(())
}
